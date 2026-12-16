"""VoiceMagic GTK4 Layer-Shell application wiring, CLI entrypoint, and --self-test."""

from __future__ import annotations

import argparse
import logging
import os
import signal
import subprocess
import sys
from pathlib import Path
from typing import Optional, Sequence

from . import __version__, preload_layer_shell

preload_layer_shell()

import cairo  # noqa: E402
import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("GLib", "2.0")
gi.require_version("Gio", "2.0")
gi.require_version("Gtk4LayerShell", "1.0")

from gi.repository import Gdk, Gio, GLib, Gtk, Gtk4LayerShell  # noqa: E402

from .bar import BAR_NAMESPACE, CommandBarWindow  # noqa: E402
from .confirm import ConfirmController  # noqa: E402
from .geometry import norm_to_px, place_label  # noqa: E402
from .overlay import OVERLAY_NAMESPACE, OverlayWindow  # noqa: E402
from .settings import build_settings_window  # noqa: E402
from .protocol import (  # noqa: E402
    AudioLevelEvent,
    BarVisibilityEvent,
    BoxMark,
    ClickAction,
    ClientMessage,
    ConfirmReply,
    ConfirmRequestEvent,
    ConfirmResolvedEvent,
    DaemonEvent,
    DaemonSocketClient,
    DaemonState,
    ErrorEvent,
    ExecutionMode,
    LabelMark,
    LineMark,
    OverlayClearEvent,
    OverlayMarkEvent,
    ResponseEvent,
    SixClocks,
    StatusEvent,
    SubmitPrompt,
    Subscribe,
    TranscriptEvent,
    TurnFinishedEvent,
    decode_client_message,
    decode_daemon_event,
    encode_client_message,
    encode_daemon_event,
    resolve_socket_path,
)
from .theme import (  # noqa: E402
    ThemePalette,
    ThemeWatcher,
    generate_gtk_css,
    load_omarchy_theme,
)

log = logging.getLogger("voicemagic_ui")

APP_ID = "dev.voicemagic.UI"
THEME_POLL_MS = 1500


def _load_css_into_provider(provider: Gtk.CssProvider, css_text: str) -> list[str]:
    """Load GTK4 CSS into a CssProvider and return any parse errors."""
    errors: list[str] = []

    def _on_error(_prov: Gtk.CssProvider, section: Gtk.CssSection, err: GLib.Error) -> None:
        errors.append(f"{section.to_string()}: {err.message}")

    handler_id = provider.connect("parsing-error", _on_error)
    try:
        if hasattr(provider, "load_from_string"):
            provider.load_from_string(css_text)
        else:
            provider.load_from_data(css_text.encode("utf-8"))
    finally:
        provider.disconnect(handler_id)
    return errors


class VoiceMagicApp:
    """Owns the GTK4 application, Layer-Shell windows, theme watcher, and daemon IPC."""

    def __init__(
        self,
        *,
        socket_path: Optional[Path] = None,
        theme_path: Optional[Path] = None,
        start_hidden: bool = False,
    ) -> None:
        self._socket_path = resolve_socket_path(socket_path)
        self._theme_watcher = ThemeWatcher(explicit_path=theme_path)
        self._start_hidden = start_hidden

        self._gtk_app = Gtk.Application(
            application_id=APP_ID,
            flags=Gio.ApplicationFlags.NON_UNIQUE,
        )
        self._gtk_app.connect("activate", self._on_activate)
        self._gtk_app.connect("shutdown", self._on_shutdown)

        self._css_provider: Optional[Gtk.CssProvider] = None
        self._overlay: Optional[OverlayWindow] = None
        self._bar: Optional[CommandBarWindow] = None
        self._settings_win: Optional[Gtk.Window] = None
        self._ipc: Optional[DaemonSocketClient] = None
        self._theme_timer_id: Optional[int] = None
        self._signal_ids: list[int] = []
        self._held = False

    def run(self) -> int:
        # Pass empty argv so GTK does not choke on VoiceMagic CLI flags.
        return int(self._gtk_app.run([]))

    def _on_activate(self, app: Gtk.Application) -> None:
        if self._bar is not None:
            return

        # Keep the app alive even when both bar and overlay are temporarily hidden/parked.
        app.hold()
        self._held = True

        self._css_provider = Gtk.CssProvider()
        display = Gdk.Display.get_default()
        if display is not None:
            Gtk.StyleContext.add_provider_for_display(
                display,
                self._css_provider,
                Gtk.STYLE_PROVIDER_PRIORITY_USER,
            )
        self._apply_palette(self._theme_watcher.palette)

        self._overlay = OverlayWindow(
            application=app,
            palette=self._theme_watcher.palette,
        )
        self._bar = CommandBarWindow(
            application=app,
            send_message=self._send_to_daemon,
            on_quit=self.quit_voicemagic,
            on_open_settings=self.open_settings,
            start_visible=not self._start_hidden,
            palette=self._theme_watcher.palette,
        )

        if not self._start_hidden:
            self._bar.set_visible(True)
            self._bar.present()

        self._ipc = DaemonSocketClient(
            socket_path=self._socket_path,
            client_name="ui",
            on_event=self._dispatch_event_threadsafe,
            on_connection_change=self._dispatch_connection_threadsafe,
        )
        self._ipc.start()

        self._theme_timer_id = GLib.timeout_add(THEME_POLL_MS, self._on_theme_poll)
        self._install_unix_signals()

    def _install_unix_signals(self) -> None:
        for sig in (signal.SIGINT, signal.SIGTERM):
            try:
                sid = GLib.unix_signal_add(
                    GLib.PRIORITY_HIGH,
                    sig,
                    self._on_unix_signal,
                    sig,
                )
                self._signal_ids.append(sid)
            except Exception as exc:
                log.debug("Could not install GLib handler for signal %s: %s", sig, exc)

    def _on_unix_signal(self, sig: int) -> bool:
        log.info("Received signal %d; shutting down VoiceMagic UI", sig)
        self.request_quit()
        return False

    def open_settings(self) -> None:
        """Open or focus the native Omarchy Settings window."""
        if self._settings_win is not None:
            self._settings_win.present()
            return

        def on_closed() -> None:
            self._settings_win = None

        self._settings_win = build_settings_window(
            application=self._gtk_app,
            palette=self._theme_watcher.palette,
            on_closed=on_closed,
        )
        self._settings_win.present()

    def quit_voicemagic(self) -> None:
        """Explicit user Quit (e.g. right-click -> Quit): stop systemd units if managed, else quit app."""
        if os.environ.get("INVOCATION_ID"):
            try:
                subprocess.run(
                    [
                        "systemctl",
                        "--user",
                        "stop",
                        "--no-block",
                        "voicemagicd.service",
                        "voicemagic-ui.service",
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=2.0,
                    check=False,
                )
            except (OSError, subprocess.SubprocessError) as exc:
                log.warning("Could not stop systemd units cleanly: %s", exc)
        self.request_quit()

    def request_quit(self) -> None:
        if self._held:
            self._held = False
            self._gtk_app.release()
        self._gtk_app.quit()

    def _on_shutdown(self, _app: Gtk.Application) -> None:
        if self._theme_timer_id is not None:
            GLib.source_remove(self._theme_timer_id)
            self._theme_timer_id = None
        for sid in self._signal_ids:
            try:
                GLib.source_remove(sid)
            except Exception:
                pass
        self._signal_ids.clear()

        if self._ipc is not None:
            self._ipc.stop()
            self._ipc = None
        if self._overlay is not None:
            self._overlay.clear_marks()
            self._overlay.destroy()
            self._overlay = None
        if self._settings_win is not None:
            self._settings_win.destroy()
            self._settings_win = None
        if self._bar is not None:
            self._bar.destroy()
            self._bar = None

    def _apply_palette(self, palette: ThemePalette) -> None:
        if self._css_provider is not None:
            css = generate_gtk_css(palette)
            errors = _load_css_into_provider(self._css_provider, css)
            for err in errors:
                log.warning("GTK4 CSS parse warning: %s", err)
        if self._overlay is not None:
            self._overlay.apply_theme(palette)
        if self._bar is not None:
            self._bar.apply_theme(palette)

    def _on_theme_poll(self) -> bool:
        updated = self._theme_watcher.check_changed()
        if updated is not None:
            log.info("Reloaded Omarchy theme from %s", updated.source_path or "fallback")
            self._apply_palette(updated)
        return True

    # ------------------------------------------------------------------
    # Thread-safe IPC bridge -> GTK main loop
    # ------------------------------------------------------------------

    def _send_to_daemon(self, msg: ClientMessage) -> bool:
        if self._ipc is None:
            return False
        return self._ipc.send(msg)

    def _dispatch_connection_threadsafe(self, connected: bool, reason: str) -> None:
        GLib.idle_add(self._handle_connection_on_main, connected, reason)

    def _handle_connection_on_main(self, connected: bool, reason: str) -> bool:
        if self._bar is not None:
            self._bar.set_connected(connected, reason)
        if not connected and self._overlay is not None:
            self._overlay.clear_marks()
        return False

    def _dispatch_event_threadsafe(self, event: DaemonEvent) -> None:
        GLib.idle_add(self._handle_event_on_main, event)

    def _handle_event_on_main(self, event: DaemonEvent) -> bool:
        bar = self._bar
        overlay = self._overlay
        if bar is None or overlay is None:
            return False

        if isinstance(event, StatusEvent):
            bar.handle_status(event)
        elif isinstance(event, BarVisibilityEvent):
            bar.handle_bar_visibility(event)
        elif isinstance(event, AudioLevelEvent):
            bar.handle_audio_level(event)
        elif isinstance(event, TranscriptEvent):
            bar.handle_transcript(event)
        elif isinstance(event, OverlayMarkEvent):
            overlay.add_mark(event.mark, event.ttl_ms)
        elif isinstance(event, OverlayClearEvent):
            overlay.clear_marks()
        elif isinstance(event, ConfirmRequestEvent):
            bar.handle_confirm_request(event)
        elif isinstance(event, ConfirmResolvedEvent):
            bar.handle_confirm_resolved(event)
        elif isinstance(event, TurnFinishedEvent):
            bar.handle_turn_finished(event)
        elif isinstance(event, ErrorEvent):
            bar.handle_error(event)
        elif isinstance(event, ResponseEvent):
            if not event.ok and event.error:
                bar.handle_error(ErrorEvent(message=event.error))
        return False


# ---------------------------------------------------------------------------
# Headless / offscreen self-test
# ---------------------------------------------------------------------------


def run_self_test(theme_path: Optional[Path] = None) -> int:
    """Verify protocol codec, geometry math, Omarchy CSS, fail-closed confirm, and GTK4 bindings."""
    checks: list[str] = []

    # 1. Wire protocol round-trip check
    sample_client = [
        Subscribe(client="ui"),
        SubmitPrompt(text="point to save", pointing_only=True),
        ConfirmReply(id="req-1", approved=False),
    ]
    for msg in sample_client:
        encoded = encode_client_message(msg)
        decoded = decode_client_message(encoded)
        if decoded != msg:
            raise AssertionError(f"ClientMessage round-trip mismatch: {msg!r} != {decoded!r}")

    sample_events: list[DaemonEvent] = [
        StatusEvent(
            state=DaemonState.LISTENING,
            mode=ExecutionMode.DRIVE,
            epoch=3,
            bar_visible=True,
            detail="ready",
            last_transcript="hello",
            last_answer=None,
        ),
        BarVisibilityEvent(visible=True, parked=False),
        AudioLevelEvent(rms=0.12, speaking=True),
        OverlayMarkEvent(mark=LabelMark(text="Save", x=500.0, y=10.0), ttl_ms=7000),
        OverlayMarkEvent(mark=BoxMark(x=10.0, y=20.0, w=100.0, h=80.0, label="Target"), ttl_ms=7000),
        OverlayMarkEvent(mark=LineMark(x1=10.0, y1=20.0, x2=200.0, y2=300.0), ttl_ms=7000),
        OverlayClearEvent(),
        ConfirmRequestEvent(
            id="c-1",
            summary="Delete file",
            reason="Destructive chord",
            risk_score=0.9,
            countdown_s=10,
            steps=(ClickAction(x=100.0, y=200.0),),
        ),
        TurnFinishedEvent(
            epoch=3,
            answer="Done",
            steps_executed=1,
            via="vision",
            clocks=SixClocks(obs_ms=10, net_ms=20, inf_ms=30, disp_ms=5, app_ms=5, fb_ms=2),
        ),
    ]
    for ev in sample_events:
        encoded = encode_daemon_event(ev)
        decoded = decode_daemon_event(encoded)
        if decoded != ev:
            raise AssertionError(f"DaemonEvent round-trip mismatch: {ev!r} != {decoded!r}")
    checks.append("protocol: ok")

    # 2. Geometry checks (standard + ultrawide corner + top-edge flip)
    px, py = norm_to_px(500.0, 250.0, 3440.0, 1440.0)
    assert abs(px - 1720.0) < 1e-6 and abs(py - 360.0) < 1e-6
    top_p = place_label(20.0, 12.0, 180.0, 36.0, 3440.0, 1440.0, margin=8.0)
    assert top_p.placed_below is True
    assert top_p.box_x >= 8.0 and top_p.box_y >= 8.0
    assert top_p.tip_x == 20.0 and top_p.tip_y == 12.0
    checks.append("geometry: ok")

    # 3. Omarchy theme + GTK4 CSS parse verification
    palette = load_omarchy_theme(theme_path)
    css = generate_gtk_css(palette)
    assert palette.background.startswith("#") and palette.accent.startswith("#")
    provider = Gtk.CssProvider()
    css_errors = _load_css_into_provider(provider, css)
    if css_errors:
        raise AssertionError(f"GTK4 CSS parse errors: {css_errors}")
    checks.append(
        f"theme+css: ok (mode={palette.mode}, source={palette.source_path or 'fallback'})"
    )

    # 4. Fail-closed ConfirmController check
    ctrl = ConfirmController()
    req = ConfirmRequestEvent(
        id="selftest-confirm",
        summary="Run delete",
        reason="High risk",
        risk_score=0.92,
        countdown_s=2,
        steps=(ClickAction(x=10.0, y=10.0),),
    )
    ctrl.start(req)
    ctrl.set_hovered(True)
    assert ctrl.tick(5000) is None, "hover must pause countdown"
    assert ctrl.remaining_ms == 2000
    ctrl.set_hovered(False)
    assert ctrl.tick(1000) is None
    auto_reply = ctrl.tick(1000)
    assert auto_reply == ConfirmReply(id="selftest-confirm", approved=False)
    checks.append("confirm-fail-closed: ok")

    # 5. Cairo empty input region + GTK4 Layer-Shell runtime check
    empty_region = cairo.Region()
    assert empty_region.is_empty()

    display_ready = bool(Gtk.init_check()) and (Gdk.Display.get_default() is not None)
    layer_supported = bool(Gtk4LayerShell.is_supported()) if display_ready else False
    if display_ready:
        overlay = OverlayWindow(palette=palette)
        bar = CommandBarWindow(start_visible=False, palette=palette)
        try:
            if layer_supported:
                assert Gtk4LayerShell.is_layer_window(overlay)
                assert Gtk4LayerShell.get_namespace(overlay) == OVERLAY_NAMESPACE
                assert Gtk4LayerShell.is_layer_window(bar)
                assert Gtk4LayerShell.get_namespace(bar) == BAR_NAMESPACE
        finally:
            overlay.destroy()
            bar.destroy()

    gtk_ver = f"{Gtk.get_major_version()}.{Gtk.get_minor_version()}.{Gtk.get_micro_version()}"
    ls_ver = (
        f"{Gtk4LayerShell.get_major_version()}."
        f"{Gtk4LayerShell.get_minor_version()}."
        f"{Gtk4LayerShell.get_micro_version()}"
    )
    checks.append(
        f"gtk4={gtk_ver} layer-shell={ls_ver} display={display_ready} layer_supported={layer_supported}"
    )

    print(f"voicemagic-ui {__version__} self-test PASSED: " + " | ".join(checks))
    return 0


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="voicemagic-ui",
        description="VoiceMagic native Wayland GTK4 Layer-Shell bar & annotation overlay.",
    )
    parser.add_argument(
        "--socket",
        type=Path,
        default=None,
        help="Path to voicemagicd UNIX control socket (overrides $VOICEMAGIC_SOCKET).",
    )
    parser.add_argument(
        "--theme",
        type=Path,
        default=None,
        help="Explicit Omarchy colors.toml path (overrides automatic theme discovery).",
    )
    parser.add_argument(
        "--start-hidden",
        action="store_true",
        help="Start with the floating bar hidden until toggled by voicemagicd.",
    )
    parser.add_argument(
        "--settings",
        action="store_true",
        help="Open the native Omarchy VoiceMagic Settings window standalone.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run headless verification checks and exit 0 on success.",
    )
    parser.add_argument(
        "--log-level",
        default="INFO",
        choices=("DEBUG", "INFO", "WARNING", "ERROR"),
        help="Logging verbosity (default: INFO).",
    )
    return parser


def run_standalone_settings(*, theme_path: Optional[Path] = None) -> int:
    """Launch only the Omarchy Settings window (usable even while voicemagicd is stopped)."""
    palette = load_omarchy_theme(theme_path)
    gtk_app = Gtk.Application(
        application_id=f"{APP_ID}.settings",
        flags=Gio.ApplicationFlags.NON_UNIQUE,
    )

    def on_activate(app: Gtk.Application) -> None:
        css_provider = Gtk.CssProvider()
        display = Gdk.Display.get_default()
        if display is not None:
            Gtk.StyleContext.add_provider_for_display(
                display,
                css_provider,
                Gtk.STYLE_PROVIDER_PRIORITY_USER,
            )
        _load_css_into_provider(css_provider, generate_gtk_css(palette))
        win = build_settings_window(
            application=app,
            palette=palette,
            on_closed=app.quit,
        )
        win.present()

    gtk_app.connect("activate", on_activate)
    return int(gtk_app.run([]))


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    logging.basicConfig(
        level=getattr(logging, args.log_level),
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )

    if args.self_test:
        try:
            return run_self_test(theme_path=args.theme)
        except Exception as exc:
            print(f"voicemagic-ui self-test FAILED: {exc}", file=sys.stderr)
            return 1

    if args.settings:
        return run_standalone_settings(theme_path=args.theme)

    app = VoiceMagicApp(
        socket_path=args.socket,
        theme_path=args.theme,
        start_hidden=args.start_hidden,
    )
    return app.run()
