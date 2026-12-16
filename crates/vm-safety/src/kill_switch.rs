use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct KillSwitchInner {
    last_escape: Option<Instant>,
    reason: Option<String>,
}

/// Latched safety kill switch.
///
/// Trips automatically when two `Escape` presses occur within `1.0 s` or when
/// manually triggered via [`KillSwitch::trigger`]. Stays latched until
/// [`KillSwitch::reset`] is explicitly called.
#[derive(Debug, Default)]
pub struct KillSwitch {
    stopped: AtomicBool,
    inner: Mutex<KillSwitchInner>,
}

impl KillSwitch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an `Escape` press timestamp. Trips and latches the kill switch
    /// when two `Escape` events arrive within `1.0 s`, returning `true` when
    /// tripped (or already latched).
    pub fn record_escape(&self, now: Instant) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return true;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::Acquire) {
            return true;
        }
        if let Some(prev) = guard.last_escape
            && let Some(delta) = now.checked_duration_since(prev)
            && delta <= DOUBLE_ESCAPE_WINDOW
        {
            guard.last_escape = None;
            guard.reason = Some("double-escape kill switch".to_string());
            self.stopped.store(true, Ordering::Release);
            tracing::warn!("kill switch latched via double Escape");
            return true;
        }
        guard.last_escape = Some(now);
        false
    }

    /// Immediately latches the kill switch with the given reason.
    pub fn trigger(&self, reason: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !self.stopped.load(Ordering::Acquire) {
            let reason_str = reason.into();
            tracing::warn!(reason = %reason_str, "kill switch manually triggered");
            guard.reason = Some(reason_str);
            guard.last_escape = None;
            self.stopped.store(true, Ordering::Release);
        }
    }

    /// Returns `true` if the kill switch is currently latched.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Returns the latched stop reason, or `None` when armed/running.
    pub fn reason(&self) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reason.clone()
    }

    /// Clears the latched stop state and escape history.
    pub fn reset(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_escape = None;
        guard.reason = None;
        self.stopped.store(false, Ordering::Release);
    }
}
