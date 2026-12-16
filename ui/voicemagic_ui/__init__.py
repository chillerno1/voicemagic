"""VoiceMagic native Wayland GTK4 Layer-Shell UI package.

Zero third-party pip dependencies: uses Python standard library plus system
PyGObject (Gtk 4.0, Gtk4LayerShell 1.0, PangoCairo) and pycairo.
"""

from __future__ import annotations

import ctypes
from typing import Optional

__version__ = "1.0.0"

_LAYER_SHELL_PRELOADED: Optional[str] = None


def preload_layer_shell() -> Optional[str]:
    """Ensure libgtk4-layer-shell is loaded with RTLD_GLOBAL before GTK/Wayland.

    gtk4-layer-shell intercepts libwayland-client symbols so GTK4 surfaces can
    bind zwlr_layer_shell_v1. Loading it with RTLD_GLOBAL before importing gi
    avoids requiring an external LD_PRELOAD wrapper on systems where Python does
    not link against libgtk4-layer-shell directly.
    """
    global _LAYER_SHELL_PRELOADED
    if _LAYER_SHELL_PRELOADED is not None:
        return _LAYER_SHELL_PRELOADED

    candidates = (
        "libgtk4-layer-shell.so.0",
        "libgtk4-layer-shell.so",
        "/usr/lib/libgtk4-layer-shell.so.0",
        "/usr/lib/libgtk4-layer-shell.so",
        "/usr/lib64/libgtk4-layer-shell.so.0",
        "/usr/lib64/libgtk4-layer-shell.so",
    )
    for candidate in candidates:
        try:
            ctypes.CDLL(candidate, mode=ctypes.RTLD_GLOBAL)
            _LAYER_SHELL_PRELOADED = candidate
            return candidate
        except OSError:
            continue
    return None
