"""Module entrypoint for `python3 -m voicemagic_ui`."""

from __future__ import annotations

import sys

from . import preload_layer_shell

preload_layer_shell()

from .app import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
