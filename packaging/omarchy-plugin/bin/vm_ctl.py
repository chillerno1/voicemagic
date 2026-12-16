#!/usr/bin/env python3
"""Control helper invoked by the VoiceMagic Omarchy top-bar plugin."""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any


def resolve_socket_path() -> Path:
    explicit = os.environ.get("VOICEMAGIC_SOCKET", "").strip()
    if explicit:
        return Path(explicit)
    runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if runtime:
        return Path(runtime) / "voicemagic" / "control.sock"
    return Path(f"/run/user/{os.getuid()}/voicemagic/control.sock")


def send_rpc(payload: dict[str, Any], *, timeout: float = 1.5) -> dict[str, Any] | None:
    sock_path = resolve_socket_path()
    if not sock_path.exists():
        return None
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(str(sock_path))
            s.sendall((json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8"))
            line = s.makefile("r", encoding="utf-8", errors="replace").readline()
            if not line:
                return None
            parsed = json.loads(line)
            return parsed if isinstance(parsed, dict) else None
    except (OSError, json.JSONDecodeError):
        return None


def get_status() -> dict[str, Any] | None:
    resp = send_rpc({"type": "get_status"})
    if resp and resp.get("ok") and isinstance(resp.get("data"), dict):
        return resp["data"]
    return None


def ensure_started(*, wait_for_ui: bool = True, timeout_s: float = 4.0) -> dict[str, Any] | None:
    status = get_status()
    ui_ready = status is not None and int(status.get("ui_subscribers", 0)) >= 1
    if status is not None and (not wait_for_ui or ui_ready):
        return status

    subprocess.run(
        ["systemctl", "--user", "start", "voicemagicd.service", "voicemagic-ui.service"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )

    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        status = get_status()
        if status is not None:
            if not wait_for_ui or int(status.get("ui_subscribers", 0)) >= 1:
                return status
        time.sleep(0.1)
    return get_status()


def cmd_toggle() -> int:
    status = get_status()
    if status is None or int(status.get("ui_subscribers", 0)) < 1:
        # Cold launch from stopped state: start services and make sure bar opens visibly.
        status = ensure_started(wait_for_ui=True)
        if status is not None and not bool(status.get("bar_visible", False)):
            send_rpc({"type": "toggle_bar"})
        return 0
    send_rpc({"type": "toggle_bar"})
    return 0


def cmd_show() -> int:
    status = ensure_started(wait_for_ui=True)
    if status is not None and not bool(status.get("bar_visible", False)):
        send_rpc({"type": "toggle_bar"})
    return 0


def cmd_hide() -> int:
    status = get_status()
    if status is not None and bool(status.get("bar_visible", False)):
        send_rpc({"type": "toggle_bar"})
    return 0


def cmd_ptt_toggle() -> int:
    status = ensure_started(wait_for_ui=False)
    if status is None:
        return 1
    if str(status.get("state") or "") == "listening":
        send_rpc({"type": "ptt_stop"})
    else:
        send_rpc({"type": "ptt_start"})
    return 0


def cmd_mode(mode: str) -> int:
    if mode not in ("drive", "guide", "dry-run"):
        return 2
    ensure_started(wait_for_ui=False)
    send_rpc({"type": "set_mode", "mode": mode})
    return 0


def cmd_stop() -> int:
    send_rpc({"type": "stop", "reason": "bar_menu"})
    return 0


def cmd_autopilot_toggle() -> int:
    status = ensure_started(wait_for_ui=False)
    if status is None:
        return 1
    current = bool(status.get("autopilot", False))
    send_rpc({"type": "set_autopilot", "enabled": not current})
    return 0


def cmd_settings() -> int:
    ui_bin = shutil.which("voicemagic-ui")
    if not ui_bin:
        local_bin = Path.home() / ".local" / "bin" / "voicemagic-ui"
        ui_bin = str(local_bin) if local_bin.exists() else "voicemagic-ui"
    subprocess.Popen(
        [ui_bin, "--settings"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    return 0


def cmd_quit() -> int:
    subprocess.run(
        [
            "systemctl",
            "--user",
            "stop",
            "voicemagic-ui.service",
            "voicemagicd.service",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    return 0


def main(argv: list[str]) -> int:
    if not argv:
        return 2
    action = argv[0]
    if action == "toggle":
        return cmd_toggle()
    if action == "show":
        return cmd_show()
    if action == "hide":
        return cmd_hide()
    if action == "start":
        ensure_started(wait_for_ui=True)
        return 0
    if action == "ptt-toggle":
        return cmd_ptt_toggle()
    if action == "mode" and len(argv) >= 2:
        return cmd_mode(argv[1])
    if action == "stop":
        return cmd_stop()
    if action == "autopilot-toggle":
        return cmd_autopilot_toggle()
    if action == "settings":
        return cmd_settings()
    if action == "quit":
        return cmd_quit()
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
