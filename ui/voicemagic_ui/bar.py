"""Floating draggable GTK4 Layer-Shell "Command Island" & fail-closed confirmation card.

One glass island: a living state orb, a borderless prompt, a compact control
cluster, and drawers that open only while they have something to say
(listening wave, working stage, response card, SafetyGate confirmation).
"""

from __future__ import annotations

import json
import logging
import math
import os
import socket
import time
from pathlib import Path
from typing import Callable, Optional

from . import preload_layer_shell

preload_layer_shell()

import cairo  # noqa: E402
import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("GLib", "2.0")
gi.require_version("Pango", "1.0")
gi.require_version("Gtk4LayerShell", "1.0")

from gi.repository import Gdk, GLib, Gtk, Gtk4LayerShell, Pango  # noqa: E402

from .confirm import ConfirmController  # noqa: E402
from .geometry import clamp_bar_position, default_bar_position  # noqa: E402
from .protocol import (  # noqa: E402
    AudioLevelEvent,
    BarVisibilityEvent,
    ClientMessage,
    ConfirmReply,
    ConfirmRequestEvent,
    ConfirmResolvedEvent,
    DaemonState,
    ErrorEvent,
    ExecutionMode,
    PttStart,
    PttStop,
    SetAutopilot,
    SetMode,
    StatusEvent,
    Stop,
    SubmitPrompt,
    ToggleBar,
    TranscriptEvent,
    TurnFinishedEvent,
)
from .theme import BAR_SHADOW_MARGIN, ThemePalette, default_palette  # noqa: E402
from .visuals import (  # noqa: E402
    CountdownBarWidget,
    IconWidget,
    LivingOrbWidget,
    ShimmerRailWidget,
    VoiceWaveWidget,
    orb_mode_for,
    rms_to_level,
)

log = logging.getLogger(__name__)

BAR_NAMESPACE = "voicemagic-bar"
BAR_WIDTH_PX = 660  # visible island width
# The layer surface is wider than the island so its drop shadow has room to fall off.
BAR_WINDOW_WIDTH_PX = BAR_WIDTH_PX + BAR_SHADOW_MARGIN[1] + BAR_SHADOW_MARGIN[3]
BAR_MARGIN_TOP_PX = 20
BAR_EDGE_MARGIN_PX = 8
CONFIRM_TICK_MS = 33
STAGE_CLOCK_TICK_MS = 100
NOTE_TIMEOUT_MS = 4500
REVEAL_MS = 190
FALLBACK_DRAG_INTERVAL_S = 0.032

# States in which a turn is actively progressing (shimmer rail + elapsed clock).
WORKING_STATES = frozenset(
    {DaemonState.TRANSCRIBING, DaemonState.THINKING, DaemonState.ACTING}
)
# States in which the Stop / Cancel control is offered.
STOPPABLE_STATES = frozenset(
    {
        DaemonState.LISTENING,
        DaemonState.TRANSCRIBING,
        DaemonState.THINKING,
        DaemonState.ACTING,
        DaemonState.CONFIRMING,
        DaemonState.PAUSED,
    }
)

_PILL_STATE_CLASSES = (
    "vm-state-listening",
    "vm-state-transcribing",
    "vm-state-thinking",
    "vm-state-acting",
    "vm-state-confirming",
    "vm-state-paused",
    "vm-state-error",
    "vm-state-offline",
)

_MODE_CLASSES = (
    "vm-mode-drive",
    "vm-mode-guide",
    "vm-mode-dry-run",
)

_CARD_KIND_CLASSES = (
    "vm-card-prompt",
    "vm-card-answer",
    "vm-card-error",
)

_MODE_LABELS = {
    ExecutionMode.DRIVE: "ACT",
    ExecutionMode.GUIDE: "POINT",
    ExecutionMode.DRY_RUN: "PREVIEW",
}

_MODE_ORDER = (
    ExecutionMode.DRIVE,
    ExecutionMode.GUIDE,
    ExecutionMode.DRY_RUN,
)

_MODE_ICONS = {
    ExecutionMode.DRIVE: "mode-act",
    ExecutionMode.GUIDE: "mode-point",
    ExecutionMode.DRY_RUN: "mode-preview",
}

_MODE_TOOLTIPS = {
    ExecutionMode.DRIVE: (
        "Mode: Act (drive) — VoiceMagic sees your screen and clicks, scrolls, or types.\n"
        "Click to switch to Point (guide) mode."
    ),
    ExecutionMode.GUIDE: (
        "Mode: Point (guide) — Highlights UI elements on screen without clicking.\n"
        "Click to switch to Preview (dry-run) mode."
    ),
    ExecutionMode.DRY_RUN: (
        "Mode: Preview (dry-run) — Plans actions and shows what would happen without acting.\n"
        "Click to switch to Act (drive) mode."
    ),
}

_MODE_PLACEHOLDERS = {
    ExecutionMode.DRIVE: "Ask VoiceMagic to do something…",
    ExecutionMode.GUIDE: "Ask VoiceMagic to point at something…",
    ExecutionMode.DRY_RUN: "Preview a command without acting…",
}

_STATE_FRIENDLY_LABELS = {
    DaemonState.IDLE: "READY",
    DaemonState.LISTENING: "LISTENING",
    DaemonState.TRANSCRIBING: "TRANSCRIBING",
    DaemonState.THINKING: "THINKING",
    DaemonState.CONFIRMING: "CONFIRM",
    DaemonState.ACTING: "ACTING",
    DaemonState.PAUSED: "PAUSED",
    DaemonState.ERROR: "ERROR",
}

LISTEN_CAPTION = "LISTENING · PAUSE SPEAKING TO AUTO-SEND (OR SUPER+SHIFT+V)"
AUTOPILOT_LISTEN_CAPTION = "AUTOPILOT · SPEAK FREELY, PAUSE TO ACT"
CHROME_TOOLTIP = "Drag to move · Double-click to re-center · Right-click for menu"
OFFLINE_FALLBACK_REASON = "Waiting for voicemagicd"

# (lead-in word, keycap chord or None for the grip glyph, action word)
_KEY_HINTS: tuple[tuple[str, Optional[str], str], ...] = (
    ("", "Super+Alt+V", "toggle"),
    ("Hold", "Super+Shift+V", "talk"),
    ("", "Super+Alt+Esc", "stop"),
    ("", "R-Click", "menu"),
)


# ---------------------------------------------------------------------------
# Pure helpers (unit-tested without a display)
# ---------------------------------------------------------------------------


def format_duration_ms(ms: float) -> str:
    """Compact human duration: `420ms`, `1.2s`, `14s`, `1m 05s`."""
    try:
        value = float(ms)
    except (TypeError, ValueError):
        return ""
    if not math.isfinite(value) or value <= 0.0:
        return ""
    if value < 1000.0:
        return f"{int(round(value))}ms"
    seconds = value / 1000.0
    if seconds < 9.95:
        return f"{seconds:.1f}s"
    if seconds < 59.5:
        return f"{int(round(seconds))}s"
    whole = int(round(seconds))
    return f"{whole // 60}m {whole % 60:02d}s"


def format_turn_meta(total_ms: float, steps_executed: int) -> str:
    """Latency / step summary for the response card pill, e.g. `1.2s · 1 step`."""
    parts: list[str] = []
    duration = format_duration_ms(total_ms)
    if duration:
        parts.append(duration)
    steps = int(steps_executed) if steps_executed and steps_executed > 0 else 0
    if steps:
        parts.append(f"{steps} step" if steps == 1 else f"{steps} steps")
    return " · ".join(parts)


def stage_text_for(state: DaemonState, detail: Optional[str]) -> str:
    """Single-line stage label: the daemon's detail when present, else a friendly default."""
    cleaned = " ".join((detail or "").split())
    if cleaned:
        return cleaned
    return _STATE_FRIENDLY_LABELS.get(state, state.display_label())


def stop_label_for(state: DaemonState) -> str:
    """`Cancel` discards a recording; `Stop` halts a running turn."""
    return "Cancel" if state == DaemonState.LISTENING else "Stop"


def bar_input_rect(
    surface_w: int,
    surface_h: int,
    margin: tuple[int, int, int, int] = BAR_SHADOW_MARGIN,
) -> tuple[int, int, int, int]:
    """Pointer-interactive rectangle of the island inside its (larger) layer surface.

    The shadow gutter around the island must stay click-through, so only the
    island's own box accepts input. Returns `(x, y, w, h)`; `w`/`h` are 0 when
    the surface is too small to contain an island.
    """
    top, right, bottom, left = margin
    w = max(0, int(surface_w) - left - right)
    h = max(0, int(surface_h) - top - bottom)
    return (int(left), int(top), w, h)


def resolve_bar_position_path(explicit: Optional[Path] = None) -> Path:
    """Return path used to persist the floating bar's (x, y) position across restarts."""
    if explicit is not None:
        return Path(explicit).expanduser()
    state_home = os.environ.get("XDG_STATE_HOME", "").strip()
    base = Path(state_home).expanduser() if state_home else (Path.home() / ".local" / "state")
    return base / "voicemagic" / "bar-position.json"


def parse_hypr_cursorpos(raw: str) -> Optional[tuple[int, int]]:
    """Parse Hyprland `cursorpos` response (`"1234, 567"`) into `(x, y)`."""
    parts = raw.strip().split(",")
    if len(parts) != 2:
        return None
    try:
        return (int(parts[0].strip()), int(parts[1].strip()))
    except ValueError:
        return None


def query_hyprland_cursor_pos(socket_path: Optional[str] = None) -> Optional[tuple[int, int]]:
    """Read global pointer `(x, y)` directly from Hyprland's UNIX socket (~0.03 ms).

    Using global compositor coordinates makes Layer-Shell dragging purely open-loop:
    `new_pos = global_cursor - grab_offset`, eliminating surface-local feedback wobble.
    """
    path = socket_path
    if not path:
        runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
        sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE", "").strip()
        if not runtime or not sig:
            return None
        path = os.path.join(runtime, "hypr", sig, ".socket.sock")
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(0.05)
            sock.connect(path)
            sock.sendall(b"cursorpos")
            data = sock.recv(64)
        return parse_hypr_cursorpos(data.decode("utf-8", errors="ignore"))
    except OSError:
        return None


def load_saved_bar_position(path: Optional[Path] = None) -> Optional[tuple[int, int]]:
    """Load persisted `(x, y)` coordinates if present and valid."""
    target = resolve_bar_position_path(path)
    try:
        raw = json.loads(target.read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            x = raw.get("x")
            y = raw.get("y")
            if isinstance(x, (int, float)) and isinstance(y, (int, float)):
                if math.isfinite(x) and math.isfinite(y):
                    return (int(round(x)), int(round(y)))
    except (OSError, ValueError, TypeError):
        pass
    return None


def save_bar_position(x: int, y: int, path: Optional[Path] = None) -> bool:
    """Persist `(x, y)` coordinates atomically with owner-only permissions."""
    target = resolve_bar_position_path(path)
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            os.chmod(target.parent, 0o700)
        except OSError:
            pass
        tmp = target.with_suffix(".tmp")
        tmp.write_text(json.dumps({"x": int(x), "y": int(y)}) + "\n", encoding="utf-8")
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
        os.replace(tmp, target)
        return True
    except OSError as exc:
        log.debug("Could not persist bar position to %s: %s", target, exc)
        return False


def _wrapping_label(css_class: str, *, lines: int = 0, max_chars: int = 46) -> Gtk.Label:
    """Left-aligned wrapping label that fills its row without widening the island."""
    label = Gtk.Label(label="")
    label.set_xalign(0.0)
    label.set_hexpand(True)
    label.set_wrap(True)
    label.set_wrap_mode(Pango.WrapMode.WORD_CHAR)
    label.set_max_width_chars(max_chars)
    if lines > 0:
        label.set_lines(lines)
        label.set_ellipsize(Pango.EllipsizeMode.END)
    label.add_css_class(css_class)
    return label


def _set_accessible_label(widget: Gtk.Widget, text: str) -> None:
    try:
        widget.update_property([Gtk.AccessibleProperty.LABEL], [text])
    except (AttributeError, TypeError) as exc:  # older PyGObject bindings
        log.debug("Could not set accessible label %r: %s", text, exc)


class CommandBarWindow(Gtk.Window):
    """Floating draggable Wayland Layer-Shell command island + confirmation card."""

    def __init__(
        self,
        *,
        application: Optional[Gtk.Application] = None,
        send_message: Optional[Callable[[ClientMessage], bool]] = None,
        on_quit: Optional[Callable[[], None]] = None,
        on_open_settings: Optional[Callable[[], None]] = None,
        start_visible: bool = True,
        position_path: Optional[Path] = None,
        palette: Optional[ThemePalette] = None,
    ) -> None:
        super().__init__(application=application)
        self._send_message = send_message
        self._on_quit = on_quit
        self._on_open_settings = on_open_settings
        self._position_path = position_path
        self._palette: ThemePalette = palette or default_palette()
        self._connected = False
        self._offline_reason = OFFLINE_FALLBACK_REASON
        self._awaiting_first_status = True
        self._state = DaemonState.IDLE
        self._mode = ExecutionMode.DRIVE
        self._autopilot = False
        self._desired_visible = start_visible
        self._parked = False
        self._syncing_mic = False
        self._keyboard_yielded = False

        # Stage drawer model.
        self._stage_detail = ""
        self._note_text = ""
        self._note_timer_id: Optional[int] = None
        self._last_idle_detail = ""
        self._last_error_detail = ""
        self._turn_started_mono: Optional[float] = None
        self._stage_clock_id: Optional[int] = None

        # Response card model.
        self._card_visible = False
        self._card_dismissed = False
        self._last_prompt = ""

        self._confirm = ConfirmController()
        self._confirm_timer_id: Optional[int] = None
        self._confirm_last_tick_mono: float = 0.0

        # Draggable floating position state (Layer-Shell TOP + LEFT margins).
        self._pos_x: int = 0
        self._pos_y: int = BAR_MARGIN_TOP_PX
        self._dragging = False
        self._drag_global_grab: Optional[tuple[int, int]] = None
        self._drag_tick_id: Optional[int] = None
        self._last_drag_apply_mono: float = 0.0
        self._bound_surface: Optional[Gdk.Surface] = None

        # CRITICAL: initialize gtk4-layer-shell BEFORE realizing or presenting.
        self._layer_shell_ready = False
        if Gdk.Display.get_default() is not None and Gtk4LayerShell.is_supported():
            Gtk4LayerShell.init_for_window(self)
            Gtk4LayerShell.set_layer(self, Gtk4LayerShell.Layer.OVERLAY)
            Gtk4LayerShell.set_namespace(self, BAR_NAMESPACE)
            Gtk4LayerShell.set_anchor(self, Gtk4LayerShell.Edge.TOP, True)
            Gtk4LayerShell.set_anchor(self, Gtk4LayerShell.Edge.LEFT, True)
            Gtk4LayerShell.set_keyboard_mode(self, Gtk4LayerShell.KeyboardMode.ON_DEMAND)
            Gtk4LayerShell.set_exclusive_zone(self, 0)
            self._layer_shell_ready = True
        else:
            log.warning("Gtk4LayerShell reports unsupported; bar running in fallback window mode")

        self.set_decorated(False)
        self.set_resizable(False)
        self.set_default_size(BAR_WINDOW_WIDTH_PX, -1)
        self.add_css_class("voicemagic-bar-window")

        self._build_ui()
        self._install_key_controller()
        self._init_bar_position()
        self._refresh_mode_visuals()
        self._refresh_status_visuals()

        self.connect("realize", self._on_surface_ready)
        self.connect("map", self._on_surface_ready)
        # Never exit on window close — hide back to the top bar unless explicitly quit via right-click.
        self.connect("close-request", self._on_window_close_request)

    @property
    def layer_shell_ready(self) -> bool:
        return self._layer_shell_ready

    @property
    def confirm_controller(self) -> ConfirmController:
        return self._confirm

    @property
    def bar_position(self) -> tuple[int, int]:
        return (self._pos_x, self._pos_y)

    def apply_theme(self, palette: ThemePalette) -> None:
        """Re-tint the Cairo-drawn widgets (CSS-driven parts follow the provider)."""
        self._palette = palette
        for widget in (self._orb, self._wave, self._rail, self._countdown_bar):
            widget.set_palette(palette)

    # ------------------------------------------------------------------
    # Position & drag helpers
    # ------------------------------------------------------------------

    def _current_monitor_size(self) -> tuple[int, int]:
        display = Gdk.Display.get_default()
        if display is not None:
            surface = self.get_surface()
            if surface is not None:
                mon = display.get_monitor_at_surface(surface)
                if mon is not None:
                    geo = mon.get_geometry()
                    if geo.width > 0 and geo.height > 0:
                        return (int(geo.width), int(geo.height))
            monitors = display.get_monitors()
            if monitors is not None and monitors.get_n_items() > 0:
                mon = monitors.get_item(0)
                if mon is not None:
                    geo = mon.get_geometry()
                    if geo.width > 0 and geo.height > 0:
                        return (int(geo.width), int(geo.height))
        return (1920, 1080)

    def _current_bar_size(self) -> tuple[int, int]:
        w = self.get_width() or BAR_WINDOW_WIDTH_PX
        h = self.get_height() or 120
        return (max(200, int(w)), max(80, int(h)))

    def _default_top_margin(self) -> int:
        # The surface starts above the island by the shadow gutter; compensate so the
        # visible island sits BAR_MARGIN_TOP_PX below the screen edge.
        return max(BAR_EDGE_MARGIN_PX, BAR_MARGIN_TOP_PX - BAR_SHADOW_MARGIN[0])

    def _apply_bar_position(self, x: int, y: int, *, force: bool = False) -> None:
        sw, sh = self._current_monitor_size()
        bw, bh = self._current_bar_size()
        cx, cy = clamp_bar_position(x, y, bw, bh, sw, sh, edge_margin=BAR_EDGE_MARGIN_PX)
        if not force and cx == self._pos_x and cy == self._pos_y:
            return
        self._pos_x = cx
        self._pos_y = cy
        if self._layer_shell_ready:
            Gtk4LayerShell.set_margin(self, Gtk4LayerShell.Edge.LEFT, cx)
            Gtk4LayerShell.set_margin(self, Gtk4LayerShell.Edge.TOP, cy)

    def _init_bar_position(self) -> None:
        sw, _sh = self._current_monitor_size()
        saved = load_saved_bar_position(self._position_path)
        if saved is not None:
            self._apply_bar_position(saved[0], saved[1], force=True)
        else:
            dx, dy = default_bar_position(
                BAR_WINDOW_WIDTH_PX, sw, top_margin=self._default_top_margin()
            )
            self._apply_bar_position(dx, dy, force=True)

    def recenter_bar(self) -> None:
        sw, _ = self._current_monitor_size()
        bw, _ = self._current_bar_size()
        dx, dy = default_bar_position(bw, sw, top_margin=self._default_top_margin())
        self._apply_bar_position(dx, dy, force=True)
        save_bar_position(self._pos_x, self._pos_y, self._position_path)

    def _stop_drag_tick(self) -> None:
        if self._drag_tick_id is not None:
            self.remove_tick_callback(self._drag_tick_id)
            self._drag_tick_id = None

    def _sync_global_drag_position(self) -> bool:
        if self._drag_global_grab is None:
            return False
        cur = query_hyprland_cursor_pos()
        if cur is None:
            return False
        grab_dx, grab_dy = self._drag_global_grab
        self._apply_bar_position(cur[0] - grab_dx, cur[1] - grab_dy)
        return True

    def _on_drag_tick(self, _widget: Gtk.Widget, _frame_clock: Gdk.FrameClock) -> bool:
        if not self._dragging or self._drag_global_grab is None:
            self._drag_tick_id = None
            return False
        self._sync_global_drag_position()
        return True

    def _is_drag_surface(self, x: float, y: float) -> bool:
        """True when `(x, y)` (island coordinates) is chrome or empty island surface.

        Presses that land on a button, the prompt entry, or the confirmation card
        belong to those controls and never start a window move.
        """
        target = self._pill.pick(x, y, Gtk.PickFlags.DEFAULT)
        if target is None:
            return False
        widget: Optional[Gtk.Widget] = target
        while widget is not None and widget is not self._pill:
            if isinstance(widget, (Gtk.Button, Gtk.Entry, Gtk.Text)):
                return False
            if widget is self._confirm_card:
                return False
            widget = widget.get_parent()
        return True

    def _on_drag_begin(
        self,
        gesture: Gtk.GestureDrag,
        start_x: float,
        start_y: float,
    ) -> None:
        if not self._is_drag_surface(start_x, start_y):
            gesture.set_state(Gtk.EventSequenceState.DENIED)
            return

        self._dragging = True
        self._last_drag_apply_mono = 0.0
        self._pill.add_css_class("vm-dragging")
        self._chrome.set_cursor_from_name("grabbing")
        self._pill.set_cursor_from_name("grabbing")
        self._stop_drag_tick()

        cur = query_hyprland_cursor_pos()
        if cur is not None:
            self._drag_global_grab = (cur[0] - self._pos_x, cur[1] - self._pos_y)
            self._drag_tick_id = self.add_tick_callback(self._on_drag_tick)
        else:
            self._drag_global_grab = None

    def _on_drag_update(
        self,
        _gesture: Gtk.GestureDrag,
        offset_x: float,
        offset_y: float,
    ) -> None:
        if not self._dragging or not self._layer_shell_ready:
            return
        if self._drag_global_grab is not None:
            # Open-loop global cursor tracking: zero feedback oscillation.
            self._sync_global_drag_position()
            return
        # Fallback for non-Hyprland compositors: rate-limit relative updates cleanly.
        now = time.monotonic()
        if (now - self._last_drag_apply_mono) < FALLBACK_DRAG_INTERVAL_S:
            return
        dx = int(round(offset_x))
        dy = int(round(offset_y))
        if dx == 0 and dy == 0:
            return
        self._last_drag_apply_mono = now
        self._apply_bar_position(self._pos_x + dx, self._pos_y + dy)

    def _finish_drag(self) -> None:
        if not self._dragging:
            # A press on a control (denied in drag-begin) never moved the island.
            self._stop_drag_tick()
            self._drag_global_grab = None
            return
        if self._layer_shell_ready and self._drag_global_grab is not None:
            self._sync_global_drag_position()
        self._stop_drag_tick()
        self._dragging = False
        self._drag_global_grab = None
        self._pill.remove_css_class("vm-dragging")
        self._chrome.set_cursor_from_name("grab")
        self._pill.set_cursor(None)
        save_bar_position(self._pos_x, self._pos_y, self._position_path)

    def _on_drag_end(
        self,
        _gesture: Gtk.GestureDrag,
        _offset_x: float,
        _offset_y: float,
    ) -> None:
        self._finish_drag()

    def _on_drag_cancel(self, _gesture: Gtk.GestureDrag, _sequence: object) -> None:
        self._finish_drag()

    def _on_handle_click(
        self,
        _gesture: Gtk.GestureClick,
        n_press: int,
        x: float,
        y: float,
    ) -> None:
        if n_press == 2 and self._is_drag_surface(x, y):
            self.recenter_bar()

    # ------------------------------------------------------------------
    # Click-through shadow gutter
    # ------------------------------------------------------------------

    def _on_surface_ready(self, _widget: Gtk.Widget) -> None:
        surface = self.get_surface()
        if surface is not None and surface is not self._bound_surface:
            self._bound_surface = surface
            try:
                surface.connect("layout", lambda *_args: self._apply_input_region())
            except TypeError:
                pass
        self._apply_input_region()

    def _apply_input_region(self) -> None:
        """Accept pointer input on the island only; its shadow gutter stays click-through."""
        surface = self.get_surface()
        if surface is None or not hasattr(surface, "set_input_region"):
            return
        x, y, w, h = bar_input_rect(surface.get_width(), surface.get_height())
        if w <= 0 or h <= 0:
            return
        try:
            surface.set_input_region(cairo.Region(cairo.RectangleInt(x, y, w, h)))
        except Exception as exc:
            log.debug("Failed setting bar input region: %s", exc)

    # ------------------------------------------------------------------
    # UI construction
    # ------------------------------------------------------------------

    def _build_ui(self) -> None:
        self._pill = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
        self._pill.set_size_request(BAR_WINDOW_WIDTH_PX, -1)
        self._pill.set_overflow(Gtk.Overflow.HIDDEN)
        self._pill.add_css_class("vm-pill")
        self.set_child(self._pill)

        # Window move: one gesture on the island, filtered to chrome / empty surface.
        drag_gesture = Gtk.GestureDrag()
        drag_gesture.set_button(Gdk.BUTTON_PRIMARY)
        drag_gesture.connect("drag-begin", self._on_drag_begin)
        drag_gesture.connect("drag-update", self._on_drag_update)
        drag_gesture.connect("drag-end", self._on_drag_end)
        drag_gesture.connect("cancel", self._on_drag_cancel)
        self._pill.add_controller(drag_gesture)

        dbl_click = Gtk.GestureClick()
        dbl_click.set_button(Gdk.BUTTON_PRIMARY)
        dbl_click.connect("released", self._on_handle_click)
        self._pill.add_controller(dbl_click)

        right_click = Gtk.GestureClick()
        right_click.set_button(Gdk.BUTTON_SECONDARY)
        right_click.connect("pressed", self._on_right_click)
        self._pill.add_controller(right_click)

        self._build_header_bar()
        self._build_main_row()
        self._build_listen_drawer()
        self._build_stage_drawer()
        self._build_response_card()
        self._build_confirm_card()
        self._build_hint_strip()
        self._build_context_menu()

    def _make_revealer(
        self,
        transition: Gtk.RevealerTransitionType = Gtk.RevealerTransitionType.SLIDE_DOWN,
    ) -> Gtk.Revealer:
        revealer = Gtk.Revealer()
        revealer.set_transition_type(transition)
        revealer.set_transition_duration(REVEAL_MS)
        revealer.set_reveal_child(False)
        return revealer

    def _build_header_bar(self) -> None:
        """Top Omarchy architectural title bar: grip + glyph + title/state + segmented mode bar + hide."""
        header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        header.set_valign(Gtk.Align.CENTER)
        header.add_css_class("vm-header-bar")
        self._pill.append(header)

        # Left chrome: grip + sharp Omarchy telemetry glyph + title + status (full drag handle).
        self._chrome = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        self._chrome.set_hexpand(True)
        self._chrome.set_valign(Gtk.Align.CENTER)
        self._chrome.add_css_class("vm-chrome")
        self._chrome.set_cursor_from_name("grab")
        self._chrome.set_tooltip_text(CHROME_TOOLTIP)
        header.append(self._chrome)

        grip = IconWidget("grip", 12)
        grip.add_css_class("vm-grip")
        self._chrome.append(grip)

        self._orb = LivingOrbWidget(20, self._palette)
        self._orb.set_valign(Gtk.Align.CENTER)
        self._chrome.append(self._orb)

        title = Gtk.Label(label="VOICEMAGIC")
        title.set_xalign(0.0)
        title.add_css_class("vm-header-title")
        self._chrome.append(title)

        sep = Gtk.Label(label="·")
        sep.add_css_class("vm-hint-sep")
        self._chrome.append(sep)

        self._header_status = Gtk.Label(label=_STATE_FRIENDLY_LABELS[self._state])
        self._header_status.set_xalign(0.0)
        self._header_status.set_hexpand(True)
        self._header_status.add_css_class("vm-header-status")
        self._chrome.append(self._header_status)

        # Hands-free Autopilot toggle (continuously listens and acts when speech pauses).
        self._autopilot_btn = Gtk.Button(label="AUTO")
        self._autopilot_btn.set_valign(Gtk.Align.CENTER)
        self._autopilot_btn.set_tooltip_text(
            "Autopilot (hands-free): continuously listens and automatically acts when you stop speaking"
        )
        self._autopilot_btn.add_css_class("vm-auto-btn")
        self._autopilot_btn.connect("clicked", self._on_autopilot_clicked)
        header.append(self._autopilot_btn)

        # Crisp 3-way rectangular mode switcher [ ACT | POINT | PREVIEW ] matching Omarchy style.
        self._mode_seg = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
        self._mode_seg.set_valign(Gtk.Align.CENTER)
        self._mode_seg.add_css_class("vm-mode-seg")
        header.append(self._mode_seg)

        self._mode_seg_btns: dict[ExecutionMode, Gtk.Button] = {}
        for mode in _MODE_ORDER:
            btn = Gtk.Button(label=_MODE_LABELS[mode])
            btn.set_valign(Gtk.Align.CENTER)
            btn.set_tooltip_text(_MODE_TOOLTIPS[mode])
            btn.add_css_class("vm-mode-seg-btn")
            btn.connect("clicked", lambda _b, m=mode: self._set_mode_direct(m))
            self._mode_seg.append(btn)
            self._mode_seg_btns[mode] = btn

        # Preserve `_mode_btn` attribute & `.vm-mode-{mode}` classes for test/API compatibility.
        self._mode_btn = self._mode_seg
        self._mode_icon = IconWidget(_MODE_ICONS[self._mode], 12)
        self._mode_label = Gtk.Label(label=_MODE_LABELS[self._mode])

        # Open native Omarchy Settings window.
        self._settings_btn = Gtk.Button(label="⚙")
        self._settings_btn.set_valign(Gtk.Align.CENTER)
        self._settings_btn.set_margin_start(2)
        self._settings_btn.set_tooltip_text("Settings (providers, voice, autopilot, safety)")
        self._settings_btn.add_css_class("vm-settings-btn")
        _set_accessible_label(self._settings_btn, "Open settings")
        self._settings_btn.connect("clicked", self._on_settings_clicked)
        header.append(self._settings_btn)

        # Hide to top bar (never exits; right-click for Quit).
        self._close_btn = Gtk.Button()
        self._close_btn.set_valign(Gtk.Align.CENTER)
        self._close_btn.set_margin_start(1)
        self._close_btn.set_tooltip_text("Hide to top bar (Super+Alt+V to reopen · Right-click to quit)")
        self._close_btn.add_css_class("vm-close-btn")
        _set_accessible_label(self._close_btn, "Hide to top bar")
        self._close_btn.set_child(IconWidget("close", 10))
        self._close_btn.connect("clicked", self._on_close_clicked)
        header.append(self._close_btn)

    def _build_main_row(self) -> None:
        row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
        row.set_valign(Gtk.Align.CENTER)
        row.add_css_class("vm-main-row")
        self._pill.append(row)

        prompt_glyph = Gtk.Label(label="›")
        prompt_glyph.add_css_class("vm-prompt-glyph")
        row.append(prompt_glyph)

        # Prompt.
        self._entry = Gtk.Entry()
        self._entry.set_hexpand(True)
        self._entry.set_valign(Gtk.Align.CENTER)
        self._entry.set_margin_start(2)
        self._entry.set_width_chars(8)
        self._entry.set_max_width_chars(8)
        self._entry.set_has_frame(False)
        self._entry.set_placeholder_text(_MODE_PLACEHOLDERS[self._mode])
        self._entry.add_css_class("vm-entry")
        self._entry.connect("activate", self._on_entry_activate)
        self._entry.connect("changed", self._on_entry_changed)
        row.append(self._entry)

        # Stop / Cancel: present only while a turn is in flight.
        self._stop_revealer = self._make_revealer(Gtk.RevealerTransitionType.SLIDE_LEFT)
        self._stop_revealer.set_valign(Gtk.Align.CENTER)
        row.append(self._stop_revealer)

        self._stop_btn = Gtk.Button()
        self._stop_btn.set_valign(Gtk.Align.CENTER)
        self._stop_btn.set_margin_start(6)
        self._stop_btn.set_tooltip_text("Cancel or stop active turn (Esc / Super+Alt+Esc)")
        self._stop_btn.add_css_class("vm-stop-btn")
        stop_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=5)
        stop_box.append(IconWidget("stop", 9))
        self._stop_label = Gtk.Label(label=stop_label_for(self._state))
        stop_box.append(self._stop_label)
        self._stop_btn.set_child(stop_box)
        self._stop_btn.connect("clicked", self._on_stop_clicked)
        self._stop_revealer.set_child(self._stop_btn)

        # Microphone: sharp rectangular button when idle, solid emerald SEND while recording.
        self._mic_btn = Gtk.ToggleButton()
        self._mic_btn.set_valign(Gtk.Align.CENTER)
        self._mic_btn.set_margin_start(6)
        self._mic_btn.set_tooltip_text(
            "Click to record voice, click again to send (or hold Super+Shift+V)"
        )
        self._mic_btn.add_css_class("vm-round-btn")
        self._mic_btn.add_css_class("vm-mic-btn")
        _set_accessible_label(self._mic_btn, "Talk")
        mic_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=5)
        mic_box.set_halign(Gtk.Align.CENTER)
        self._mic_icon = IconWidget("mic", 14)
        self._mic_label = Gtk.Label(label="SEND")
        self._mic_label.set_visible(False)
        mic_box.append(self._mic_icon)
        mic_box.append(self._mic_label)
        self._mic_btn.set_child(mic_box)
        self._mic_btn.connect("toggled", self._on_mic_toggled)
        row.append(self._mic_btn)

        # Send typed prompt.
        self._send_btn = Gtk.Button()
        self._send_btn.set_valign(Gtk.Align.CENTER)
        self._send_btn.set_margin_start(5)
        self._send_btn.set_tooltip_text("Run typed command (Enter)")
        self._send_btn.add_css_class("vm-round-btn")
        self._send_btn.add_css_class("vm-send-btn")
        _set_accessible_label(self._send_btn, "Send")
        self._send_btn.set_child(IconWidget("send", 14))
        self._send_btn.connect("clicked", self._on_send_clicked)
        row.append(self._send_btn)

    def _build_context_menu(self) -> None:
        """Right-click Omarchy popover menu for hiding, re-centering, mode switching, or quitting."""
        self._context_popover = Gtk.Popover()
        self._context_popover.set_parent(self._pill)
        self._context_popover.set_has_arrow(False)
        self._context_popover.add_css_class("vm-context-menu")

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        self._context_popover.set_child(box)

        def add_item(label: str, cb: Callable[[], None], *, quit_style: bool = False) -> Gtk.Button:
            btn = Gtk.Button(label=label)
            btn.add_css_class("vm-menu-item")
            if quit_style:
                btn.add_css_class("vm-menu-quit")
            child = btn.get_child()
            if isinstance(child, Gtk.Label):
                child.set_xalign(0.0)
            btn.connect("clicked", lambda _b: (self._context_popover.popdown(), cb()))
            box.append(btn)
            return btn

        add_item("HIDE TO TOP BAR", self._hide_to_bar)
        add_item("RE-CENTER BAR", self.recenter_bar)
        add_item("TOGGLE AUTOPILOT (HANDS-FREE)", self._toggle_autopilot)
        add_item("STOP ACTIVE TURN", lambda: self._on_stop_clicked(self._stop_btn))
        box.append(Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL))
        add_item("MODE: ACT (DRIVE)", lambda: self._set_mode_direct(ExecutionMode.DRIVE))
        add_item("MODE: POINT (GUIDE)", lambda: self._set_mode_direct(ExecutionMode.GUIDE))
        add_item("MODE: PREVIEW (DRY-RUN)", lambda: self._set_mode_direct(ExecutionMode.DRY_RUN))
        box.append(Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL))
        add_item("SETTINGS…", self._open_settings)
        add_item("QUIT VOICEMAGIC", self._request_quit, quit_style=True)

    def _build_listen_drawer(self) -> None:
        self._listen_revealer = self._make_revealer()
        self._pill.append(self._listen_revealer)

        drawer = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        drawer.add_css_class("vm-listen-drawer")
        self._listen_revealer.set_child(drawer)

        self._wave = VoiceWaveWidget(40, self._palette)
        drawer.append(self._wave)

        self._listen_caption = Gtk.Label(label=LISTEN_CAPTION)
        self._listen_caption.set_xalign(0.5)
        self._listen_caption.set_ellipsize(Pango.EllipsizeMode.END)
        self._listen_caption.set_max_width_chars(40)
        self._listen_caption.add_css_class("vm-listen-caption")
        drawer.append(self._listen_caption)

    def _build_stage_drawer(self) -> None:
        self._stage_revealer = self._make_revealer()
        self._pill.append(self._stage_revealer)

        self._stage_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
        self._stage_revealer.set_child(self._stage_box)

        self._rail = ShimmerRailWidget(3, self._palette)
        self._stage_box.append(self._rail)

        stage_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        stage_row.add_css_class("vm-stage-row")
        self._stage_box.append(stage_row)

        self._stage_label = Gtk.Label(label="")
        self._stage_label.set_xalign(0.0)
        self._stage_label.set_hexpand(True)
        self._stage_label.set_single_line_mode(True)
        self._stage_label.set_ellipsize(Pango.EllipsizeMode.END)
        self._stage_label.set_max_width_chars(40)
        self._stage_label.add_css_class("vm-stage-label")
        stage_row.append(self._stage_label)

        self._stage_elapsed = Gtk.Label(label="")
        self._stage_elapsed.set_xalign(1.0)
        self._stage_elapsed.add_css_class("vm-stage-elapsed")
        stage_row.append(self._stage_elapsed)

    def _build_response_card(self) -> None:
        self._response_revealer = self._make_revealer()
        self._pill.append(self._response_revealer)

        self._response_card = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        self._response_card.add_css_class("vm-response-card")
        self._response_card.add_css_class("vm-card-prompt")
        self._response_revealer.set_child(self._response_card)

        edge = Gtk.Box()
        edge.set_vexpand(True)
        edge.add_css_class("vm-card-edge")
        self._response_card.append(edge)

        content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=3)
        content.set_hexpand(True)
        self._response_card.append(content)

        top = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        content.append(top)

        self._card_kicker = Gtk.Label(label="")
        self._card_kicker.set_xalign(0.0)
        self._card_kicker.set_hexpand(True)
        self._card_kicker.add_css_class("vm-card-kicker")
        top.append(self._card_kicker)

        self._card_meta = Gtk.Label(label="")
        self._card_meta.set_valign(Gtk.Align.CENTER)
        self._card_meta.set_visible(False)
        self._card_meta.add_css_class("vm-meta-pill")
        top.append(self._card_meta)

        self._dismiss_btn = Gtk.Button()
        self._dismiss_btn.set_valign(Gtk.Align.CENTER)
        self._dismiss_btn.set_tooltip_text("Dismiss")
        self._dismiss_btn.add_css_class("vm-dismiss-btn")
        _set_accessible_label(self._dismiss_btn, "Dismiss")
        self._dismiss_btn.set_child(IconWidget("close", 9))
        self._dismiss_btn.connect("clicked", self._on_card_dismiss)
        top.append(self._dismiss_btn)

        self._card_prompt = _wrapping_label("vm-card-prompt-text", lines=2)
        self._card_prompt.set_visible(False)
        content.append(self._card_prompt)

        self._card_body = _wrapping_label("vm-card-body", lines=6)
        self._card_body.set_visible(False)
        content.append(self._card_body)

    def _build_confirm_card(self) -> None:
        self._confirm_revealer = self._make_revealer()
        self._pill.append(self._confirm_revealer)

        self._confirm_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=7)
        self._confirm_card.add_css_class("vm-confirm-card")
        self._confirm_revealer.set_child(self._confirm_card)

        # Pause countdown while pointer hovers over confirmation card.
        motion = Gtk.EventControllerMotion()
        motion.connect("enter", self._on_confirm_hover_enter)
        motion.connect("leave", self._on_confirm_hover_leave)
        self._confirm_card.add_controller(motion)

        confirm_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=7)
        self._confirm_card.append(confirm_hdr)

        shield = IconWidget("shield", 15)
        shield.add_css_class("vm-confirm-icon")
        confirm_hdr.append(shield)

        confirm_title = Gtk.Label(label="Confirm action")
        confirm_title.set_xalign(0.0)
        confirm_title.set_hexpand(True)
        confirm_title.add_css_class("vm-confirm-title")
        confirm_hdr.append(confirm_title)

        self._risk_badge = Gtk.Label(label="Risk 0.00")
        self._risk_badge.set_valign(Gtk.Align.CENTER)
        self._risk_badge.add_css_class("vm-risk-badge")
        confirm_hdr.append(self._risk_badge)

        self._confirm_summary = _wrapping_label("vm-confirm-summary")
        self._confirm_card.append(self._confirm_summary)

        self._confirm_reason = _wrapping_label("vm-confirm-reason")
        self._confirm_card.append(self._confirm_reason)

        self._confirm_steps = _wrapping_label("vm-confirm-steps", max_chars=50)
        self._confirm_card.append(self._confirm_steps)

        self._countdown_bar = CountdownBarWidget(4, self._palette)
        self._countdown_bar.set_margin_top(2)
        self._confirm_card.append(self._countdown_bar)

        confirm_footer = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        self._confirm_card.append(confirm_footer)

        self._countdown_label = Gtk.Label(label="")
        self._countdown_label.set_xalign(0.0)
        self._countdown_label.set_hexpand(True)
        self._countdown_label.set_ellipsize(Pango.EllipsizeMode.END)
        self._countdown_label.set_max_width_chars(34)
        self._countdown_label.add_css_class("vm-countdown-label")
        confirm_footer.append(self._countdown_label)

        self._deny_btn = Gtk.Button(label="Deny")
        self._deny_btn.set_valign(Gtk.Align.CENTER)
        self._deny_btn.set_tooltip_text("Deny (Esc)")
        self._deny_btn.add_css_class("vm-deny-btn")
        self._deny_btn.connect("clicked", self._on_confirm_deny)
        confirm_footer.append(self._deny_btn)

        self._approve_btn = Gtk.Button(label="Approve")
        self._approve_btn.set_valign(Gtk.Align.CENTER)
        self._approve_btn.add_css_class("vm-approve-btn")
        self._approve_btn.connect("clicked", self._on_confirm_approve)
        confirm_footer.append(self._approve_btn)

    def _build_hint_strip(self) -> None:
        self._hints_footer = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=5)
        self._hints_footer.add_css_class("vm-hints")
        self._pill.append(self._hints_footer)

        for index, (lead, chord, action) in enumerate(_KEY_HINTS):
            if index > 0:
                sep = Gtk.Label(label="·")
                sep.set_margin_start(3)
                sep.set_margin_end(3)
                sep.add_css_class("vm-hint-sep")
                self._hints_footer.append(sep)
            if lead:
                lead_label = Gtk.Label(label=lead)
                lead_label.add_css_class("vm-hint-text")
                self._hints_footer.append(lead_label)
            if chord is not None:
                keycap: Gtk.Widget = Gtk.Label(label=chord)
            else:
                keycap = Gtk.Box()
                keycap.append(IconWidget("grip", 11))
            keycap.set_valign(Gtk.Align.CENTER)
            keycap.add_css_class("vm-keycap")
            self._hints_footer.append(keycap)
            action_label = Gtk.Label(label=action)
            action_label.add_css_class("vm-hint-text")
            self._hints_footer.append(action_label)

    def _install_key_controller(self) -> None:
        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        key_ctrl.connect("key-pressed", self._on_key_pressed)
        self.add_controller(key_ctrl)

    # ------------------------------------------------------------------
    # Outgoing client commands
    # ------------------------------------------------------------------

    def _emit(self, msg: ClientMessage) -> bool:
        if self._send_message is None:
            return False
        return bool(self._send_message(msg))

    def _set_mode_direct(self, mode: ExecutionMode) -> None:
        if self._mode == mode:
            return
        self._mode = mode
        self._refresh_mode_visuals()
        self._emit(SetMode(mode=mode))

    def _on_mode_clicked(self, _button: Optional[Gtk.Widget] = None) -> None:
        next_mode = self._mode.next_mode()
        self._mode = next_mode
        self._refresh_mode_visuals()
        self._emit(SetMode(mode=next_mode))

    def _toggle_autopilot(self) -> None:
        target = not self._autopilot
        if self._emit(SetAutopilot(enabled=target)):
            self._autopilot = target
            self._refresh_autopilot_visuals()

    def _on_autopilot_clicked(self, _button: Gtk.Button) -> None:
        self._toggle_autopilot()

    def _open_settings(self) -> None:
        if self._on_open_settings is not None:
            self._on_open_settings()

    def _on_settings_clicked(self, _button: Gtk.Button) -> None:
        self._open_settings()

    def _hide_to_bar(self) -> None:
        was_visible = self._desired_visible
        self._desired_visible = False
        self._sync_visibility()
        if self._connected and was_visible:
            self._emit(ToggleBar())

    def _on_close_clicked(self, _button: Gtk.Button) -> None:
        self._hide_to_bar()

    def _on_window_close_request(self, _window: Gtk.Window) -> bool:
        """Hide to top bar instead of terminating when closed by WM/shortcut."""
        self._hide_to_bar()
        return True

    def _on_right_click(
        self,
        _gesture: Gtk.GestureClick,
        _n_press: int,
        x: float,
        y: float,
    ) -> None:
        rect = Gdk.Rectangle()
        rect.x = int(round(x))
        rect.y = int(round(y))
        rect.width = 1
        rect.height = 1
        self._context_popover.set_pointing_to(rect)
        self._context_popover.popup()

    def _request_quit(self) -> None:
        if self._on_quit is not None:
            self._on_quit()
        else:
            self.destroy()

    def _on_mic_toggled(self, button: Gtk.ToggleButton) -> None:
        if self._syncing_mic:
            return
        if not button.get_active():
            self._emit(PttStop())
            return
        if not self._emit(PttStart()):
            # Nothing is recording: never leave the toggle looking armed.
            self._syncing_mic = True
            try:
                button.set_active(False)
            finally:
                self._syncing_mic = False
            self._show_note("Not connected to voicemagicd")

    def _on_stop_clicked(self, _button: Gtk.Button) -> None:
        if self._confirm.active:
            reply = self._confirm.deny()
            self._collapse_confirm()
            if reply is not None:
                self._emit(reply)
        self._emit(Stop(reason="ui_stop"))

    def _on_send_clicked(self, _button: Gtk.Button) -> None:
        self._submit_entry()

    def _on_entry_activate(self, _entry: Gtk.Entry) -> None:
        self._submit_entry()

    def _on_entry_changed(self, _entry: Gtk.Entry) -> None:
        self._refresh_send_ready()

    def _submit_entry(self) -> None:
        text = self._entry.get_text().strip()
        if not text:
            return
        if not self._emit(SubmitPrompt(text=text)):
            # Keep what was typed so nothing is lost while the daemon is away.
            self._show_note("Not connected to voicemagicd — prompt kept")
            return
        self._entry.set_text("")
        self._show_prompt_card("YOU", text)

    def _on_card_dismiss(self, _button: Gtk.Button) -> None:
        self._card_visible = False
        self._card_dismissed = True
        self._last_prompt = ""
        self._sync_drawers()

    def _on_key_pressed(
        self,
        _controller: Gtk.EventControllerKey,
        keyval: int,
        _keycode: int,
        _state: Gdk.ModifierType,
    ) -> bool:
        if keyval != Gdk.KEY_Escape:
            return False

        if self._confirm.active:
            self._on_confirm_deny(None)
            return True

        if self._state not in (DaemonState.IDLE, DaemonState.ERROR):
            self._emit(Stop(reason="escape"))
            return True

        # Idle: hide bar cleanly and inform daemon so bar_visible stays synced.
        if self._connected:
            self._emit(ToggleBar())
        else:
            self._desired_visible = False
            self._sync_visibility()
        return True

    # ------------------------------------------------------------------
    # Incoming daemon events
    # ------------------------------------------------------------------

    def set_connected(self, connected: bool, reason: str = "") -> None:
        was_connected = self._connected
        self._connected = connected
        if connected:
            if not was_connected:
                # The first status after (re)connecting is a replay, not news.
                self._awaiting_first_status = True
        else:
            self._offline_reason = reason or OFFLINE_FALLBACK_REASON
            self._clear_note()
            if self._confirm.active:
                # Fail closed locally if daemon disconnects mid-confirmation.
                self._confirm.clear()
                self._collapse_confirm()
        self._refresh_status_visuals()

    def handle_status(self, event: StatusEvent) -> None:
        prev_state = self._state
        is_replay = self._awaiting_first_status
        self._awaiting_first_status = False

        self._state = event.state
        self._mode = event.mode
        self._autopilot = bool(event.autopilot)
        self._desired_visible = event.bar_visible
        detail = " ".join((event.detail or "").split())

        if event.state in WORKING_STATES or event.state == DaemonState.PAUSED:
            self._clear_note()
            self._stage_detail = detail
        else:
            self._stage_detail = ""

        if event.state == DaemonState.LISTENING and prev_state != DaemonState.LISTENING:
            # A new spoken turn: the previous prompt no longer describes what follows.
            self._clear_note()
            self._last_prompt = ""

        if event.state == DaemonState.ERROR:
            if detail and (prev_state != DaemonState.ERROR or detail != self._last_error_detail):
                self._show_result_card("error", "ERROR", detail)
            self._last_error_detail = detail
        else:
            self._last_error_detail = ""

        if event.state == DaemonState.IDLE:
            if detail and not is_replay:
                if prev_state != DaemonState.IDLE or detail != self._last_idle_detail:
                    self._show_note(detail)
            self._last_idle_detail = detail
        else:
            self._last_idle_detail = ""

        # Status replay only back-fills an empty card the user has not dismissed.
        if not self._card_visible and not self._card_dismissed:
            answer = (event.last_answer or "").strip()
            transcript = (event.last_transcript or "").strip()
            if answer:
                self._last_prompt = transcript
                self._show_result_card("answer", "ANSWER", answer)
            elif transcript:
                self._show_prompt_card("YOU", transcript)

        self._refresh_mode_visuals()
        self._refresh_autopilot_visuals()
        self._refresh_status_visuals()
        self._sync_visibility()

    def handle_bar_visibility(self, event: BarVisibilityEvent) -> None:
        self._desired_visible = event.visible
        self._parked = event.parked
        self._sync_visibility()

    def handle_audio_level(self, event: AudioLevelEvent) -> None:
        level = rms_to_level(event.rms)
        self._orb.set_level(level)
        self._wave.set_level(level, bool(event.speaking))
        self._mic_icon.set_level(level)

    def handle_transcript(self, event: TranscriptEvent) -> None:
        meta = format_duration_ms(event.latency_ms) if event.latency_ms > 0 else ""
        self._show_prompt_card("HEARD", f"“{event.text.strip()}”", meta=meta)

    def handle_turn_finished(self, event: TurnFinishedEvent) -> None:
        total = event.clocks.total_ms
        meta = format_turn_meta(total, event.steps_executed)
        if event.answer and event.answer.strip():
            self._show_result_card("answer", "ANSWER", event.answer.strip(), meta=meta)
        else:
            step_word = "step" if event.steps_executed == 1 else "steps"
            self._show_result_card(
                "answer",
                "DONE",
                f"{event.steps_executed} {step_word} via {event.via}",
                meta=format_duration_ms(total),
            )

    def handle_error(self, event: ErrorEvent) -> None:
        self._state = DaemonState.ERROR
        self._stage_detail = ""
        self._clear_note()
        self._show_result_card("error", "ERROR", event.message)
        self._refresh_status_visuals()

    def handle_confirm_request(self, event: ConfirmRequestEvent) -> None:
        self._confirm.start(event)
        self._state = DaemonState.CONFIRMING
        self._clear_note()

        self._risk_badge.set_text(f"Risk {event.risk_score:.2f}")
        if event.risk_score >= 0.75:
            self._risk_badge.add_css_class("vm-risk-high")
        else:
            self._risk_badge.remove_css_class("vm-risk-high")

        self._confirm_summary.set_text(event.summary)
        self._confirm_reason.set_text(event.reason)
        self._confirm_reason.set_visible(bool(event.reason.strip()))

        if event.steps:
            lines = [
                f"{idx + 1}. {step.short_description()}"
                for idx, step in enumerate(event.steps)
            ]
            self._confirm_steps.set_text("\n".join(lines))
            self._confirm_steps.set_visible(True)
        else:
            self._confirm_steps.set_text("")
            self._confirm_steps.set_visible(False)

        self._set_confirm_hover_visuals(False)
        self._update_confirm_countdown_widgets()

        self._refresh_status_visuals()
        self._confirm_revealer.set_reveal_child(True)
        self._desired_visible = True
        self._sync_visibility()
        self._start_confirm_timer()

    def handle_confirm_resolved(self, event: ConfirmResolvedEvent) -> None:
        if self._confirm.resolve_external(event):
            self._collapse_confirm()
            verdict = "Approved" if event.approved else "Denied"
            detail = f"{verdict}: {event.reason}" if event.reason else verdict
            if event.approved:
                self._show_note(detail)
            else:
                self._show_result_card("error", "DENIED", event.reason or "Action denied.")

    # ------------------------------------------------------------------
    # Confirmation timer & hover-pause logic
    # ------------------------------------------------------------------

    def _start_confirm_timer(self) -> None:
        self._stop_confirm_timer()
        self._confirm_last_tick_mono = time.monotonic()
        self._confirm_timer_id = GLib.timeout_add(CONFIRM_TICK_MS, self._on_confirm_tick)

    def _stop_confirm_timer(self) -> None:
        if self._confirm_timer_id is not None:
            GLib.source_remove(self._confirm_timer_id)
            self._confirm_timer_id = None

    def _on_confirm_tick(self) -> bool:
        if not self._confirm.active:
            self._confirm_timer_id = None
            return False

        now = time.monotonic()
        elapsed_ms = max(0, int((now - self._confirm_last_tick_mono) * 1000.0))
        # Advance by exactly what was charged, so sub-millisecond remainders carry
        # over and frequent ticks can never stretch the fail-closed deadline.
        self._confirm_last_tick_mono += elapsed_ms / 1000.0

        auto_reply = self._confirm.tick(elapsed_ms)
        self._update_confirm_countdown_widgets()

        if auto_reply is not None:
            # Fail-closed auto-deny reached 0.
            self._confirm_timer_id = None
            self._collapse_confirm()
            self._show_result_card(
                "error", "DENIED", "Confirmation timed out — denied (fail-closed)."
            )
            self._emit(auto_reply)
            return False
        return True

    def _on_confirm_hover_enter(
        self,
        _controller: Gtk.EventControllerMotion,
        _x: float,
        _y: float,
    ) -> None:
        if not self._confirm.active:
            return
        self._confirm.set_hovered(True)
        self._set_confirm_hover_visuals(True)
        self._update_confirm_countdown_widgets()

    def _on_confirm_hover_leave(self, _controller: Gtk.EventControllerMotion) -> None:
        if not self._confirm.active:
            return
        self._confirm.set_hovered(False)
        self._confirm_last_tick_mono = time.monotonic()
        self._set_confirm_hover_visuals(False)
        self._update_confirm_countdown_widgets()

    def _on_confirm_approve(self, _button: Optional[Gtk.Button]) -> None:
        reply = self._confirm.approve()
        self._collapse_confirm()
        if reply is not None:
            self._emit(reply)

    def _on_confirm_deny(self, _button: Optional[Gtk.Button]) -> None:
        reply = self._confirm.deny()
        self._collapse_confirm()
        if reply is not None:
            self._emit(reply)

    def _set_confirm_hover_visuals(self, hovered: bool) -> None:
        if hovered:
            self._confirm_card.add_css_class("vm-confirm-hovered")
            self._countdown_label.add_css_class("vm-countdown-paused")
        else:
            self._confirm_card.remove_css_class("vm-confirm-hovered")
            self._countdown_label.remove_css_class("vm-countdown-paused")
        self._countdown_bar.set_paused(hovered)

    def _collapse_confirm(self) -> None:
        self._stop_confirm_timer()
        self._confirm_revealer.set_reveal_child(False)
        self._set_confirm_hover_visuals(False)
        self._sync_drawers()

    def _update_confirm_countdown_widgets(self) -> None:
        self._countdown_bar.set_fraction(self._confirm.fraction())
        secs = self._confirm.remaining_seconds()
        if self._confirm.hovered:
            self._countdown_label.set_text(f"Paused while hovering — {secs:.1f}s")
        else:
            self._countdown_label.set_text(f"Auto-denying in {secs:.1f}s")

    # ------------------------------------------------------------------
    # Response card & stage notes
    # ------------------------------------------------------------------

    def _set_card_kind(self, kind: str) -> None:
        for cls in _CARD_KIND_CLASSES:
            self._response_card.remove_css_class(cls)
        self._response_card.add_css_class(f"vm-card-{kind}")

    def _set_card_meta(self, meta: str) -> None:
        self._card_meta.set_text(meta)
        self._card_meta.set_visible(bool(meta))

    def _show_prompt_card(self, kicker: str, text: str, *, meta: str = "") -> None:
        """Show what the user asked (typed or heard) while the turn runs."""
        cleaned = text.strip()
        if not cleaned:
            return
        self._last_prompt = cleaned
        self._set_card_kind("prompt")
        self._card_kicker.set_text(kicker)
        self._set_card_meta(meta)
        self._card_prompt.set_text(cleaned)
        self._card_prompt.set_visible(True)
        self._card_body.set_text("")
        self._card_body.set_visible(False)
        self._card_visible = True
        self._card_dismissed = False
        self._sync_drawers()

    def _show_result_card(self, kind: str, kicker: str, body: str, *, meta: str = "") -> None:
        """Show an answer / completion / error, keeping the prompt as quiet context."""
        cleaned = body.strip()
        if not cleaned:
            return
        self._set_card_kind(kind)
        self._card_kicker.set_text(kicker)
        self._set_card_meta(meta)
        self._card_prompt.set_text(self._last_prompt)
        self._card_prompt.set_visible(bool(self._last_prompt))
        self._card_body.set_text(cleaned)
        self._card_body.set_visible(True)
        self._card_visible = True
        self._card_dismissed = False
        self._sync_drawers()

    def _show_note(self, text: str) -> None:
        """Briefly surface an idle-time note (e.g. `No speech detected`) in the stage row."""
        cleaned = " ".join(text.split())
        if not cleaned:
            return
        self._cancel_note_timer()
        self._note_text = cleaned
        self._note_timer_id = GLib.timeout_add(NOTE_TIMEOUT_MS, self._on_note_timeout)
        self._sync_drawers()

    def _cancel_note_timer(self) -> None:
        if self._note_timer_id is not None:
            GLib.source_remove(self._note_timer_id)
            self._note_timer_id = None

    def _clear_note(self) -> None:
        self._cancel_note_timer()
        self._note_text = ""

    def _on_note_timeout(self) -> bool:
        self._note_timer_id = None
        self._note_text = ""
        self._sync_drawers()
        return False

    # ------------------------------------------------------------------
    # Turn clock (runs only while a turn is working)
    # ------------------------------------------------------------------

    def _stop_stage_clock(self) -> None:
        if self._stage_clock_id is not None:
            GLib.source_remove(self._stage_clock_id)
            self._stage_clock_id = None

    def _render_stage_clock(self) -> None:
        if self._turn_started_mono is None:
            self._stage_elapsed.set_text("")
            return
        elapsed = max(0.0, time.monotonic() - self._turn_started_mono)
        self._stage_elapsed.set_text(f"{elapsed:.1f}s")

    def _on_stage_clock_tick(self) -> bool:
        if self._turn_started_mono is None or not self._is_working():
            self._stage_clock_id = None
            return False
        self._render_stage_clock()
        return True

    def _sync_turn_clock(self) -> None:
        if self._is_working():
            if self._turn_started_mono is None:
                self._turn_started_mono = time.monotonic()
            self._render_stage_clock()
            if self._stage_clock_id is None:
                self._stage_clock_id = GLib.timeout_add(
                    STAGE_CLOCK_TICK_MS, self._on_stage_clock_tick
                )
            return
        self._stop_stage_clock()
        in_turn = self._connected and self._state in (
            DaemonState.CONFIRMING,
            DaemonState.PAUSED,
        )
        if not in_turn:
            self._turn_started_mono = None
            self._stage_elapsed.set_text("")

    # ------------------------------------------------------------------
    # Visual helpers
    # ------------------------------------------------------------------

    def _is_working(self) -> bool:
        return self._connected and self._state in WORKING_STATES

    def _is_listening(self) -> bool:
        return self._connected and self._state == DaemonState.LISTENING

    def _sync_visibility(self) -> None:
        should_show = self._desired_visible and not self._parked
        if should_show:
            if not self.get_visible():
                self.set_visible(True)
                self.present()
                self._apply_bar_position(self._pos_x, self._pos_y, force=True)
                if not self._confirm.active:
                    self._entry.grab_focus()
        else:
            if self.get_visible():
                self.set_visible(False)

    def _sync_drawers(self) -> None:
        """Open exactly the drawers that have something to say for the current state."""
        listening = self._is_listening()
        working = self._is_working()
        paused = self._connected and self._state == DaemonState.PAUSED
        confirming = self._confirm.active

        self._listen_revealer.set_reveal_child(listening and not confirming)
        self._wave.set_active(listening and not confirming)

        if working or paused:
            stage_text = stage_text_for(self._state, self._stage_detail)
        else:
            stage_text = self._note_text
        stage_visible = bool(stage_text) and not listening and not confirming
        if stage_text:
            # Keep the last text while the drawer slides shut.
            self._stage_label.set_text(stage_text)
            self._stage_label.set_tooltip_text(stage_text if len(stage_text) > 60 else None)
        if working:
            self._stage_box.add_css_class("vm-stage-working")
        else:
            self._stage_box.remove_css_class("vm-stage-working")
        self._stage_revealer.set_reveal_child(stage_visible)
        self._rail.set_active(working and stage_visible)

        self._response_revealer.set_reveal_child(
            self._card_visible and not listening and not confirming
        )
        self._confirm_revealer.set_reveal_child(confirming)

    def _refresh_send_ready(self) -> None:
        if self._entry.get_text().strip():
            self._send_btn.add_css_class("vm-send-ready")
        else:
            self._send_btn.remove_css_class("vm-send-ready")

    def _refresh_placeholder(self) -> None:
        if not self._connected:
            placeholder = "Connecting to voicemagicd…"
        elif self._state == DaemonState.LISTENING:
            placeholder = "Listening…"
        else:
            placeholder = _MODE_PLACEHOLDERS[self._mode]
        self._entry.set_placeholder_text(placeholder)

    def _refresh_status_visuals(self) -> None:
        for cls in _PILL_STATE_CLASSES:
            self._pill.remove_css_class(cls)

        friendly = _STATE_FRIENDLY_LABELS.get(self._state, self._state.display_label().upper())
        if not self._connected:
            self._pill.add_css_class("vm-state-offline")
            self._header_status.set_text("OFFLINE")
            self._chrome.set_tooltip_text(f"Offline — {self._offline_reason}\n{CHROME_TOOLTIP}")
        else:
            if self._state != DaemonState.IDLE:
                self._pill.add_css_class(f"vm-state-{self._state.value}")
            status_hdr = "AUTO · READY" if (self._state == DaemonState.IDLE and self._autopilot) else friendly
            self._header_status.set_text(status_hdr)
            self._chrome.set_tooltip_text(f"{status_hdr}\n{CHROME_TOOLTIP}")

        # Yield Wayland keyboard focus during Acting without hiding/flickering the bar.
        if self._layer_shell_ready:
            want_yield = self._connected and self._state == DaemonState.ACTING
            if want_yield != self._keyboard_yielded:
                self._keyboard_yielded = want_yield
                Gtk4LayerShell.set_keyboard_mode(
                    self,
                    Gtk4LayerShell.KeyboardMode.NONE
                    if want_yield
                    else Gtk4LayerShell.KeyboardMode.ON_DEMAND,
                )

        self._listen_caption.set_text(
            AUTOPILOT_LISTEN_CAPTION if self._autopilot else LISTEN_CAPTION
        )

        self._orb.set_mode(orb_mode_for(self._state.value, self._connected))

        # Sync mic toggle without re-triggering PttStart/PttStop.
        listening = self._is_listening()
        self._syncing_mic = True
        try:
            self._mic_btn.set_active(listening)
        finally:
            self._syncing_mic = False
        if listening:
            self._mic_btn.add_css_class("vm-mic-active")
            self._mic_btn.set_tooltip_text("Send voice (or release Super+Shift+V)")
        else:
            self._mic_btn.remove_css_class("vm-mic-active")
            self._mic_btn.set_tooltip_text(
                "Click to record voice, click again to send (or hold Super+Shift+V)"
            )
            self._mic_icon.set_level(0.0)
        self._mic_icon.set_icon("bars" if listening else "mic", animated=listening)
        self._mic_label.set_visible(listening)
        self._send_btn.set_visible(not listening)

        self._stop_label.set_text(stop_label_for(self._state))
        self._stop_revealer.set_reveal_child(
            self._connected and self._state in STOPPABLE_STATES
        )

        self._refresh_send_ready()
        self._refresh_placeholder()
        self._sync_turn_clock()
        self._sync_drawers()

    def _refresh_mode_visuals(self) -> None:
        for cls in _MODE_CLASSES:
            self._mode_btn.remove_css_class(cls)
        self._mode_btn.add_css_class(f"vm-mode-{self._mode.value}")
        self._mode_icon.set_icon(_MODE_ICONS[self._mode])
        self._mode_label.set_text(_MODE_LABELS[self._mode])
        for mode, btn in self._mode_seg_btns.items():
            if mode == self._mode:
                btn.add_css_class("vm-mode-seg-active")
            else:
                btn.remove_css_class("vm-mode-seg-active")
        self._refresh_placeholder()

    def _refresh_autopilot_visuals(self) -> None:
        if self._autopilot:
            self._autopilot_btn.add_css_class("vm-auto-active")
            self._autopilot_btn.set_tooltip_text(
                "Autopilot ON — speaking automatically triggers actions on pause. Click to disable."
            )
        else:
            self._autopilot_btn.remove_css_class("vm-auto-active")
            self._autopilot_btn.set_tooltip_text(
                "Autopilot OFF — click to enable continuous hands-free voice listening."
            )
