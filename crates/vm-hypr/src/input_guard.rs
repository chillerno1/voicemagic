use crate::types::CursorPos;
use vm_protocol::PointerMode;

pub const SENSITIVE_WATCH_PX: f64 = 5.0;
pub const SENSITIVE_ACTION_PX: f64 = 6.0;
pub const STANDARD_WATCH_PX: f64 = 10.0;
pub const STANDARD_ACTION_PX: f64 = 10.0;
pub const CONTROLLER_ANCHOR_PX: f64 = 16.0;
pub const CONTROLLER_ACTION_PX: f64 = 16.0;
pub const CONTROLLER_DRIFT_PX_PER_SEC: f64 = 25.0;
pub const CONTROLLER_MAX_DT_MS: u64 = 150;
pub const CONTROLLER_OUTER_CEILING_PX: f64 = 64.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerThresholds {
    pub watch_px: f64,
    pub action_px: f64,
    pub drift_px_per_sec: f64,
    pub max_dt_ms: u64,
    pub outer_ceiling_px: f64,
}

pub const fn thresholds_for(mode: PointerMode) -> PointerThresholds {
    match mode {
        PointerMode::Sensitive => PointerThresholds {
            watch_px: SENSITIVE_WATCH_PX,
            action_px: SENSITIVE_ACTION_PX,
            drift_px_per_sec: 0.0,
            max_dt_ms: 0,
            outer_ceiling_px: SENSITIVE_WATCH_PX,
        },
        PointerMode::Standard => PointerThresholds {
            watch_px: STANDARD_WATCH_PX,
            action_px: STANDARD_ACTION_PX,
            drift_px_per_sec: 0.0,
            max_dt_ms: 0,
            outer_ceiling_px: STANDARD_WATCH_PX,
        },
        PointerMode::Controller => PointerThresholds {
            watch_px: CONTROLLER_ANCHOR_PX,
            action_px: CONTROLLER_ACTION_PX,
            drift_px_per_sec: CONTROLLER_DRIFT_PX_PER_SEC,
            max_dt_ms: CONTROLLER_MAX_DT_MS,
            outer_ceiling_px: CONTROLLER_OUTER_CEILING_PX,
        },
    }
}

/// Target-relative action check: returns `true` if the observed cursor position
/// deviates from `expected` by more than `mode`'s action threshold.
pub fn moved_during_action(expected: CursorPos, observed: CursorPos, mode: PointerMode) -> bool {
    expected.distance_to(observed) > thresholds_for(mode).action_px
}

/// Cooperative human-takeover detector wrapping a configured `PointerMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputGuard {
    mode: PointerMode,
}

impl InputGuard {
    pub const fn new(mode: PointerMode) -> Self {
        Self { mode }
    }

    pub const fn mode(&self) -> PointerMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: PointerMode) {
        self.mode = mode;
    }

    pub fn moved_during_action(&self, expected: CursorPos, observed: CursorPos) -> bool {
        moved_during_action(expected, observed, self.mode)
    }

    pub fn watch(&self, origin: CursorPos) -> WatchState {
        WatchState::new(origin, self.mode)
    }
}

/// Pure, deterministic wait-time drift state machine for cooperative takeover detection.
///
/// - `Sensitive`: trips when pointer moves `> 5 px` from origin.
/// - `Standard`: trips when pointer moves `> 10 px` from origin.
/// - `Controller`: tracks a moving anchor allowing up to `25 px/s` of slow stick drift
///   (with `dt_ms` capped at `150 ms` per tick to prevent event-loop stall bypasses),
///   tripping if pointer pulls `> 16 px` ahead of the moving anchor OR exceeds the
///   hard `64 px` outer ceiling from `origin`.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchState {
    origin: CursorPos,
    anchor_x: f64,
    anchor_y: f64,
    mode: PointerMode,
    tripped: bool,
}

impl WatchState {
    pub fn new(origin: CursorPos, mode: PointerMode) -> Self {
        Self {
            origin,
            anchor_x: origin.x as f64,
            anchor_y: origin.y as f64,
            mode,
            tripped: false,
        }
    }

    pub fn reset(&mut self, origin: CursorPos) {
        self.origin = origin;
        self.anchor_x = origin.x as f64;
        self.anchor_y = origin.y as f64;
        self.tripped = false;
    }

    pub const fn origin(&self) -> CursorPos {
        self.origin
    }

    pub const fn anchor(&self) -> (f64, f64) {
        (self.anchor_x, self.anchor_y)
    }

    pub const fn mode(&self) -> PointerMode {
        self.mode
    }

    pub const fn tripped(&self) -> bool {
        self.tripped
    }

    /// Evaluates an observed cursor sample after `dt_ms` elapsed since the previous check.
    /// Returns `true` if human pointer takeover is detected (and latches `tripped`).
    pub fn check(&mut self, observed: CursorPos, dt_ms: u64) -> bool {
        if self.tripped {
            return true;
        }
        let thresholds = thresholds_for(self.mode);
        let dist_from_origin = self.origin.distance_to(observed);

        match self.mode {
            PointerMode::Sensitive | PointerMode::Standard => {
                if dist_from_origin > thresholds.watch_px {
                    self.tripped = true;
                    return true;
                }
                false
            }
            PointerMode::Controller => {
                if dist_from_origin > thresholds.outer_ceiling_px {
                    self.tripped = true;
                    return true;
                }

                let effective_dt_ms = dt_ms.min(thresholds.max_dt_ms);
                let drift_allowance =
                    thresholds.drift_px_per_sec * (effective_dt_ms as f64 / 1000.0);

                let dx = observed.x as f64 - self.anchor_x;
                let dy = observed.y as f64 - self.anchor_y;
                let dist_from_anchor = dx.hypot(dy);

                if dist_from_anchor > 0.0 && drift_allowance > 0.0 {
                    let step = drift_allowance.min(dist_from_anchor);
                    self.anchor_x += (dx / dist_from_anchor) * step;
                    self.anchor_y += (dy / dist_from_anchor) * step;
                }

                let remaining = (dist_from_anchor - drift_allowance).max(0.0);
                if remaining > thresholds.watch_px {
                    self.tripped = true;
                    return true;
                }
                false
            }
        }
    }
}
