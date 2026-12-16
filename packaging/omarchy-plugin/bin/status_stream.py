#!/usr/bin/env python3
"""Zero-dependency streaming status bridge from voicemagicd UNIX socket to stdout NDJSON."""

from __future__ import annotations

import json
import os
import socket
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


class Emitter:
    def __init__(self) -> None:
        self._last_payload: str = ""

    def emit(self, state: dict[str, Any]) -> None:
        line = json.dumps(state, separators=(",", ":"), sort_keys=True)
        if line == self._last_payload:
            return
        self._last_payload = line
        try:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()
        except BrokenPipeError:
            sys.exit(0)


def run() -> None:
    sock_path = resolve_socket_path()
    emitter = Emitter()
    backoff = 0.5

    snapshot: dict[str, Any] = {
        "connected": False,
        "state": "offline",
        "mode": "drive",
        "bar_visible": False,
        "autopilot": False,
        "detail": "Stopped",
    }

    while True:
        if not sock_path.exists():
            snapshot.update(
                connected=False,
                state="offline",
                bar_visible=False,
                autopilot=False,
                detail="Stopped",
            )
            emitter.emit(snapshot)
            time.sleep(min(2.0, backoff))
            backoff = min(2.0, backoff * 1.4)
            continue

        sock: socket.socket | None = None
        try:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(3.0)
            sock.connect(str(sock_path))
            sock.settimeout(None)
            backoff = 0.5

            sock.sendall(
                b'{"type":"subscribe","client":"bar"}\n{"type":"get_status"}\n'
            )

            with sock.makefile("r", encoding="utf-8", errors="replace") as reader:
                for raw in reader:
                    raw = raw.strip()
                    if not raw:
                        continue
                    try:
                        msg = json.loads(raw)
                    except json.JSONDecodeError:
                        continue
                    if not isinstance(msg, dict):
                        continue

                    mtype = msg.get("type")
                    if mtype == "response" and msg.get("ok") and isinstance(msg.get("data"), dict):
                        data = msg["data"]
                        if "state" in data:
                            snapshot["connected"] = True
                            snapshot["state"] = str(data.get("state") or "idle")
                            snapshot["mode"] = str(data.get("mode") or snapshot["mode"])
                            snapshot["bar_visible"] = bool(data.get("bar_visible", False))
                            snapshot["autopilot"] = bool(data.get("autopilot", False))
                            snapshot["detail"] = str(data.get("detail") or "")
                            emitter.emit(snapshot)
                    elif mtype == "status":
                        snapshot["connected"] = True
                        snapshot["state"] = str(msg.get("state") or "idle")
                        snapshot["mode"] = str(msg.get("mode") or snapshot["mode"])
                        snapshot["bar_visible"] = bool(msg.get("bar_visible", False))
                        snapshot["autopilot"] = bool(msg.get("autopilot", False))
                        snapshot["detail"] = str(msg.get("detail") or "")
                        emitter.emit(snapshot)
                    elif mtype == "bar_visibility":
                        snapshot["connected"] = True
                        snapshot["bar_visible"] = bool(msg.get("visible", False))
                        emitter.emit(snapshot)
                    elif mtype == "error":
                        snapshot["connected"] = True
                        snapshot["state"] = "error"
                        snapshot["detail"] = str(msg.get("message") or "Error")
                        emitter.emit(snapshot)
        except OSError:
            pass
        finally:
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass

        snapshot.update(
            connected=False,
            state="offline",
            bar_visible=False,
            autopilot=False,
            detail="Stopped",
        )
        emitter.emit(snapshot)
        time.sleep(min(2.0, backoff))
        backoff = min(2.0, backoff * 1.4)


if __name__ == "__main__":
    try:
        run()
    except KeyboardInterrupt:
        sys.exit(0)
