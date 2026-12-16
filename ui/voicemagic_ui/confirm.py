"""Pure fail-closed SafetyGate confirmation countdown state machine.

Designed to be driven by GTK's timeout loop while staying 100% unit-testable
without a display server.
"""

from __future__ import annotations

from typing import Optional

from .protocol import ConfirmReply, ConfirmRequestEvent, ConfirmResolvedEvent


class ConfirmController:
    """Manages an active SafetyGate confirmation with hover-pause and fail-closed timeout."""

    def __init__(self) -> None:
        self._request: Optional[ConfirmRequestEvent] = None
        self._total_ms: int = 0
        self._remaining_ms: int = 0
        self._hovered: bool = False
        self._resolved: bool = False

    @property
    def active(self) -> bool:
        return self._request is not None and not self._resolved

    @property
    def request(self) -> Optional[ConfirmRequestEvent]:
        return self._request if not self._resolved else None

    @property
    def hovered(self) -> bool:
        return self._hovered

    @property
    def remaining_ms(self) -> int:
        return self._remaining_ms

    @property
    def total_ms(self) -> int:
        return self._total_ms

    def start(self, request: ConfirmRequestEvent) -> None:
        """Start tracking a new confirmation request."""
        self._request = request
        # Clamp 0-second requests to 0ms so the next tick fails closed immediately,
        # while positive requests run for countdown_s * 1000 ms.
        self._total_ms = max(0, int(request.countdown_s)) * 1000
        self._remaining_ms = self._total_ms
        self._hovered = False
        self._resolved = False

    def set_hovered(self, hovered: bool) -> None:
        """Pause or resume the countdown based on pointer hover state."""
        self._hovered = bool(hovered)

    def tick(self, elapsed_ms: int) -> Optional[ConfirmReply]:
        """Advance countdown by elapsed_ms.

        - Does nothing while pointer hovers over the confirmation card.
        - When countdown reaches 0, resolves fail-closed (`approved=False`).
        """
        if not self.active or self._request is None:
            return None
        if self._hovered:
            return None
        step = max(0, int(elapsed_ms))
        self._remaining_ms = max(0, self._remaining_ms - step)
        if self._remaining_ms == 0:
            req_id = self._request.id
            self._resolved = True
            return ConfirmReply(id=req_id, approved=False)
        return None

    def approve(self) -> Optional[ConfirmReply]:
        """Explicitly approve the active request (idempotent)."""
        if not self.active or self._request is None:
            return None
        req_id = self._request.id
        self._resolved = True
        return ConfirmReply(id=req_id, approved=True)

    def deny(self) -> Optional[ConfirmReply]:
        """Explicitly deny the active request (idempotent)."""
        if not self.active or self._request is None:
            return None
        req_id = self._request.id
        self._resolved = True
        return ConfirmReply(id=req_id, approved=False)

    def resolve_external(self, event: ConfirmResolvedEvent) -> bool:
        """Clear active confirmation if daemon resolved this request externally."""
        if self._request is not None and self._request.id == event.id:
            self._resolved = True
            self._request = None
            self._remaining_ms = 0
            self._hovered = False
            return True
        return False

    def clear(self) -> None:
        self._request = None
        self._total_ms = 0
        self._remaining_ms = 0
        self._hovered = False
        self._resolved = False

    def fraction(self) -> float:
        if self._total_ms <= 0:
            return 0.0
        return max(0.0, min(1.0, self._remaining_ms / self._total_ms))

    def remaining_seconds(self) -> float:
        return self._remaining_ms / 1000.0
