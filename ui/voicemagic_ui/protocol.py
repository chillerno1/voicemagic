"""NDJSON wire protocol codec and Unix socket client for VoiceMagic.

Matches crates/vm-protocol/src/lib.rs (`ClientMessage`, `DaemonEvent`,
`ActionStep`, `OverlayMarkSpec`, `SixClocks`, and enums) byte-for-byte.
Uses Python standard library only.
"""

from __future__ import annotations

import json
import logging
import math
import os
import socket
import threading
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Callable, Optional, Union

log = logging.getLogger(__name__)

OVERLAY_DEFAULT_TTL_MS: int = 7_000
MAX_NDJSON_LINE_BYTES: int = 4 * 1024 * 1024  # 4 MiB safety cap


class ProtocolError(ValueError):
    """Raised when an incoming or outgoing wire payload violates vm-protocol."""


class ExecutionMode(str, Enum):
    DRIVE = "drive"
    GUIDE = "guide"
    DRY_RUN = "dry-run"

    @classmethod
    def parse(cls, value: Any) -> "ExecutionMode":
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ProtocolError(f"execution mode must be string, got {type(value).__name__}")
        norm = value.strip().lower()
        if norm == "drive":
            return cls.DRIVE
        if norm == "guide":
            return cls.GUIDE
        if norm in ("dry-run", "dryrun", "dry_run"):
            return cls.DRY_RUN
        raise ProtocolError(f"unknown execution mode: {value!r}")

    def next_mode(self) -> "ExecutionMode":
        order = (ExecutionMode.DRIVE, ExecutionMode.GUIDE, ExecutionMode.DRY_RUN)
        return order[(order.index(self) + 1) % len(order)]


class DaemonState(str, Enum):
    IDLE = "idle"
    LISTENING = "listening"
    TRANSCRIBING = "transcribing"
    THINKING = "thinking"
    CONFIRMING = "confirming"
    ACTING = "acting"
    PAUSED = "paused"
    ERROR = "error"

    @classmethod
    def parse(cls, value: Any) -> "DaemonState":
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ProtocolError(f"daemon state must be string, got {type(value).__name__}")
        try:
            return cls(value)
        except ValueError as exc:
            raise ProtocolError(f"unknown daemon state: {value!r}") from exc

    def display_label(self) -> str:
        return {
            DaemonState.IDLE: "Idle",
            DaemonState.LISTENING: "Listening…",
            DaemonState.TRANSCRIBING: "Transcribing…",
            DaemonState.THINKING: "Thinking…",
            DaemonState.CONFIRMING: "Confirming…",
            DaemonState.ACTING: "Acting…",
            DaemonState.PAUSED: "Paused",
            DaemonState.ERROR: "Error",
        }[self]


class WindowOperation(str, Enum):
    FULLSCREEN = "fullscreen"
    TOGGLE_FLOAT = "toggle_float"
    CLOSE = "close"
    FOCUS_LAST = "focus_last"

    @classmethod
    def parse(cls, value: Any) -> "WindowOperation":
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ProtocolError(f"window op must be string, got {type(value).__name__}")
        try:
            return cls(value)
        except ValueError as exc:
            raise ProtocolError(f"unknown window operation: {value!r}") from exc


# ---------------------------------------------------------------------------
# Validation helpers
# ---------------------------------------------------------------------------


def _require_mapping(obj: Any, context: str) -> dict[str, Any]:
    if not isinstance(obj, dict):
        raise ProtocolError(f"{context} must be a JSON object")
    return obj


def _require_str(obj: dict[str, Any], key: str, context: str) -> str:
    if key not in obj or not isinstance(obj[key], str):
        raise ProtocolError(f"{context}.{key} must be a string")
    return obj[key]


def _optional_str(obj: dict[str, Any], key: str, context: str) -> Optional[str]:
    val = obj.get(key)
    if val is None:
        return None
    if not isinstance(val, str):
        raise ProtocolError(f"{context}.{key} must be a string or null")
    return val


def _require_bool(obj: dict[str, Any], key: str, context: str) -> bool:
    if key not in obj or not isinstance(obj[key], bool):
        raise ProtocolError(f"{context}.{key} must be a boolean")
    return obj[key]


def _optional_bool(obj: dict[str, Any], key: str, context: str) -> Optional[bool]:
    val = obj.get(key)
    if val is None:
        return None
    if not isinstance(val, bool):
        raise ProtocolError(f"{context}.{key} must be a boolean or null")
    return val


def _require_int(obj: dict[str, Any], key: str, context: str) -> int:
    val = obj.get(key)
    if isinstance(val, bool) or not isinstance(val, int):
        raise ProtocolError(f"{context}.{key} must be an integer")
    return val


def _optional_int(obj: dict[str, Any], key: str, default: int, context: str) -> int:
    if key not in obj or obj[key] is None:
        return default
    return _require_int(obj, key, context)


def _require_float(obj: dict[str, Any], key: str, context: str) -> float:
    val = obj.get(key)
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        raise ProtocolError(f"{context}.{key} must be a number")
    fval = float(val)
    if not math.isfinite(fval):
        raise ProtocolError(f"{context}.{key} must be finite")
    return fval


def _optional_float(obj: dict[str, Any], key: str, context: str) -> Optional[float]:
    val = obj.get(key)
    if val is None:
        return None
    return _require_float(obj, key, context)


# ---------------------------------------------------------------------------
# ActionStep (closed 16-action schema, tagged with "action")
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class MoveAction:
    x: float
    y: float

    def to_dict(self) -> dict[str, Any]:
        return {"action": "move", "x": self.x, "y": self.y}

    def short_description(self) -> str:
        return f"move({self.x:.0f}, {self.y:.0f})"


@dataclass(frozen=True)
class ClickAction:
    x: Optional[float] = None
    y: Optional[float] = None

    def to_dict(self) -> dict[str, Any]:
        return {"action": "click", "x": self.x, "y": self.y}

    def short_description(self) -> str:
        if self.x is not None and self.y is not None:
            return f"click({self.x:.0f}, {self.y:.0f})"
        return "click()"


@dataclass(frozen=True)
class DoubleClickAction:
    x: Optional[float] = None
    y: Optional[float] = None

    def to_dict(self) -> dict[str, Any]:
        return {"action": "double_click", "x": self.x, "y": self.y}

    def short_description(self) -> str:
        if self.x is not None and self.y is not None:
            return f"double_click({self.x:.0f}, {self.y:.0f})"
        return "double_click()"


@dataclass(frozen=True)
class RightClickAction:
    x: Optional[float] = None
    y: Optional[float] = None

    def to_dict(self) -> dict[str, Any]:
        return {"action": "right_click", "x": self.x, "y": self.y}

    def short_description(self) -> str:
        if self.x is not None and self.y is not None:
            return f"right_click({self.x:.0f}, {self.y:.0f})"
        return "right_click()"


@dataclass(frozen=True)
class DragAction:
    x1: float
    y1: float
    x2: float
    y2: float

    def to_dict(self) -> dict[str, Any]:
        return {"action": "drag", "x1": self.x1, "y1": self.y1, "x2": self.x2, "y2": self.y2}

    def short_description(self) -> str:
        return f"drag({self.x1:.0f},{self.y1:.0f} -> {self.x2:.0f},{self.y2:.0f})"


@dataclass(frozen=True)
class ScrollAction:
    dy: int
    dx: int = 0

    def to_dict(self) -> dict[str, Any]:
        return {"action": "scroll", "dy": self.dy, "dx": self.dx}

    def short_description(self) -> str:
        return f"scroll(dx={self.dx}, dy={self.dy})"


@dataclass(frozen=True)
class PressAction:
    keys: str

    def to_dict(self) -> dict[str, Any]:
        return {"action": "press", "keys": self.keys}

    def short_description(self) -> str:
        return f"press({self.keys})"


@dataclass(frozen=True)
class TypeAction:
    text: str

    def to_dict(self) -> dict[str, Any]:
        return {"action": "type", "text": self.text}

    def short_description(self) -> str:
        return f"type({len(self.text)} chars)"


@dataclass(frozen=True)
class OpenAction:
    target: str

    def to_dict(self) -> dict[str, Any]:
        return {"action": "open", "target": self.target}

    def short_description(self) -> str:
        return f"open({self.target})"


@dataclass(frozen=True)
class WorkspaceAction:
    target: str

    def to_dict(self) -> dict[str, Any]:
        return {"action": "workspace", "target": self.target}

    def short_description(self) -> str:
        return f"workspace({self.target})"


@dataclass(frozen=True)
class WindowOpAction:
    op: WindowOperation

    def to_dict(self) -> dict[str, Any]:
        return {"action": "window_op", "op": self.op.value}

    def short_description(self) -> str:
        return f"window_op({self.op.value})"


@dataclass(frozen=True)
class LabelAction:
    text: str
    x: float
    y: float

    def to_dict(self) -> dict[str, Any]:
        return {"action": "label", "text": self.text, "x": self.x, "y": self.y}

    def short_description(self) -> str:
        return f'label("{self.text}" @ {self.x:.0f},{self.y:.0f})'


@dataclass(frozen=True)
class BoxAction:
    x: float
    y: float
    w: float
    h: float
    label: Optional[str] = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "action": "box",
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "label": self.label,
        }

    def short_description(self) -> str:
        return f"box({self.x:.0f},{self.y:.0f} {self.w:.0f}x{self.h:.0f})"


@dataclass(frozen=True)
class LineAction:
    x1: float
    y1: float
    x2: float
    y2: float

    def to_dict(self) -> dict[str, Any]:
        return {"action": "line", "x1": self.x1, "y1": self.y1, "x2": self.x2, "y2": self.y2}

    def short_description(self) -> str:
        return f"line({self.x1:.0f},{self.y1:.0f} -> {self.x2:.0f},{self.y2:.0f})"


@dataclass(frozen=True)
class CopyRegionAction:
    x: float
    y: float
    w: float
    h: float

    def to_dict(self) -> dict[str, Any]:
        return {"action": "copy_region", "x": self.x, "y": self.y, "w": self.w, "h": self.h}

    def short_description(self) -> str:
        return f"copy_region({self.x:.0f},{self.y:.0f} {self.w:.0f}x{self.h:.0f})"


@dataclass(frozen=True)
class WaitAction:
    ms: int

    def to_dict(self) -> dict[str, Any]:
        return {"action": "wait", "ms": self.ms}

    def short_description(self) -> str:
        return f"wait({self.ms}ms)"


ActionStep = Union[
    MoveAction,
    ClickAction,
    DoubleClickAction,
    RightClickAction,
    DragAction,
    ScrollAction,
    PressAction,
    TypeAction,
    OpenAction,
    WorkspaceAction,
    WindowOpAction,
    LabelAction,
    BoxAction,
    LineAction,
    CopyRegionAction,
    WaitAction,
]


def decode_action_step(obj: Any) -> ActionStep:
    data = _require_mapping(obj, "ActionStep")
    action = _require_str(data, "action", "ActionStep")
    if action == "move":
        return MoveAction(
            x=_require_float(data, "x", "ActionStep.move"),
            y=_require_float(data, "y", "ActionStep.move"),
        )
    if action == "click":
        return ClickAction(
            x=_optional_float(data, "x", "ActionStep.click"),
            y=_optional_float(data, "y", "ActionStep.click"),
        )
    if action == "double_click":
        return DoubleClickAction(
            x=_optional_float(data, "x", "ActionStep.double_click"),
            y=_optional_float(data, "y", "ActionStep.double_click"),
        )
    if action == "right_click":
        return RightClickAction(
            x=_optional_float(data, "x", "ActionStep.right_click"),
            y=_optional_float(data, "y", "ActionStep.right_click"),
        )
    if action == "drag":
        return DragAction(
            x1=_require_float(data, "x1", "ActionStep.drag"),
            y1=_require_float(data, "y1", "ActionStep.drag"),
            x2=_require_float(data, "x2", "ActionStep.drag"),
            y2=_require_float(data, "y2", "ActionStep.drag"),
        )
    if action == "scroll":
        return ScrollAction(
            dy=_require_int(data, "dy", "ActionStep.scroll"),
            dx=_optional_int(data, "dx", 0, "ActionStep.scroll"),
        )
    if action == "press":
        return PressAction(keys=_require_str(data, "keys", "ActionStep.press"))
    if action == "type":
        return TypeAction(text=_require_str(data, "text", "ActionStep.type"))
    if action == "open":
        return OpenAction(target=_require_str(data, "target", "ActionStep.open"))
    if action == "workspace":
        return WorkspaceAction(target=_require_str(data, "target", "ActionStep.workspace"))
    if action == "window_op":
        return WindowOpAction(op=WindowOperation.parse(data.get("op")))
    if action == "label":
        return LabelAction(
            text=_require_str(data, "text", "ActionStep.label"),
            x=_require_float(data, "x", "ActionStep.label"),
            y=_require_float(data, "y", "ActionStep.label"),
        )
    if action == "box":
        return BoxAction(
            x=_require_float(data, "x", "ActionStep.box"),
            y=_require_float(data, "y", "ActionStep.box"),
            w=_require_float(data, "w", "ActionStep.box"),
            h=_require_float(data, "h", "ActionStep.box"),
            label=_optional_str(data, "label", "ActionStep.box"),
        )
    if action == "line":
        return LineAction(
            x1=_require_float(data, "x1", "ActionStep.line"),
            y1=_require_float(data, "y1", "ActionStep.line"),
            x2=_require_float(data, "x2", "ActionStep.line"),
            y2=_require_float(data, "y2", "ActionStep.line"),
        )
    if action == "copy_region":
        return CopyRegionAction(
            x=_require_float(data, "x", "ActionStep.copy_region"),
            y=_require_float(data, "y", "ActionStep.copy_region"),
            w=_require_float(data, "w", "ActionStep.copy_region"),
            h=_require_float(data, "h", "ActionStep.copy_region"),
        )
    if action == "wait":
        ms = _require_int(data, "ms", "ActionStep.wait")
        if ms < 0:
            raise ProtocolError("ActionStep.wait.ms must be non-negative")
        return WaitAction(ms=ms)
    raise ProtocolError(f"unknown ActionStep variant: {action!r}")


# ---------------------------------------------------------------------------
# OverlayMarkSpec (tagged with "kind") & SixClocks
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class LabelMark:
    text: str
    x: float
    y: float

    def to_dict(self) -> dict[str, Any]:
        return {"kind": "label", "text": self.text, "x": self.x, "y": self.y}


@dataclass(frozen=True)
class BoxMark:
    x: float
    y: float
    w: float
    h: float
    label: Optional[str] = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "kind": "box",
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "label": self.label,
        }


@dataclass(frozen=True)
class LineMark:
    x1: float
    y1: float
    x2: float
    y2: float

    def to_dict(self) -> dict[str, Any]:
        return {"kind": "line", "x1": self.x1, "y1": self.y1, "x2": self.x2, "y2": self.y2}


OverlayMarkSpec = Union[LabelMark, BoxMark, LineMark]


def decode_overlay_mark(obj: Any) -> OverlayMarkSpec:
    data = _require_mapping(obj, "OverlayMarkSpec")
    kind = _require_str(data, "kind", "OverlayMarkSpec")
    if kind == "label":
        return LabelMark(
            text=_require_str(data, "text", "OverlayMarkSpec.label"),
            x=_require_float(data, "x", "OverlayMarkSpec.label"),
            y=_require_float(data, "y", "OverlayMarkSpec.label"),
        )
    if kind == "box":
        return BoxMark(
            x=_require_float(data, "x", "OverlayMarkSpec.box"),
            y=_require_float(data, "y", "OverlayMarkSpec.box"),
            w=_require_float(data, "w", "OverlayMarkSpec.box"),
            h=_require_float(data, "h", "OverlayMarkSpec.box"),
            label=_optional_str(data, "label", "OverlayMarkSpec.box"),
        )
    if kind == "line":
        return LineMark(
            x1=_require_float(data, "x1", "OverlayMarkSpec.line"),
            y1=_require_float(data, "y1", "OverlayMarkSpec.line"),
            x2=_require_float(data, "x2", "OverlayMarkSpec.line"),
            y2=_require_float(data, "y2", "OverlayMarkSpec.line"),
        )
    raise ProtocolError(f"unknown OverlayMarkSpec kind: {kind!r}")


@dataclass(frozen=True)
class SixClocks:
    obs_ms: int = 0
    net_ms: int = 0
    inf_ms: int = 0
    disp_ms: int = 0
    app_ms: int = 0
    fb_ms: int = 0

    def to_dict(self) -> dict[str, int]:
        return {
            "obs_ms": self.obs_ms,
            "net_ms": self.net_ms,
            "inf_ms": self.inf_ms,
            "disp_ms": self.disp_ms,
            "app_ms": self.app_ms,
            "fb_ms": self.fb_ms,
        }

    @classmethod
    def from_dict(cls, obj: Any) -> "SixClocks":
        data = _require_mapping(obj, "SixClocks")
        return cls(
            obs_ms=_require_int(data, "obs_ms", "SixClocks"),
            net_ms=_require_int(data, "net_ms", "SixClocks"),
            inf_ms=_require_int(data, "inf_ms", "SixClocks"),
            disp_ms=_require_int(data, "disp_ms", "SixClocks"),
            app_ms=_require_int(data, "app_ms", "SixClocks"),
            fb_ms=_require_int(data, "fb_ms", "SixClocks"),
        )

    @property
    def total_ms(self) -> int:
        return self.obs_ms + self.net_ms + self.inf_ms + self.disp_ms + self.app_ms + self.fb_ms


# ---------------------------------------------------------------------------
# ClientMessage (tagged with "type", snake_case)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Subscribe:
    client: str = "ui"

    def to_dict(self) -> dict[str, Any]:
        return {"type": "subscribe", "client": self.client}


@dataclass(frozen=True)
class ToggleBar:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "toggle_bar"}


@dataclass(frozen=True)
class SubmitPrompt:
    text: str
    pointing_only: Optional[bool] = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "submit_prompt",
            "text": self.text,
            "pointing_only": self.pointing_only,
        }


@dataclass(frozen=True)
class PttStart:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "ptt_start"}


@dataclass(frozen=True)
class PttStop:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "ptt_stop"}


@dataclass(frozen=True)
class Stop:
    reason: Optional[str] = None

    def to_dict(self) -> dict[str, Any]:
        return {"type": "stop", "reason": self.reason}


@dataclass(frozen=True)
class SetMode:
    mode: ExecutionMode

    def to_dict(self) -> dict[str, Any]:
        return {"type": "set_mode", "mode": self.mode.value}


@dataclass(frozen=True)
class SetAutopilot:
    enabled: bool

    def to_dict(self) -> dict[str, Any]:
        return {"type": "set_autopilot", "enabled": self.enabled}


@dataclass(frozen=True)
class ConfirmReply:
    id: str
    approved: bool

    def to_dict(self) -> dict[str, Any]:
        return {"type": "confirm_reply", "id": self.id, "approved": self.approved}


@dataclass(frozen=True)
class GetStatus:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "get_status"}


@dataclass(frozen=True)
class Observe:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "observe"}


@dataclass(frozen=True)
class Act:
    steps: tuple[ActionStep, ...] = field(default_factory=tuple)
    pointing_only: Optional[bool] = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "act",
            "steps": [step.to_dict() for step in self.steps],
            "pointing_only": self.pointing_only,
        }


ClientMessage = Union[
    Subscribe,
    ToggleBar,
    SubmitPrompt,
    PttStart,
    PttStop,
    Stop,
    SetMode,
    SetAutopilot,
    ConfirmReply,
    GetStatus,
    Observe,
    Act,
]


def encode_client_message(msg: ClientMessage) -> str:
    """Encode a ClientMessage into compact single-line JSON (without trailing newline)."""
    return json.dumps(msg.to_dict(), separators=(",", ":"), ensure_ascii=False)


def encode_ndjson_line(msg: ClientMessage) -> bytes:
    """Encode a ClientMessage as an NDJSON UTF-8 frame terminated by '\\n'."""
    return (encode_client_message(msg) + "\n").encode("utf-8")


def decode_client_message(raw: Union[str, bytes, dict[str, Any]]) -> ClientMessage:
    """Decode a JSON string/bytes/dict into a typed ClientMessage."""
    if isinstance(raw, (str, bytes)):
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError as exc:
            raise ProtocolError(f"invalid ClientMessage JSON: {exc}") from exc
    else:
        parsed = raw

    data = _require_mapping(parsed, "ClientMessage")
    msg_type = _require_str(data, "type", "ClientMessage")

    if msg_type == "subscribe":
        return Subscribe(client=_require_str(data, "client", "ClientMessage.subscribe"))
    if msg_type == "toggle_bar":
        return ToggleBar()
    if msg_type == "submit_prompt":
        return SubmitPrompt(
            text=_require_str(data, "text", "ClientMessage.submit_prompt"),
            pointing_only=_optional_bool(data, "pointing_only", "ClientMessage.submit_prompt"),
        )
    if msg_type == "ptt_start":
        return PttStart()
    if msg_type == "ptt_stop":
        return PttStop()
    if msg_type == "stop":
        return Stop(reason=_optional_str(data, "reason", "ClientMessage.stop"))
    if msg_type == "set_mode":
        return SetMode(mode=ExecutionMode.parse(data.get("mode")))
    if msg_type == "set_autopilot":
        return SetAutopilot(enabled=_require_bool(data, "enabled", "ClientMessage.set_autopilot"))
    if msg_type == "confirm_reply":
        return ConfirmReply(
            id=_require_str(data, "id", "ClientMessage.confirm_reply"),
            approved=_require_bool(data, "approved", "ClientMessage.confirm_reply"),
        )
    if msg_type == "get_status":
        return GetStatus()
    if msg_type == "observe":
        return Observe()
    if msg_type == "act":
        raw_steps = data.get("steps")
        if not isinstance(raw_steps, list):
            raise ProtocolError("ClientMessage.act.steps must be a list")
        steps = tuple(decode_action_step(item) for item in raw_steps)
        return Act(
            steps=steps,
            pointing_only=_optional_bool(data, "pointing_only", "ClientMessage.act"),
        )
    raise ProtocolError(f"unknown ClientMessage type: {msg_type!r}")


# ---------------------------------------------------------------------------
# DaemonEvent (tagged with "type", snake_case)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class StatusEvent:
    state: DaemonState
    mode: ExecutionMode
    epoch: int
    bar_visible: bool
    detail: Optional[str] = None
    last_transcript: Optional[str] = None
    last_answer: Optional[str] = None
    autopilot: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "status",
            "state": self.state.value,
            "mode": self.mode.value,
            "epoch": self.epoch,
            "bar_visible": self.bar_visible,
            "autopilot": self.autopilot,
            "detail": self.detail,
            "last_transcript": self.last_transcript,
            "last_answer": self.last_answer,
        }


@dataclass(frozen=True)
class BarVisibilityEvent:
    visible: bool
    parked: bool

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "bar_visibility",
            "visible": self.visible,
            "parked": self.parked,
        }


@dataclass(frozen=True)
class AudioLevelEvent:
    rms: float
    speaking: bool

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "audio_level",
            "rms": self.rms,
            "speaking": self.speaking,
        }


@dataclass(frozen=True)
class TranscriptEvent:
    text: str
    source: str
    latency_ms: int

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "transcript",
            "text": self.text,
            "source": self.source,
            "latency_ms": self.latency_ms,
        }


@dataclass(frozen=True)
class OverlayMarkEvent:
    mark: OverlayMarkSpec
    ttl_ms: int = OVERLAY_DEFAULT_TTL_MS

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "overlay_mark",
            "mark": self.mark.to_dict(),
            "ttl_ms": self.ttl_ms,
        }


@dataclass(frozen=True)
class OverlayClearEvent:
    def to_dict(self) -> dict[str, Any]:
        return {"type": "overlay_clear"}


@dataclass(frozen=True)
class ConfirmRequestEvent:
    id: str
    summary: str
    reason: str
    risk_score: float
    countdown_s: int
    steps: tuple[ActionStep, ...]

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "confirm_request",
            "id": self.id,
            "summary": self.summary,
            "reason": self.reason,
            "risk_score": self.risk_score,
            "countdown_s": self.countdown_s,
            "steps": [step.to_dict() for step in self.steps],
        }


@dataclass(frozen=True)
class ConfirmResolvedEvent:
    id: str
    approved: bool
    reason: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "confirm_resolved",
            "id": self.id,
            "approved": self.approved,
            "reason": self.reason,
        }


@dataclass(frozen=True)
class TurnFinishedEvent:
    epoch: int
    answer: Optional[str]
    steps_executed: int
    via: str
    clocks: SixClocks

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "turn_finished",
            "epoch": self.epoch,
            "answer": self.answer,
            "steps_executed": self.steps_executed,
            "via": self.via,
            "clocks": self.clocks.to_dict(),
        }


@dataclass(frozen=True)
class ResponseEvent:
    ok: bool
    data: Any
    error: Optional[str] = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "type": "response",
            "ok": self.ok,
            "data": self.data,
            "error": self.error,
        }


@dataclass(frozen=True)
class ErrorEvent:
    message: str

    def to_dict(self) -> dict[str, Any]:
        return {"type": "error", "message": self.message}


DaemonEvent = Union[
    StatusEvent,
    BarVisibilityEvent,
    AudioLevelEvent,
    TranscriptEvent,
    OverlayMarkEvent,
    OverlayClearEvent,
    ConfirmRequestEvent,
    ConfirmResolvedEvent,
    TurnFinishedEvent,
    ResponseEvent,
    ErrorEvent,
]


def encode_daemon_event(event: DaemonEvent) -> str:
    """Encode a DaemonEvent into compact single-line JSON."""
    return json.dumps(event.to_dict(), separators=(",", ":"), ensure_ascii=False)


def decode_daemon_event(raw: Union[str, bytes, dict[str, Any]]) -> DaemonEvent:
    """Decode a JSON string/bytes/dict into a typed DaemonEvent."""
    if isinstance(raw, (str, bytes)):
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError as exc:
            raise ProtocolError(f"invalid DaemonEvent JSON: {exc}") from exc
    else:
        parsed = raw

    data = _require_mapping(parsed, "DaemonEvent")
    event_type = _require_str(data, "type", "DaemonEvent")

    if event_type == "status":
        autopilot_raw = _optional_bool(data, "autopilot", "DaemonEvent.status")
        return StatusEvent(
            state=DaemonState.parse(data.get("state")),
            mode=ExecutionMode.parse(data.get("mode")),
            epoch=_require_int(data, "epoch", "DaemonEvent.status"),
            bar_visible=_require_bool(data, "bar_visible", "DaemonEvent.status"),
            detail=_optional_str(data, "detail", "DaemonEvent.status"),
            last_transcript=_optional_str(data, "last_transcript", "DaemonEvent.status"),
            last_answer=_optional_str(data, "last_answer", "DaemonEvent.status"),
            autopilot=bool(autopilot_raw) if autopilot_raw is not None else False,
        )
    if event_type == "bar_visibility":
        return BarVisibilityEvent(
            visible=_require_bool(data, "visible", "DaemonEvent.bar_visibility"),
            parked=_require_bool(data, "parked", "DaemonEvent.bar_visibility"),
        )
    if event_type == "audio_level":
        return AudioLevelEvent(
            rms=_require_float(data, "rms", "DaemonEvent.audio_level"),
            speaking=_require_bool(data, "speaking", "DaemonEvent.audio_level"),
        )
    if event_type == "transcript":
        return TranscriptEvent(
            text=_require_str(data, "text", "DaemonEvent.transcript"),
            source=_require_str(data, "source", "DaemonEvent.transcript"),
            latency_ms=_require_int(data, "latency_ms", "DaemonEvent.transcript"),
        )
    if event_type == "overlay_mark":
        ttl_ms = _require_int(data, "ttl_ms", "DaemonEvent.overlay_mark")
        if ttl_ms < 0:
            raise ProtocolError("DaemonEvent.overlay_mark.ttl_ms must be non-negative")
        return OverlayMarkEvent(
            mark=decode_overlay_mark(data.get("mark")),
            ttl_ms=ttl_ms,
        )
    if event_type == "overlay_clear":
        return OverlayClearEvent()
    if event_type == "confirm_request":
        raw_steps = data.get("steps")
        if not isinstance(raw_steps, list):
            raise ProtocolError("DaemonEvent.confirm_request.steps must be a list")
        countdown_s = _require_int(data, "countdown_s", "DaemonEvent.confirm_request")
        if countdown_s < 0:
            raise ProtocolError("DaemonEvent.confirm_request.countdown_s must be non-negative")
        return ConfirmRequestEvent(
            id=_require_str(data, "id", "DaemonEvent.confirm_request"),
            summary=_require_str(data, "summary", "DaemonEvent.confirm_request"),
            reason=_require_str(data, "reason", "DaemonEvent.confirm_request"),
            risk_score=_require_float(data, "risk_score", "DaemonEvent.confirm_request"),
            countdown_s=countdown_s,
            steps=tuple(decode_action_step(step) for step in raw_steps),
        )
    if event_type == "confirm_resolved":
        return ConfirmResolvedEvent(
            id=_require_str(data, "id", "DaemonEvent.confirm_resolved"),
            approved=_require_bool(data, "approved", "DaemonEvent.confirm_resolved"),
            reason=_require_str(data, "reason", "DaemonEvent.confirm_resolved"),
        )
    if event_type == "turn_finished":
        return TurnFinishedEvent(
            epoch=_require_int(data, "epoch", "DaemonEvent.turn_finished"),
            answer=_optional_str(data, "answer", "DaemonEvent.turn_finished"),
            steps_executed=_require_int(data, "steps_executed", "DaemonEvent.turn_finished"),
            via=_require_str(data, "via", "DaemonEvent.turn_finished"),
            clocks=SixClocks.from_dict(data.get("clocks")),
        )
    if event_type == "response":
        return ResponseEvent(
            ok=_require_bool(data, "ok", "DaemonEvent.response"),
            data=data.get("data"),
            error=_optional_str(data, "error", "DaemonEvent.response"),
        )
    if event_type == "error":
        return ErrorEvent(message=_require_str(data, "message", "DaemonEvent.error"))

    raise ProtocolError(f"unknown DaemonEvent type: {event_type!r}")


# ---------------------------------------------------------------------------
# Socket path resolution & threaded NDJSON client
# ---------------------------------------------------------------------------


def resolve_socket_path(explicit: Optional[Union[str, Path]] = None) -> Path:
    """Resolve the VoiceMagic control socket path matching Config::resolved_socket_path."""
    if explicit is not None and str(explicit).strip():
        return Path(str(explicit).strip())
    env_sock = os.environ.get("VOICEMAGIC_SOCKET", "").strip()
    if env_sock:
        return Path(env_sock)
    xdg_runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if xdg_runtime:
        return Path(xdg_runtime) / "voicemagic" / "control.sock"
    return Path("/tmp/voicemagic-control.sock")


class DaemonSocketClient:
    """Threaded AF_UNIX NDJSON client with automatic exponential backoff reconnect.

    Automatically sends `Subscribe(client="ui")` and `GetStatus()` upon connect.
    """

    def __init__(
        self,
        socket_path: Optional[Union[str, Path]] = None,
        *,
        client_name: str = "ui",
        on_event: Optional[Callable[[DaemonEvent], None]] = None,
        on_connection_change: Optional[Callable[[bool, str], None]] = None,
        initial_backoff_s: float = 0.25,
        max_backoff_s: float = 3.0,
    ) -> None:
        self.socket_path = resolve_socket_path(socket_path)
        self.client_name = client_name
        self._on_event = on_event
        self._on_connection_change = on_connection_change
        self._initial_backoff_s = max(0.05, float(initial_backoff_s))
        self._max_backoff_s = max(self._initial_backoff_s, float(max_backoff_s))

        self._stop_event = threading.Event()
        self._send_lock = threading.Lock()
        self._sock: Optional[socket.socket] = None
        self._connected = False
        self._thread: Optional[threading.Thread] = None

    @property
    def connected(self) -> bool:
        return self._connected

    def start(self) -> None:
        if self._thread is not None and self._thread.is_alive():
            return
        self._stop_event.clear()
        self._thread = threading.Thread(
            target=self._run_loop,
            name="voicemagic-ipc",
            daemon=True,
        )
        self._thread.start()

    def stop(self, join_timeout: float = 2.0) -> None:
        self._stop_event.set()
        self._close_socket()
        if self._thread is not None and self._thread.is_alive():
            self._thread.join(timeout=join_timeout)

    def send(self, msg: ClientMessage) -> bool:
        """Send a ClientMessage as NDJSON. Returns True if written to the active socket."""
        payload = encode_ndjson_line(msg)
        with self._send_lock:
            sock = self._sock
            if sock is None:
                return False
            try:
                sock.sendall(payload)
                return True
            except OSError as exc:
                log.debug("Failed writing %s to daemon socket: %s", type(msg).__name__, exc)
                self._close_socket_locked()
                return False

    def _set_connected(self, connected: bool, reason: str) -> None:
        if self._connected == connected:
            return
        self._connected = connected
        if self._on_connection_change is not None:
            try:
                self._on_connection_change(connected, reason)
            except Exception:
                log.exception("on_connection_change callback raised")

    def _close_socket(self) -> None:
        with self._send_lock:
            self._close_socket_locked()

    def _close_socket_locked(self) -> None:
        sock = self._sock
        self._sock = None
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass

    def _run_loop(self) -> None:
        backoff = self._initial_backoff_s
        while not self._stop_event.is_set():
            sock: Optional[socket.socket] = None
            try:
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.settimeout(2.0)
                sock.connect(str(self.socket_path))
                # Connected: switch to blocking read with periodic timeout for clean shutdown.
                sock.settimeout(0.5)
                with self._send_lock:
                    self._sock = sock
                    sock.sendall(encode_ndjson_line(Subscribe(client=self.client_name)))
                    sock.sendall(encode_ndjson_line(GetStatus()))

                backoff = self._initial_backoff_s
                self._set_connected(True, f"connected to {self.socket_path}")
                self._read_loop(sock)
                disconnect_reason = "daemon closed connection"
            except OSError as exc:
                disconnect_reason = f"socket unavailable ({exc})"
            finally:
                with self._send_lock:
                    if self._sock is sock:
                        self._close_socket_locked()
                    elif sock is not None:
                        try:
                            sock.close()
                        except OSError:
                            pass

            self._set_connected(False, disconnect_reason)
            if self._stop_event.is_set():
                break
            self._stop_event.wait(backoff)
            backoff = min(backoff * 2.0, self._max_backoff_s)

    def _read_loop(self, sock: socket.socket) -> None:
        buf = bytearray()
        while not self._stop_event.is_set():
            try:
                chunk = sock.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                return
            if not chunk:
                return
            buf.extend(chunk)
            if len(buf) > MAX_NDJSON_LINE_BYTES and b"\n" not in buf:
                log.warning("Dropping oversized NDJSON frame (> %d bytes)", MAX_NDJSON_LINE_BYTES)
                buf.clear()
                return
            while True:
                nl_idx = buf.find(b"\n")
                if nl_idx == -1:
                    break
                raw_line = bytes(buf[:nl_idx]).strip()
                del buf[: nl_idx + 1]
                if not raw_line:
                    continue
                try:
                    event = decode_daemon_event(raw_line)
                except ProtocolError as exc:
                    log.warning("Ignoring malformed DaemonEvent: %s", exc)
                    continue
                if self._on_event is not None:
                    try:
                        self._on_event(event)
                    except Exception:
                        log.exception("on_event callback raised")
