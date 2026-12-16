use crate::normalize::{canonicalize_chord, normalize_for_deny};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use std::time::Duration;
use thiserror::Error;
use vm_protocol::{ActionStep, Config, SafetyConfig, WindowOperation};
use vm_providers::DeciderBackend;

/// Errors returned when enforcing safety verdicts or kill-switch state.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SafetyError {
    #[error("action denied by safety gate: {0}")]
    Denied(String),
    #[error("kill switch engaged: {0}")]
    KillSwitchEngaged(String),
}

/// 3-stage safety verdict ordered strictly: `Deny` > `Confirm` > `Allow`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Confirm { reason: String, risk_score: f32 },
    Deny { reason: String },
}

impl Verdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn requires_confirmation(&self) -> bool {
        matches!(self, Self::Confirm { .. })
    }

    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Deny { .. })
    }

    pub fn severity(&self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Confirm { .. } => 1,
            Self::Deny { .. } => 2,
        }
    }

    pub fn check_not_denied(&self) -> Result<(), SafetyError> {
        match self {
            Self::Deny { reason } => Err(SafetyError::Denied(reason.clone())),
            _ => Ok(()),
        }
    }
}

/// Host-enforced 3-stage safety gate.
///
/// - **Stage 1 (Hard deny):** Never bypassable; blocks destructive shell/system
///   `Type` payloads (after `normalize_for_deny`) and dangerous `Press` chords.
/// - **Stage 2 (Always confirm):** When `confirmations == true`, requires user
///   confirmation for delete chords, `WindowOp::Close`, and newlines in `Type`.
/// - **Stage 3 (Model risk check):** Queries `DeciderBackend::assess_risk` for
///   remaining mutating actions, failing closed to `Confirm` on error/timeout
///   when `fail_closed_on_risk_error == true`.
#[derive(Debug, Clone)]
pub struct SafetyGate {
    confirmations: bool,
    confirm_countdown_s: u32,
    fail_closed_on_risk_error: bool,
    risk_threshold: f32,
    risk_timeout_ms: u64,
}

impl SafetyGate {
    pub fn new(cfg: &SafetyConfig, risk_threshold: f32, risk_timeout_ms: u64) -> Self {
        Self {
            confirmations: cfg.confirmations,
            confirm_countdown_s: cfg.confirm_countdown_s,
            fail_closed_on_risk_error: cfg.fail_closed_on_risk_error,
            risk_threshold: risk_threshold.clamp(0.0, 1.0),
            risk_timeout_ms: risk_timeout_ms.max(1),
        }
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self::new(&cfg.safety, cfg.decider.risk_threshold, cfg.decider.timeout_ms)
    }

    pub fn confirmations(&self) -> bool {
        self.confirmations
    }

    pub fn confirm_countdown_s(&self) -> u32 {
        self.confirm_countdown_s
    }

    pub fn fail_closed_on_risk_error(&self) -> bool {
        self.fail_closed_on_risk_error
    }

    pub fn risk_threshold(&self) -> f32 {
        self.risk_threshold
    }

    pub fn risk_timeout_ms(&self) -> u64 {
        self.risk_timeout_ms
    }

    /// Evaluates a full action batch across all 3 stages and returns the
    /// strictest verdict (`Deny` > `Confirm` > `Allow`).
    pub async fn assess_batch(
        &self,
        steps: &[ActionStep],
        context: &str,
        decider: Option<&dyn DeciderBackend>,
    ) -> Verdict {
        // Stage 1: Hard deny across ALL steps first (never bypassable).
        for step in steps {
            if let Some(reason) = check_stage1_hard_deny(step) {
                tracing::warn!(reason = %reason, step = %step.short_description(), "safety stage 1 denied action");
                return Verdict::Deny { reason };
            }
        }

        if !self.confirmations {
            return Verdict::Allow;
        }

        // Stage 2: Always confirm destructive chords, window close, and embedded newlines.
        for step in steps {
            if let Some(reason) = check_stage2_always_confirm(step) {
                tracing::debug!(reason = %reason, step = %step.short_description(), "safety stage 2 requires confirmation");
                return Verdict::Confirm {
                    reason,
                    risk_score: 0.9,
                };
            }
        }

        // Stage 3: Model risk check for remaining mutating steps.
        let risky_steps: Vec<&ActionStep> = steps
            .iter()
            .filter(|s| needs_stage3_risk_check(s))
            .collect();

        if risky_steps.is_empty() {
            return Verdict::Allow;
        }

        let Some(decider) = decider else {
            return Verdict::Allow;
        };

        let state = format_risk_state(context, &risky_steps);
        let timeout_dur = Duration::from_millis(self.risk_timeout_ms);

        match tokio::time::timeout(timeout_dur, decider.assess_risk(&state, self.risk_timeout_ms))
            .await
        {
            Ok(Ok(score)) if score.is_finite() => {
                let score = score.clamp(0.0, 1.0);
                if score >= self.risk_threshold {
                    Verdict::Confirm {
                        reason: format!(
                            "risk score {score:.2} >= threshold {:.2}",
                            self.risk_threshold
                        ),
                        risk_score: score,
                    }
                } else {
                    Verdict::Allow
                }
            }
            Ok(Ok(_non_finite)) => self.fail_closed_verdict("non-finite risk score"),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, decider = %decider.label(), "decider risk check failed");
                self.fail_closed_verdict("decider error")
            }
            Err(_elapsed) => {
                tracing::warn!(timeout_ms = self.risk_timeout_ms, decider = %decider.label(), "decider risk check timed out");
                self.fail_closed_verdict("timeout")
            }
        }
    }

    fn fail_closed_verdict(&self, _detail: &str) -> Verdict {
        if self.fail_closed_on_risk_error {
            Verdict::Confirm {
                reason: "risk check unavailable (fail-closed)".to_string(),
                risk_score: 1.0,
            }
        } else {
            Verdict::Allow
        }
    }
}

struct DenyPattern {
    regex: Regex,
    label: &'static str,
}

fn deny_patterns() -> &'static [DenyPattern] {
    static PATTERNS: OnceLock<Vec<DenyPattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let specs: &[(&str, &str)] = &[
            (
                r"\brm\s+(?:-[a-z]*r[a-z]*f[a-z]*|-[a-z]*f[a-z]*r[a-z]*|-[a-z]*r[a-z]*\s+-[a-z]*f[a-z]*|-[a-z]*f[a-z]*\s+-[a-z]*r[a-z]*|--recursive\s+--force|--force\s+--recursive)\b",
                "destructive recursive force delete (rm -rf)",
            ),
            (r"\bsudo\b", "privileged command execution (sudo)"),
            (r"\bmkfs(?:\.[a-z0-9_+-]+)?\b", "filesystem format command (mkfs)"),
            (r"\bdd\s+if=", "raw disk/block write command (dd if=)"),
            (r":\s*\(\s*\)\s*\{", "shell fork bomb pattern"),
            (
                r"\b(?:curl|wget)\b.*\|\s*(?:/\S*/)?(?:env\s+)?(?:sudo\s+)?(?:ba|z|da|k)?sh\b",
                "piped remote script execution (curl/wget | sh)",
            ),
            (
                r"\bchmod\s+(?:-[a-z]*r[a-z]*|--recursive)\s+0*777\s+/",
                "recursive world-writable root chmod (chmod -R 777 /)",
            ),
            (
                r"\bhyprctl\s+dispatch\s+exit\b",
                "compositor session exit (hyprctl dispatch exit)",
            ),
            (
                r"\bsystemctl\s+(?:poweroff|reboot|halt)\b",
                "system power/reboot command (systemctl)",
            ),
            (r"\bshutdown\b", "system shutdown command"),
        ];

        specs
            .iter()
            .map(|(pat, label)| DenyPattern {
                regex: Regex::new(pat).expect("valid static deny regex"),
                label,
            })
            .collect()
    })
}

fn check_stage1_hard_deny(step: &ActionStep) -> Option<String> {
    match step {
        ActionStep::Type { text } => {
            let norm = normalize_for_deny(text);
            for pat in deny_patterns() {
                if pat.regex.is_match(&norm) {
                    return Some(format!("blocked dangerous typed text: {}", pat.label));
                }
            }
            None
        }
        ActionStep::Press { keys } => {
            let canon = canonicalize_chord(keys);
            match canon.as_str() {
                "alt+ctrl+delete" => Some("blocked dangerous key chord: ctrl+alt+delete".to_string()),
                "shift+super+e" => Some("blocked dangerous key chord: super+shift+e".to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn check_stage2_always_confirm(step: &ActionStep) -> Option<String> {
    match step {
        ActionStep::Press { keys } => {
            let canon = canonicalize_chord(keys);
            match canon.as_str() {
                "ctrl+delete" => Some("destructive key chord requires confirmation: ctrl+delete".to_string()),
                "shift+delete" => Some("destructive key chord requires confirmation: shift+delete".to_string()),
                "ctrl+shift+delete" => {
                    Some("destructive key chord requires confirmation: ctrl+shift+delete".to_string())
                }
                "super+delete" => Some("destructive key chord requires confirmation: super+delete".to_string()),
                "alt+f4" => Some("window close chord requires confirmation: alt+f4".to_string()),
                _ => None,
            }
        }
        ActionStep::WindowOp {
            op: WindowOperation::Close,
        } => Some("closing window requires confirmation".to_string()),
        ActionStep::Type { text } if text.contains('\n') || text.contains('\r') => {
            Some("typed text containing newline requires confirmation".to_string())
        }
        _ => None,
    }
}

fn needs_stage3_risk_check(step: &ActionStep) -> bool {
    match step {
        ActionStep::Scroll { .. }
        | ActionStep::Move { .. }
        | ActionStep::Wait { .. }
        | ActionStep::Label { .. }
        | ActionStep::Box { .. }
        | ActionStep::Line { .. }
        | ActionStep::Workspace { .. } => false,
        ActionStep::Press { keys } => {
            let canon = canonicalize_chord(keys);
            !matches!(
                canon.as_str(),
                "ctrl+c"
                    | "ctrl+f"
                    | "ctrl+t"
                    | "ctrl+l"
                    | "ctrl+tab"
                    | "ctrl+shift+tab"
                    | "ctrl+plus"
                    | "ctrl+equal"
                    | "ctrl+minus"
                    | "ctrl+0"
                    | "alt+left"
                    | "alt+right"
                    | "escape"
                    | "up"
                    | "down"
                    | "left"
                    | "right"
                    | "prior"
                    | "next"
                    | "home"
                    | "end"
            )
        }
        ActionStep::Click { .. }
        | ActionStep::DoubleClick { .. }
        | ActionStep::RightClick { .. }
        | ActionStep::Drag { .. }
        | ActionStep::Type { .. }
        | ActionStep::Open { .. }
        | ActionStep::WindowOp { .. }
        | ActionStep::CopyRegion { .. } => true,
    }
}

fn format_risk_state(context: &str, steps: &[&ActionStep]) -> String {
    let mut parts = Vec::with_capacity(steps.len());
    for step in steps {
        let desc = match step {
            ActionStep::Type { text } => format!("type({text:?})"),
            other => other.short_description(),
        };
        parts.push(desc);
    }
    if context.trim().is_empty() {
        format!("actions: {}", parts.join("; "))
    } else {
        format!("context: {} | actions: {}", context.trim(), parts.join("; "))
    }
}
