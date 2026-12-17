"""Native Omarchy-styled Settings dialog & pure stdlib TOML config codec for VoiceMagic."""

from __future__ import annotations

import copy
import logging
import os
import subprocess
import tempfile
import tomllib
from pathlib import Path
from typing import Any, Callable, Optional

from .theme import ThemePalette, default_palette

log = logging.getLogger(__name__)

SETTINGS_NAMESPACE = "voicemagic-settings"
SETTINGS_WIDTH_PX = 620
SETTINGS_HEIGHT_PX = 500

MODES = ("drive", "guide", "dry-run")
POINTER_MODES = ("sensitive", "standard", "controller")
STT_KINDS = ("openai-compat", "none")
VISION_KINDS = ("openai-compat", "swooplet")
DECIDER_KINDS = ("local", "systemone", "openai-decisions", "chat-completions")
REASONING_EFFORTS = ("", "none", "low", "medium", "high")


def resolve_config_path(explicit: Optional[Path] = None) -> Path:
    if explicit is not None:
        return explicit
    env_cfg = os.environ.get("VOICEMAGIC_CONFIG", "").strip()
    if env_cfg:
        return Path(env_cfg).expanduser()
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    if xdg:
        return Path(xdg) / "voicemagic" / "config.toml"
    return Path.home() / ".config" / "voicemagic" / "config.toml"


def default_config_dict() -> dict[str, Any]:
    return {
        "mode": "drive",
        "pointer_mode": "sensitive",
        "park_bar_during_capture": False,
        "voice": {
            "auto_send_on_silence": True,
            "autopilot": False,
            "silence_ms": 900,
            "onset_ms": 80,
            "min_speech_ms": 260,
            "no_speech_timeout_ms": 7000,
            "vad_threshold": 380.0,
        },
        "stt": {
            "kind": "openai-compat",
            "base_url": "http://127.0.0.1:8178",
            "endpoint_path": "/v1/audio/transcriptions",
            "model": "whisper-1",
            "api_key_env": "",
            "language": "",
            "timeout_ms": 30000,
        },
        "vision": {
            "kind": "openai-compat",
            "base_url": "http://127.0.0.1:8080",
            "endpoint_path": "/v1/chat/completions",
            "model": "default",
            "api_key_env": "",
            "temperature": 0.0,
            "max_tokens": 1024,
            "timeout_ms": 60000,
            "max_rounds": 12,
            "max_image_edge": 2560,
            "jpeg_quality": 88,
            "reasoning_effort": "",
            "swooplet_close_up": True,
        },
        "decider": {
            "kind": "local",
            "base_url": "",
            "endpoint_path": "",
            "model": "",
            "escalation_model": "",
            "api_key_env": "",
            "risk_threshold": 0.6,
            "timeout_ms": 2500,
        },
        "safety": {
            "confirmations": True,
            "confirm_countdown_s": 10,
            "fail_closed_on_risk_error": True,
        },
    }


def load_config_dict(path: Optional[Path] = None) -> dict[str, Any]:
    """Load config.toml merged over defaults, preserving custom tables (`apps`, `shortcuts`, etc.)."""
    cfg_path = resolve_config_path(path)
    merged = default_config_dict()
    if not cfg_path.exists():
        return merged
    raw_bytes = cfg_path.read_bytes()
    parsed = tomllib.loads(raw_bytes.decode("utf-8"))
    for key, val in parsed.items():
        if key in ("voice", "stt", "vision", "decider", "safety") and isinstance(val, dict):
            section = merged[key]
            for sk, sv in val.items():
                section[sk] = sv
        else:
            merged[key] = copy.deepcopy(val)
    return merged


def validate_base_url(url: str) -> Optional[str]:
    trimmed = url.strip()
    if not trimmed:
        return "URL cannot be empty"
    if not (trimmed.startswith("http://") or trimmed.startswith("https://")):
        return f"URL '{trimmed}' must start with http:// or https://"
    rest = trimmed.split("://", 1)[1]
    authority = rest.split("/", 1)[0]
    if not authority or "@" in authority:
        return f"URL '{trimmed}' must have a valid host without embedded credentials"
    return None


def validate_config_dict(cfg: dict[str, Any]) -> list[str]:
    """Validate user-edited settings before serializing to config.toml."""
    errors: list[str] = []
    if cfg.get("mode") not in MODES:
        errors.append(f"Invalid mode: {cfg.get('mode')!r}")
    if cfg.get("pointer_mode") not in POINTER_MODES:
        errors.append(f"Invalid pointer_mode: {cfg.get('pointer_mode')!r}")

    stt = cfg.get("stt", {})
    if stt.get("kind") not in STT_KINDS:
        errors.append(f"Invalid [stt].kind: {stt.get('kind')!r}")
    elif stt.get("kind") != "none":
        err = validate_base_url(str(stt.get("base_url", "")))
        if err:
            errors.append(f"[stt].base_url: {err}")

    vision = cfg.get("vision", {})
    vkind = vision.get("kind", "openai-compat")
    if vkind not in VISION_KINDS:
        errors.append(f"Invalid [vision].kind: {vkind!r}")
    err = validate_base_url(str(vision.get("base_url", "")))
    if err:
        errors.append(f"[vision].base_url: {err}")

    decider = cfg.get("decider", {})
    dkind = decider.get("kind", "local")
    if dkind not in DECIDER_KINDS:
        errors.append(f"Invalid [decider].kind: {dkind!r}")
    dec_url = str(decider.get("base_url", "") or "").strip()
    if dec_url:
        err = validate_base_url(dec_url)
        if err:
            errors.append(f"[decider].base_url: {err}")
    elif dkind != "local":
        errors.append(f"[decider].base_url is required when kind = '{dkind}'")

    try:
        q = int(vision.get("jpeg_quality", 88))
        if not (10 <= q <= 100):
            errors.append("[vision].jpeg_quality must be between 10 and 100")
    except (TypeError, ValueError):
        errors.append("[vision].jpeg_quality must be an integer")

    try:
        rt = float(decider.get("risk_threshold", 0.6))
        if not (0.0 <= rt <= 1.0):
            errors.append("[decider].risk_threshold must be between 0.0 and 1.0")
    except (TypeError, ValueError):
        errors.append("[decider].risk_threshold must be a number")

    return errors


def _toml_key(key: str) -> str:
    if key and all(c.isalnum() or c in ("_", "-") for c in key):
        return key
    return _toml_str(key)


def _toml_str(val: str) -> str:
    escaped = (
        val.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def _toml_value(val: Any) -> str:
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, int):
        return str(val)
    if isinstance(val, float):
        text = repr(round(val, 6))
        if "." not in text and "e" not in text and "E" not in text:
            text += ".0"
        return text
    if isinstance(val, str):
        return _toml_str(val)
    if isinstance(val, (list, tuple)):
        return "[" + ", ".join(_toml_value(item) for item in val) + "]"
    if isinstance(val, dict):
        pairs = [f"{_toml_key(str(k))} = {_toml_value(v)}" for k, v in val.items() if v is not None]
        return "{ " + ", ".join(pairs) + " }"
    raise TypeError(f"Unsupported TOML value: {val!r}")


def _emit_table(lines: list[str], name: str, table: dict[str, Any], *, omit_empty: set[str] = frozenset()) -> None:
    lines.append(f"[{name}]")
    for k, v in table.items():
        if v is None:
            continue
        if k in omit_empty and isinstance(v, str) and not v.strip():
            continue
        if isinstance(v, dict) and not v:
            continue
        lines.append(f"{_toml_key(str(k))} = {_toml_value(v)}")
    lines.append("")


def serialize_config_toml(cfg: dict[str, Any]) -> str:
    """Serialize a VoiceMagic config dictionary into clean, validated TOML."""
    lines: list[str] = [
        "# VoiceMagic configuration (managed via Settings or direct edit)",
        f"mode = {_toml_value(str(cfg.get('mode', 'drive')))}",
        f"pointer_mode = {_toml_value(str(cfg.get('pointer_mode', 'sensitive')))}",
        f"park_bar_during_capture = {_toml_value(bool(cfg.get('park_bar_during_capture', False)))}",
    ]
    for top_opt in ("socket_path", "runs_dir"):
        val = cfg.get(top_opt)
        if isinstance(val, str) and val.strip():
            lines.append(f"{top_opt} = {_toml_value(val.strip())}")
    lines.append("")

    _emit_table(lines, "voice", cfg.get("voice", {}))
    _emit_table(
        lines,
        "stt",
        cfg.get("stt", {}),
        omit_empty={"api_key_env", "language"},
    )
    _emit_table(
        lines,
        "vision",
        cfg.get("vision", {}),
        omit_empty={"api_key_env", "reasoning_effort"},
    )
    _emit_table(
        lines,
        "decider",
        cfg.get("decider", {}),
        omit_empty={"base_url", "endpoint_path", "model", "escalation_model", "api_key_env"},
    )
    _emit_table(lines, "safety", cfg.get("safety", {}))

    for extra_table in ("apps", "shortcuts"):
        table = cfg.get(extra_table)
        if isinstance(table, dict) and table:
            _emit_table(lines, extra_table, table)

    # Preserve any additional top-level tables a user manually added.
    known = {
        "mode",
        "pointer_mode",
        "park_bar_during_capture",
        "socket_path",
        "runs_dir",
        "voice",
        "stt",
        "vision",
        "decider",
        "safety",
        "apps",
        "shortcuts",
    }
    for k, v in cfg.items():
        if k in known or v is None:
            continue
        if isinstance(v, dict):
            _emit_table(lines, str(k), v)

    text = "\n".join(lines).rstrip() + "\n"
    # Guarantee serialized output parses cleanly before ever touching disk.
    tomllib.loads(text)
    return text


def save_config_atomic(cfg: dict[str, Any], path: Optional[Path] = None) -> Path:
    """Validate, serialize, and atomically write config.toml with owner-only 0600 permissions."""
    errors = validate_config_dict(cfg)
    if errors:
        raise ValueError("; ".join(errors))
    text = serialize_config_toml(cfg)
    target = resolve_config_path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        prefix=".config.toml.",
        suffix=".tmp",
        dir=str(target.parent),
    )
    tmp_path = Path(tmp_name)
    try:
        os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, target)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    return target


def reload_daemon_service() -> bool:
    """Restart voicemagicd.service cleanly if systemd user manager has it active."""
    try:
        res = subprocess.run(
            ["systemctl", "--user", "restart", "voicemagicd.service"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=4.0,
            check=False,
        )
        return res.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


# ---------------------------------------------------------------------------
# GTK4 Layer-Shell Settings Window (lazy GI imports so codec tests run headless)
# ---------------------------------------------------------------------------


def build_settings_window(
    *,
    application: Optional[Any] = None,
    config_path: Optional[Path] = None,
    palette: Optional[ThemePalette] = None,
    on_saved: Optional[Callable[[Path], None]] = None,
    on_closed: Optional[Callable[[], None]] = None,
) -> Any:
    """Construct the sharp 0px Omarchy Settings window."""
    import gi

    gi.require_version("Gdk", "4.0")
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gdk, Gtk

    try:
        gi.require_version("Gtk4LayerShell", "1.0")
        from gi.repository import Gtk4LayerShell
    except (ImportError, ValueError):
        Gtk4LayerShell = None  # type: ignore[assignment]

    cfg_path = resolve_config_path(config_path)
    state_cfg = load_config_dict(cfg_path)
    _ = palette or default_palette()

    win = Gtk.Window(application=application, title="VoiceMagic Settings")
    win.add_css_class("vm-settings-window")
    win.set_decorated(False)
    win.set_resizable(False)
    win.set_default_size(SETTINGS_WIDTH_PX, SETTINGS_HEIGHT_PX)

    if Gtk4LayerShell is not None and Gtk4LayerShell.is_supported():
        Gtk4LayerShell.init_for_window(win)
        Gtk4LayerShell.set_layer(win, Gtk4LayerShell.Layer.OVERLAY)
        Gtk4LayerShell.set_namespace(win, SETTINGS_NAMESPACE)
        Gtk4LayerShell.set_keyboard_mode(win, Gtk4LayerShell.KeyboardMode.ON_DEMAND)
        Gtk4LayerShell.set_exclusive_zone(win, -1)

    shell = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
    shell.add_css_class("vm-settings-shell")
    shell.set_size_request(SETTINGS_WIDTH_PX, SETTINGS_HEIGHT_PX)
    win.set_child(shell)

    # Header: title + tab strip + close button
    header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    header.add_css_class("vm-settings-header")
    shell.append(header)

    title_lbl = Gtk.Label(label="SETTINGS")
    title_lbl.set_xalign(0.0)
    title_lbl.set_hexpand(True)
    title_lbl.add_css_class("vm-header-title")
    header.append(title_lbl)

    tabs_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
    tabs_box.add_css_class("vm-settings-tabs")
    header.append(tabs_box)

    close_top = Gtk.Button(label="×")
    close_top.add_css_class("vm-settings-btn")
    close_top.set_tooltip_text("Close settings (Esc)")
    header.append(close_top)

    stack = Gtk.Stack()
    stack.set_vexpand(True)
    stack.set_transition_type(Gtk.StackTransitionType.NONE)

    scroll = Gtk.ScrolledWindow()
    scroll.set_vexpand(True)
    scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
    scroll.set_child(stack)
    shell.append(scroll)

    tab_buttons: dict[str, Gtk.Button] = {}
    widgets: dict[str, Any] = {}

    def select_tab(name: str) -> None:
        stack.set_visible_child_name(name)
        for tname, tbtn in tab_buttons.items():
            if tname == name:
                tbtn.add_css_class("vm-settings-tab-active")
            else:
                tbtn.remove_css_class("vm-settings-tab-active")

    def make_page(tab_id: str, tab_label: str) -> Gtk.Box:
        tbtn = Gtk.Button(label=tab_label)
        tbtn.add_css_class("vm-settings-tab")
        tbtn.connect("clicked", lambda _b, tid=tab_id: select_tab(tid))
        tabs_box.append(tbtn)
        tab_buttons[tab_id] = tbtn

        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        page.add_css_class("vm-settings-body")
        stack.add_named(page, tab_id)
        return page

    def add_section(page: Gtk.Box, text: str) -> None:
        lbl = Gtk.Label(label=text)
        lbl.set_xalign(0.0)
        lbl.add_css_class("vm-settings-section")
        page.append(lbl)

    def add_row(page: Gtk.Box, label: str, control: Gtk.Widget, hint: str = "") -> None:
        row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12)
        left = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=1)
        left.set_hexpand(True)
        left.set_valign(Gtk.Align.CENTER)
        lbl = Gtk.Label(label=label)
        lbl.set_xalign(0.0)
        lbl.add_css_class("vm-settings-label")
        left.append(lbl)
        if hint:
            hlbl = Gtk.Label(label=hint)
            hlbl.set_xalign(0.0)
            hlbl.add_css_class("vm-settings-hint")
            left.append(hlbl)
        row.append(left)
        control.set_valign(Gtk.Align.CENTER)
        row.append(control)
        page.append(row)

    def add_entry(page: Gtk.Box, key: str, label: str, value: Any, hint: str = "", width_px: int = 270) -> Gtk.Entry:
        entry = Gtk.Entry()
        entry.set_text("" if value is None else str(value))
        entry.set_size_request(width_px, -1)
        entry.add_css_class("vm-settings-input")
        widgets[key] = entry
        add_row(page, label, entry, hint)
        return entry

    def add_dropdown(page: Gtk.Box, key: str, label: str, options: tuple[str, ...], current: str, hint: str = "") -> Gtk.DropDown:
        model = Gtk.StringList.new([opt if opt else "(default)" for opt in options])
        dd = Gtk.DropDown(model=model)
        dd.set_size_request(190, -1)
        dd.add_css_class("vm-settings-dropdown")
        try:
            idx = options.index(current)
        except ValueError:
            idx = 0
        dd.set_selected(idx)
        widgets[key] = (dd, options)
        add_row(page, label, dd, hint)
        return dd

    def add_switch(page: Gtk.Box, key: str, label: str, current: bool, hint: str = "") -> Gtk.Switch:
        sw = Gtk.Switch()
        sw.set_active(bool(current))
        sw.add_css_class("vm-settings-switch")
        widgets[key] = sw
        add_row(page, label, sw, hint)
        return sw

    # --- GENERAL ---
    p_gen = make_page("general", "GENERAL")
    add_section(p_gen, "RUNTIME BEHAVIOR")
    add_dropdown(p_gen, "mode", "Default mode", MODES, str(state_cfg.get("mode", "drive")), "drive = Act · guide = Point · dry-run = Preview")
    add_dropdown(p_gen, "pointer_mode", "Pointer takeover guard", POINTER_MODES, str(state_cfg.get("pointer_mode", "sensitive")), "How fast manual mouse movement pauses VoiceMagic")
    add_switch(p_gen, "park_bar_during_capture", "Hide bar during capture", bool(state_cfg.get("park_bar_during_capture", False)), "Off keeps the bar steady without flashing")
    add_section(p_gen, "CONFIGURATION FILE")
    path_lbl = Gtk.Label(label=str(cfg_path))
    path_lbl.set_xalign(0.0)
    path_lbl.set_selectable(True)
    path_lbl.add_css_class("vm-settings-hint")
    p_gen.append(path_lbl)

    # --- VOICE ---
    voice = state_cfg.get("voice", {})
    p_voice = make_page("voice", "VOICE")
    add_section(p_voice, "AUTOPILOT & SILENCE AUTO-SEND")
    add_switch(p_voice, "voice.auto_send_on_silence", "Auto-send on silence", bool(voice.get("auto_send_on_silence", True)), "Automatically act when you stop talking (no Send click)")
    add_switch(p_voice, "voice.autopilot", "Start in Autopilot on boot", bool(voice.get("autopilot", False)), "Continuous hands-free listening when daemon starts")
    add_entry(p_voice, "voice.silence_ms", "Silence pause (ms)", voice.get("silence_ms", 900), "Quiet duration after speech before acting (default 900)", 130)
    add_entry(p_voice, "voice.onset_ms", "Speech onset (ms)", voice.get("onset_ms", 80), "Sustained speech required to trigger listening", 130)
    add_entry(p_voice, "voice.min_speech_ms", "Min spoken length (ms)", voice.get("min_speech_ms", 260), "Ignores short clicks or coughs below this length", 130)
    add_entry(p_voice, "voice.no_speech_timeout_ms", "Idle listen timeout (ms)", voice.get("no_speech_timeout_ms", 7000), "Cancels single-shot mic if silent (0 = unlimited)", 130)
    add_entry(p_voice, "voice.vad_threshold", "Base VAD threshold (RMS)", voice.get("vad_threshold", 380.0), "Combined with automatic room noise-floor calibration", 130)

    # --- VISION ---
    vision = state_cfg.get("vision", {})
    p_vis = make_page("vision", "VISION")
    add_section(p_vis, "MULTIMODAL VISION PLANNER")
    add_dropdown(p_vis, "vision.kind", "Provider kind", VISION_KINDS, str(vision.get("kind", "openai-compat")), "openai-compat (VLM JSON) · swooplet (Swooplet-Omni-2B llama-server)")
    add_entry(p_vis, "vision.base_url", "Base URL", vision.get("base_url", ""), "OpenAI-compatible or Swooplet llama-server URL (http/https)")
    add_entry(p_vis, "vision.endpoint_path", "Endpoint path", vision.get("endpoint_path", "/v1/chat/completions"), "/v1/chat/completions (openai-compat) or /completion (swooplet)")
    add_entry(p_vis, "vision.model", "Model ID", vision.get("model", ""))
    add_entry(p_vis, "vision.api_key_env", "API key env var", vision.get("api_key_env", ""), "Env var name (never paste raw secrets here)")
    add_dropdown(p_vis, "vision.reasoning_effort", "Reasoning effort", REASONING_EFFORTS, str(vision.get("reasoning_effort", "") or ""), "Set 'none' for fastest vision responses")
    add_switch(p_vis, "vision.swooplet_close_up", "Swooplet 2-pass close-up crop", bool(vision.get("swooplet_close_up", True)), "Refines click/point targets with a 30%×30% crop when kind = swooplet")
    add_entry(p_vis, "vision.max_image_edge", "Max image edge (px)", vision.get("max_image_edge", 2560), "0 = native full monitor resolution", 130)
    add_entry(p_vis, "vision.jpeg_quality", "JPEG quality (10-100)", vision.get("jpeg_quality", 88), "", 130)
    add_entry(p_vis, "vision.max_tokens", "Max tokens", vision.get("max_tokens", 1024), "", 130)
    add_entry(p_vis, "vision.max_rounds", "Max action rounds", vision.get("max_rounds", 12), "", 130)

    # --- STT ---
    stt = state_cfg.get("stt", {})
    p_stt = make_page("stt", "STT")
    add_section(p_stt, "SPEECH-TO-TEXT PROVIDER")
    add_dropdown(p_stt, "stt.kind", "Provider kind", STT_KINDS, str(stt.get("kind", "openai-compat")))
    add_entry(p_stt, "stt.base_url", "Base URL", stt.get("base_url", ""))
    add_entry(p_stt, "stt.endpoint_path", "Endpoint path", stt.get("endpoint_path", "/v1/audio/transcriptions"))
    add_entry(p_stt, "stt.model", "Model ID", stt.get("model", ""))
    add_entry(p_stt, "stt.language", "Language (optional)", stt.get("language", ""), "ISO code e.g. en (blank = auto-detect)", 130)
    add_entry(p_stt, "stt.api_key_env", "API key env var", stt.get("api_key_env", ""))

    # --- SAFETY ---
    safety = state_cfg.get("safety", {})
    decider = state_cfg.get("decider", {})
    p_safe = make_page("safety", "SAFETY")
    add_section(p_safe, "CONFIRMATION GATE")
    add_switch(p_safe, "safety.confirmations", "Require confirmations", bool(safety.get("confirmations", True)), "Prompt before risky or destructive actions")
    add_entry(p_safe, "safety.confirm_countdown_s", "Countdown (seconds)", safety.get("confirm_countdown_s", 10), "Auto-denies fail-closed at zero", 130)
    add_switch(p_safe, "safety.fail_closed_on_risk_error", "Fail closed on risk error", bool(safety.get("fail_closed_on_risk_error", True)), "Require confirmation if risk decider is unreachable")
    add_section(p_safe, "RISK DECIDER")
    add_dropdown(p_safe, "decider.kind", "Decider kind", DECIDER_KINDS, str(decider.get("kind", "local")))
    add_entry(p_safe, "decider.base_url", "Decider Base URL", decider.get("base_url", ""))
    add_entry(p_safe, "decider.model", "Decider Model", decider.get("model", ""))
    add_entry(p_safe, "decider.escalation_model", "Escalation Model", decider.get("escalation_model", ""))
    add_entry(p_safe, "decider.risk_threshold", "Risk threshold (0.0-1.0)", decider.get("risk_threshold", 0.6), "", 130)

    select_tab("general")

    # Footer: status line + Close + Save & Apply
    footer = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    footer.add_css_class("vm-settings-footer")
    shell.append(footer)

    status_lbl = Gtk.Label(label="")
    status_lbl.set_xalign(0.0)
    status_lbl.set_hexpand(True)
    status_lbl.set_wrap(True)
    footer.append(status_lbl)

    cancel_btn = Gtk.Button(label="CLOSE")
    cancel_btn.add_css_class("vm-settings-cancel")
    footer.append(cancel_btn)

    save_btn = Gtk.Button(label="SAVE & APPLY")
    save_btn.add_css_class("vm-settings-save")
    footer.append(save_btn)

    def set_status(text: str, *, is_error: bool = False) -> None:
        status_lbl.remove_css_class("vm-settings-status-ok")
        status_lbl.remove_css_class("vm-settings-status-err")
        status_lbl.add_css_class("vm-settings-status-err" if is_error else "vm-settings-status-ok")
        status_lbl.set_text(text)

    def read_dropdown(key: str) -> str:
        dd, opts = widgets[key]
        idx = int(dd.get_selected())
        return opts[idx] if 0 <= idx < len(opts) else opts[0]

    def read_int(key: str, field: str, lo: int, hi: int) -> int:
        raw = widgets[key].get_text().strip()
        try:
            val = int(raw)
        except ValueError as exc:
            raise ValueError(f"{field} must be an integer") from exc
        if not (lo <= val <= hi):
            raise ValueError(f"{field} must be between {lo} and {hi}")
        return val

    def read_float(key: str, field: str, lo: float, hi: float) -> float:
        raw = widgets[key].get_text().strip()
        try:
            val = float(raw)
        except ValueError as exc:
            raise ValueError(f"{field} must be a number") from exc
        if not (lo <= val <= hi):
            raise ValueError(f"{field} must be between {lo} and {hi}")
        return val

    def on_save(_btn: Any) -> None:
        try:
            updated = copy.deepcopy(state_cfg)
            updated["mode"] = read_dropdown("mode")
            updated["pointer_mode"] = read_dropdown("pointer_mode")
            updated["park_bar_during_capture"] = bool(widgets["park_bar_during_capture"].get_active())

            v = updated["voice"]
            v["auto_send_on_silence"] = bool(widgets["voice.auto_send_on_silence"].get_active())
            v["autopilot"] = bool(widgets["voice.autopilot"].get_active())
            v["silence_ms"] = read_int("voice.silence_ms", "Silence pause", 150, 10000)
            v["onset_ms"] = read_int("voice.onset_ms", "Speech onset", 20, 2000)
            v["min_speech_ms"] = read_int("voice.min_speech_ms", "Min spoken length", 60, 5000)
            v["no_speech_timeout_ms"] = read_int("voice.no_speech_timeout_ms", "Idle listen timeout", 0, 60000)
            v["vad_threshold"] = read_float("voice.vad_threshold", "VAD threshold", 40.0, 15000.0)

            vis = updated["vision"]
            vis["kind"] = read_dropdown("vision.kind")
            vis["base_url"] = widgets["vision.base_url"].get_text().strip()
            default_ep = "/completion" if vis["kind"] == "swooplet" else "/v1/chat/completions"
            vis["endpoint_path"] = widgets["vision.endpoint_path"].get_text().strip() or default_ep
            vis["model"] = widgets["vision.model"].get_text().strip()
            vis["api_key_env"] = widgets["vision.api_key_env"].get_text().strip()
            vis["reasoning_effort"] = read_dropdown("vision.reasoning_effort")
            vis["swooplet_close_up"] = bool(widgets["vision.swooplet_close_up"].get_active())
            vis["max_image_edge"] = read_int("vision.max_image_edge", "Max image edge", 0, 8192)
            vis["jpeg_quality"] = read_int("vision.jpeg_quality", "JPEG quality", 10, 100)
            vis["max_tokens"] = read_int("vision.max_tokens", "Max tokens", 64, 32768)
            vis["max_rounds"] = read_int("vision.max_rounds", "Max rounds", 1, 30)

            s = updated["stt"]
            s["kind"] = read_dropdown("stt.kind")
            s["base_url"] = widgets["stt.base_url"].get_text().strip()
            s["endpoint_path"] = widgets["stt.endpoint_path"].get_text().strip() or "/v1/audio/transcriptions"
            s["model"] = widgets["stt.model"].get_text().strip()
            s["language"] = widgets["stt.language"].get_text().strip()
            s["api_key_env"] = widgets["stt.api_key_env"].get_text().strip()

            sf = updated["safety"]
            sf["confirmations"] = bool(widgets["safety.confirmations"].get_active())
            sf["confirm_countdown_s"] = read_int("safety.confirm_countdown_s", "Countdown", 1, 120)
            sf["fail_closed_on_risk_error"] = bool(widgets["safety.fail_closed_on_risk_error"].get_active())

            dec = updated["decider"]
            dec["kind"] = read_dropdown("decider.kind")
            dec["base_url"] = widgets["decider.base_url"].get_text().strip()
            dec["model"] = widgets["decider.model"].get_text().strip()
            dec["escalation_model"] = widgets["decider.escalation_model"].get_text().strip()
            dec["risk_threshold"] = read_float("decider.risk_threshold", "Risk threshold", 0.0, 1.0)

            saved_path = save_config_atomic(updated, cfg_path)
            state_cfg.clear()
            state_cfg.update(updated)
            reloaded = reload_daemon_service()
            if reloaded:
                set_status("Saved config.toml & restarted voicemagicd")
            else:
                set_status(f"Saved {saved_path.name} (restart voicemagicd to apply)")
            if on_saved is not None:
                on_saved(saved_path)
        except Exception as exc:
            set_status(str(exc), is_error=True)

    def do_close(_widget: Any = None) -> None:
        win.destroy()
        if on_closed is not None:
            on_closed()

    save_btn.connect("clicked", on_save)
    cancel_btn.connect("clicked", do_close)
    close_top.connect("clicked", do_close)

    key_ctrl = Gtk.EventControllerKey()
    key_ctrl.connect(
        "key-pressed",
        lambda _c, kv, _kc, _st: (do_close(), True)[1] if kv == Gdk.KEY_Escape else False,
    )
    win.add_controller(key_ctrl)

    return win
