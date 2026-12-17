use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const MAX_BATCH_STEPS: usize = 8;
pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u32 = 10_000;
pub const MAX_SCROLL_DELTA: i32 = 3_000;
pub const MAX_LABEL_CHARS: usize = 500;
pub const MAX_PRESS_CHARS: usize = 128;
pub const REPEAT_WINDOW_MS: u64 = 15_000;
pub const OVERLAY_DEFAULT_TTL_MS: u64 = 7_000;

pub const ALLOWLISTED_APPS: &[&str] = &[
    "browser",
    "chrome",
    "chromium",
    "terminal",
    "files",
    "notes",
    "calculator",
    "settings",
    "mail",
    "calendar",
    "music",
    "spotify",
    "slack",
    "discord",
    "editor",
];

pub const ALLOWLISTED_FOLDERS: &[&str] = &[
    "home",
    "desktop",
    "downloads",
    "documents",
    "pictures",
    "videos",
    "projects",
];

pub fn is_allowlisted_open_target(target: &str) -> bool {
    let norm = target.trim().to_ascii_lowercase();
    ALLOWLISTED_APPS.contains(&norm.as_str()) || ALLOWLISTED_FOLDERS.contains(&norm.as_str())
}

pub fn is_allowlisted_open_target_with_extras(
    target: &str,
    extra_apps: &BTreeMap<String, Vec<String>>,
) -> bool {
    if is_allowlisted_open_target(target) {
        return true;
    }
    let norm = target.trim().to_ascii_lowercase();
    extra_apps.keys().any(|k| k.trim().to_ascii_lowercase() == norm)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    #[default]
    Drive,
    Guide,
    DryRun,
}

impl std::fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Drive => write!(f, "drive"),
            Self::Guide => write!(f, "guide"),
            Self::DryRun => write!(f, "dry-run"),
        }
    }
}

impl std::str::FromStr for ExecutionMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "drive" => Ok(Self::Drive),
            "guide" => Ok(Self::Guide),
            "dry-run" | "dryrun" | "dry_run" => Ok(Self::DryRun),
            other => Err(format!("unknown execution mode: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PointerMode {
    #[default]
    Sensitive,
    Standard,
    Controller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DaemonState {
    #[default]
    Idle,
    Listening,
    Transcribing,
    Thinking,
    Confirming,
    Acting,
    Paused,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowOperation {
    Fullscreen,
    ToggleFloat,
    Close,
    FocusLast,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionStep {
    Move {
        x: f64,
        y: f64,
    },
    Click {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    DoubleClick {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    RightClick {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Scroll {
        dy: i32,
        #[serde(default)]
        dx: i32,
    },
    Press {
        keys: String,
    },
    Type {
        text: String,
    },
    Open {
        target: String,
    },
    Workspace {
        target: String,
    },
    WindowOp {
        op: WindowOperation,
    },
    Label {
        text: String,
        x: f64,
        y: f64,
    },
    Box {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        #[serde(default)]
        label: Option<String>,
    },
    Line {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    CopyRegion {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    Wait {
        ms: u32,
    },
}

impl ActionStep {
    pub fn is_overlay_only(&self) -> bool {
        matches!(self, Self::Label { .. } | Self::Box { .. } | Self::Line { .. })
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::Label { .. } | Self::Box { .. } | Self::Line { .. } | Self::Wait { .. }
        )
    }

    pub fn target_point(&self) -> Option<(f64, f64)> {
        match self {
            Self::Move { x, y } | Self::Label { x, y, .. } => Some((*x, *y)),
            Self::Click { x: Some(x), y: Some(y) }
            | Self::DoubleClick { x: Some(x), y: Some(y) }
            | Self::RightClick { x: Some(x), y: Some(y) } => Some((*x, *y)),
            Self::Drag { x1, y1, .. } => Some((*x1, *y1)),
            _ => None,
        }
    }

    pub fn short_description(&self) -> String {
        match self {
            Self::Move { x, y } => format!("move({x:.0}, {y:.0})"),
            Self::Click { x: Some(x), y: Some(y) } => format!("click({x:.0}, {y:.0})"),
            Self::Click { .. } => "click()".to_string(),
            Self::DoubleClick { x: Some(x), y: Some(y) } => format!("double_click({x:.0}, {y:.0})"),
            Self::DoubleClick { .. } => "double_click()".to_string(),
            Self::RightClick { x: Some(x), y: Some(y) } => format!("right_click({x:.0}, {y:.0})"),
            Self::RightClick { .. } => "right_click()".to_string(),
            Self::Drag { x1, y1, x2, y2 } => format!("drag({x1:.0},{y1:.0} -> {x2:.0},{y2:.0})"),
            Self::Scroll { dy, dx } => format!("scroll(dx={dx}, dy={dy})"),
            Self::Press { keys } => format!("press({keys})"),
            Self::Type { text } => format!("type({} chars)", text.chars().count()),
            Self::Open { target } => format!("open({target})"),
            Self::Workspace { target } => format!("workspace({target})"),
            Self::WindowOp { op } => format!("window_op({op:?})"),
            Self::Label { text, x, y } => format!("label(\"{text}\" @ {x:.0},{y:.0})"),
            Self::Box { x, y, w, h, .. } => format!("box({x:.0},{y:.0} {w:.0}x{h:.0})"),
            Self::Line { x1, y1, x2, y2 } => format!("line({x1:.0},{y1:.0} -> {x2:.0},{y2:.0})"),
            Self::CopyRegion { x, y, w, h } => format!("copy_region({x:.0},{y:.0} {w:.0}x{h:.0})"),
            Self::Wait { ms } => format!("wait({ms}ms)"),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum ValidationError {
    #[error("action batch cannot be empty")]
    EmptyBatch,
    #[error("action batch has {0} steps (max {MAX_BATCH_STEPS})")]
    TooManySteps(usize),
    #[error("step {index}: coordinate {field}={value} must be finite in [0, 1000]")]
    InvalidCoord { index: usize, field: &'static str, value: f64 },
    #[error("step {index}: click coordinates must either both be provided or both omitted")]
    PartialClickCoords { index: usize },
    #[error("step {index}: rectangle exceeds [0, 1000] bounds or has non-positive size")]
    InvalidRect { index: usize },
    #[error("step {index}: scroll delta ({dx}, {dy}) exceeds +/-{MAX_SCROLL_DELTA} or is zero")]
    InvalidScroll { index: usize, dx: i32, dy: i32 },
    #[error("step {index}: text/keys field is empty or exceeds length limit")]
    InvalidText { index: usize },
    #[error("step {index}: open target '{target}' is not in the allowlist")]
    DisallowedOpenTarget { index: usize, target: String },
    #[error("step {index}: workspace target '{target}' must be 1..=10, 'next', or 'prev'")]
    InvalidWorkspace { index: usize, target: String },
    #[error("step {index}: wait duration {ms}ms exceeds max {MAX_WAIT_MS}ms")]
    InvalidWait { index: usize, ms: u32 },
    #[error("step {index}: mutating action forbidden in pointing-only / guide mode")]
    MutatingActionForbidden { index: usize },
}

fn check_coord(index: usize, field: &'static str, value: f64) -> Result<(), ValidationError> {
    if !value.is_finite() || !(0.0..=1000.0).contains(&value) {
        return Err(ValidationError::InvalidCoord { index, field, value });
    }
    Ok(())
}

fn check_rect(index: usize, x: f64, y: f64, w: f64, h: f64) -> Result<(), ValidationError> {
    check_coord(index, "x", x)?;
    check_coord(index, "y", y)?;
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 || x + w > 1000.0 || y + h > 1000.0
    {
        return Err(ValidationError::InvalidRect { index });
    }
    Ok(())
}

pub fn validate_batch(
    steps: &[ActionStep],
    mode: ExecutionMode,
    pointing_only: bool,
) -> Result<(), ValidationError> {
    validate_batch_with_apps(steps, mode, pointing_only, &BTreeMap::new())
}

pub fn validate_batch_with_apps(
    steps: &[ActionStep],
    mode: ExecutionMode,
    pointing_only: bool,
    extra_apps: &BTreeMap<String, Vec<String>>,
) -> Result<(), ValidationError> {
    if steps.is_empty() {
        return Err(ValidationError::EmptyBatch);
    }
    if steps.len() > MAX_BATCH_STEPS {
        return Err(ValidationError::TooManySteps(steps.len()));
    }
    let forbid_mutating = pointing_only || mode == ExecutionMode::Guide;

    for (index, step) in steps.iter().enumerate() {
        if forbid_mutating && step.is_mutating() {
            return Err(ValidationError::MutatingActionForbidden { index });
        }
        match step {
            ActionStep::Move { x, y } => {
                check_coord(index, "x", *x)?;
                check_coord(index, "y", *y)?;
            }
            ActionStep::Click { x, y }
            | ActionStep::DoubleClick { x, y }
            | ActionStep::RightClick { x, y } => match (x, y) {
                (Some(xv), Some(yv)) => {
                    check_coord(index, "x", *xv)?;
                    check_coord(index, "y", *yv)?;
                }
                (None, None) => {}
                _ => return Err(ValidationError::PartialClickCoords { index }),
            },
            ActionStep::Drag { x1, y1, x2, y2 } => {
                check_coord(index, "x1", *x1)?;
                check_coord(index, "y1", *y1)?;
                check_coord(index, "x2", *x2)?;
                check_coord(index, "y2", *y2)?;
            }
            ActionStep::Scroll { dy, dx } => {
                if (*dy == 0 && *dx == 0)
                    || dy.saturating_abs() > MAX_SCROLL_DELTA
                    || dx.saturating_abs() > MAX_SCROLL_DELTA
                {
                    return Err(ValidationError::InvalidScroll { index, dx: *dx, dy: *dy });
                }
            }
            ActionStep::Press { keys } => {
                let trimmed = keys.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_PRESS_CHARS {
                    return Err(ValidationError::InvalidText { index });
                }
            }
            ActionStep::Type { text } => {
                if text.is_empty() || text.chars().count() > MAX_TYPE_CHARS {
                    return Err(ValidationError::InvalidText { index });
                }
            }
            ActionStep::Open { target } => {
                if !is_allowlisted_open_target_with_extras(target, extra_apps) {
                    return Err(ValidationError::DisallowedOpenTarget {
                        index,
                        target: target.clone(),
                    });
                }
            }
            ActionStep::Workspace { target } => {
                let t = target.trim().to_ascii_lowercase();
                let valid_num = t.parse::<u8>().map(|n| (1..=10).contains(&n)).unwrap_or(false);
                if !valid_num && !matches!(t.as_str(), "next" | "prev" | "previous") {
                    return Err(ValidationError::InvalidWorkspace {
                        index,
                        target: target.clone(),
                    });
                }
            }
            ActionStep::WindowOp { .. } => {}
            ActionStep::Label { text, x, y } => {
                check_coord(index, "x", *x)?;
                check_coord(index, "y", *y)?;
                if text.trim().is_empty() || text.chars().count() > MAX_LABEL_CHARS {
                    return Err(ValidationError::InvalidText { index });
                }
            }
            ActionStep::Box { x, y, w, h, label } => {
                check_rect(index, *x, *y, *w, *h)?;
                if let Some(l) = label
                    && l.chars().count() > MAX_LABEL_CHARS
                {
                    return Err(ValidationError::InvalidText { index });
                }
            }
            ActionStep::Line { x1, y1, x2, y2 } => {
                check_coord(index, "x1", *x1)?;
                check_coord(index, "y1", *y1)?;
                check_coord(index, "x2", *x2)?;
                check_coord(index, "y2", *y2)?;
            }
            ActionStep::CopyRegion { x, y, w, h } => {
                check_rect(index, *x, *y, *w, *h)?;
            }
            ActionStep::Wait { ms } => {
                if *ms > MAX_WAIT_MS {
                    return Err(ValidationError::InvalidWait { index, ms: *ms });
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OverlayMarkSpec {
    Label { text: String, x: f64, y: f64 },
    Box { x: f64, y: f64, w: f64, h: f64, label: Option<String> },
    Line { x1: f64, y1: f64, x2: f64, y2: f64 },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SixClocks {
    pub obs_ms: u64,
    pub net_ms: u64,
    pub inf_ms: u64,
    pub disp_ms: u64,
    pub app_ms: u64,
    pub fb_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Subscribe {
        client: String,
    },
    ToggleBar,
    SubmitPrompt {
        text: String,
        #[serde(default)]
        pointing_only: Option<bool>,
    },
    PttStart,
    PttStop,
    Stop {
        #[serde(default)]
        reason: Option<String>,
    },
    SetMode {
        mode: ExecutionMode,
    },
    SetAutopilot {
        enabled: bool,
    },
    ConfirmReply {
        id: String,
        approved: bool,
    },
    GetStatus,
    Observe,
    Act {
        steps: Vec<ActionStep>,
        #[serde(default)]
        pointing_only: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    Status {
        state: DaemonState,
        mode: ExecutionMode,
        epoch: u64,
        bar_visible: bool,
        #[serde(default)]
        autopilot: bool,
        detail: Option<String>,
        last_transcript: Option<String>,
        last_answer: Option<String>,
    },
    BarVisibility {
        visible: bool,
        parked: bool,
    },
    AudioLevel {
        rms: f32,
        speaking: bool,
    },
    Transcript {
        text: String,
        source: String,
        latency_ms: u64,
    },
    OverlayMark {
        mark: OverlayMarkSpec,
        ttl_ms: u64,
    },
    OverlayClear,
    ConfirmRequest {
        id: String,
        summary: String,
        reason: String,
        risk_score: f32,
        countdown_s: u32,
        steps: Vec<ActionStep>,
    },
    ConfirmResolved {
        id: String,
        approved: bool,
        reason: String,
    },
    TurnFinished {
        epoch: u64,
        answer: Option<String>,
        steps_executed: usize,
        via: String,
        clocks: SixClocks,
    },
    Response {
        ok: bool,
        data: serde_json::Value,
        error: Option<String>,
    },
    Error {
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Generic, stack-agnostic provider & runtime configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SttProviderKind {
    #[default]
    OpenaiCompat,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub kind: SttProviderKind,
    pub base_url: String,
    pub endpoint_path: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub language: Option<String>,
    pub timeout_ms: u64,
    pub extra_headers: BTreeMap<String, String>,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            kind: SttProviderKind::OpenaiCompat,
            base_url: "http://127.0.0.1:8178".to_string(),
            endpoint_path: "/v1/audio/transcriptions".to_string(),
            model: "whisper-1".to_string(),
            api_key_env: None,
            language: None,
            timeout_ms: 30_000,
            extra_headers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VisionProviderKind {
    #[default]
    OpenaiCompat,
    Swooplet,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    pub kind: VisionProviderKind,
    pub base_url: String,
    pub endpoint_path: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub temperature: f32,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub max_rounds: usize,
    pub max_image_edge: u32,
    pub jpeg_quality: u8,
    /// Optional OpenAI-compatible `reasoning_effort` hint (e.g. `"none"`, `"low"`, `"medium"`, `"high"`).
    pub reasoning_effort: Option<String>,
    /// For `kind = "swooplet"`: run a second 30%×30% close-up crop pass to refine click/point coordinates.
    #[serde(default = "default_true")]
    pub swooplet_close_up: bool,
    pub extra_headers: BTreeMap<String, String>,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            kind: VisionProviderKind::OpenaiCompat,
            base_url: "http://127.0.0.1:8080".to_string(),
            endpoint_path: "/v1/chat/completions".to_string(),
            model: "default".to_string(),
            api_key_env: None,
            temperature: 0.0,
            max_tokens: 1024,
            timeout_ms: 60_000,
            max_rounds: 12,
            max_image_edge: 2560,
            jpeg_quality: 88,
            reasoning_effort: None,
            swooplet_close_up: true,
            extra_headers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DeciderProviderKind {
    #[default]
    Local,
    Systemone,
    OpenaiDecisions,
    ChatCompletions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeciderConfig {
    pub kind: DeciderProviderKind,
    pub base_url: Option<String>,
    pub endpoint_path: Option<String>,
    pub model: Option<String>,
    pub escalation_model: Option<String>,
    pub api_key_env: Option<String>,
    pub risk_threshold: f32,
    pub timeout_ms: u64,
    pub extra_headers: BTreeMap<String, String>,
}

impl Default for DeciderConfig {
    fn default() -> Self {
        Self {
            kind: DeciderProviderKind::Local,
            base_url: None,
            endpoint_path: None,
            model: None,
            escalation_model: None,
            api_key_env: None,
            risk_threshold: 0.6,
            timeout_ms: 2_500,
            extra_headers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub confirmations: bool,
    pub confirm_countdown_s: u32,
    pub fail_closed_on_risk_error: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            confirmations: true,
            confirm_countdown_s: 10,
            fail_closed_on_risk_error: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Automatically finalize and act once speech pauses for `silence_ms` (no manual Send click).
    pub auto_send_on_silence: bool,
    /// Enable continuous hands-free Autopilot listening when the daemon boots.
    pub autopilot: bool,
    /// Quiet duration (ms) after speech before automatically finalizing an utterance.
    pub silence_ms: u64,
    /// Continuous speech onset duration (ms) needed to begin an utterance.
    pub onset_ms: u64,
    /// Minimum total voiced duration (ms) required before auto-sending (filters clicks/coughs).
    pub min_speech_ms: u64,
    /// Timeout (ms) to disarm single-shot listening if no speech begins (0 disables timeout).
    pub no_speech_timeout_ms: u64,
    /// Base PCM16 RMS amplitude threshold (0..32768); combined with adaptive noise-floor tracking.
    pub vad_threshold: f32,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            auto_send_on_silence: true,
            autopilot: false,
            silence_ms: 900,
            onset_ms: 80,
            min_speech_ms: 260,
            no_speech_timeout_ms: 7_000,
            vad_threshold: 380.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mode: ExecutionMode,
    pub pointer_mode: PointerMode,
    /// Temporarily hide the floating bar during screen capture / actuation (false avoids visual flicker).
    pub park_bar_during_capture: bool,
    pub voice: VoiceConfig,
    pub stt: SttConfig,
    pub vision: VisionConfig,
    pub decider: DeciderConfig,
    pub safety: SafetyConfig,
    /// Optional user overrides or additions for `open` action targets: target_name -> [bin, args...].
    pub apps: BTreeMap<String, Vec<String>>,
    /// Optional custom exact-phrase voice/text shortcuts mapped directly to ActionStep lists.
    pub shortcuts: BTreeMap<String, Vec<ActionStep>>,
    pub socket_path: Option<PathBuf>,
    pub runs_dir: Option<PathBuf>,
}

impl Config {
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("voicemagic")
            .join("config.toml")
    }

    pub fn resolved_socket_path(&self) -> PathBuf {
        if let Some(ref p) = self.socket_path {
            return p.clone();
        }
        if let Ok(p) = std::env::var("VOICEMAGIC_SOCKET")
            && !p.trim().is_empty()
        {
            return PathBuf::from(p);
        }
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("voicemagic").join("control.sock");
        }
        PathBuf::from("/tmp/voicemagic-control.sock")
    }

    pub fn resolved_runs_dir(&self) -> PathBuf {
        if let Some(ref p) = self.runs_dir {
            return p.clone();
        }
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("voicemagic")
            .join("runs")
    }

    pub fn load() -> Result<Self, ConfigError> {
        let path = std::env::var("VOICEMAGIC_CONFIG")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_config_path);
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let mut cfg = if path.exists() {
            let raw = std::fs::read_to_string(path)?;
            toml::from_str::<Config>(&raw)?
        } else {
            Config::default()
        };

        if let Ok(v) = std::env::var("VOICEMAGIC_MODE")
            && let Ok(mode) = v.parse()
        {
            cfg.mode = mode;
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_VISION_KIND") {
            match v.trim().to_ascii_lowercase().as_str() {
                "openai-compat" | "openai_compat" => cfg.vision.kind = VisionProviderKind::OpenaiCompat,
                "swooplet" => cfg.vision.kind = VisionProviderKind::Swooplet,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_VISION_URL")
            && !v.trim().is_empty()
        {
            cfg.vision.base_url = v;
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_VISION_MODEL")
            && !v.trim().is_empty()
        {
            cfg.vision.model = v;
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_VISION_REASONING_EFFORT")
            && !v.trim().is_empty()
        {
            cfg.vision.reasoning_effort = Some(v);
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_STT_URL")
            && !v.trim().is_empty()
        {
            cfg.stt.base_url = v;
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_STT_MODEL")
            && !v.trim().is_empty()
        {
            cfg.stt.model = v;
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_DECIDER_URL")
            && !v.trim().is_empty()
        {
            cfg.decider.base_url = Some(v);
        }
        if let Ok(v) = std::env::var("VOICEMAGIC_DECIDER_MODEL")
            && !v.trim().is_empty()
        {
            cfg.decider.model = Some(v);
        }

        if cfg.stt.kind != SttProviderKind::None {
            validate_base_url(&cfg.stt.base_url)?;
        }
        validate_base_url(&cfg.vision.base_url)?;
        if let Some(ref url) = cfg.decider.base_url {
            validate_base_url(url)?;
        }

        // Validate any user-defined shortcuts up front so malformed configs fail cleanly.
        for (phrase, steps) in &cfg.shortcuts {
            if phrase.trim().is_empty() {
                return Err(ConfigError::InvalidShortcut("shortcut phrase cannot be empty".into()));
            }
            validate_batch_with_apps(steps, ExecutionMode::Drive, false, &cfg.apps)
                .map_err(|e| ConfigError::InvalidShortcut(format!("shortcut '{phrase}': {e}")))?;
        }

        Ok(cfg)
    }

    pub fn resolve_api_key(env_name: Option<&str>) -> Option<String> {
        let key_var = env_name?.trim();
        if key_var.is_empty() {
            return None;
        }
        std::env::var(key_var).ok().filter(|v| !v.trim().is_empty())
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed reading config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed parsing config toml: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid URL '{0}': must be http(s):// without embedded credentials")]
    InvalidUrl(String),
    #[error("invalid custom shortcut in config: {0}")]
    InvalidShortcut(String),
}

pub fn validate_base_url(url: &str) -> Result<(), ConfigError> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| ConfigError::InvalidUrl(url.to_string()))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(ConfigError::InvalidUrl(url.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_closed_batch_and_rejects_oob() {
        let ok = vec![
            ActionStep::Click { x: Some(500.0), y: Some(250.0) },
            ActionStep::Type { text: "hello".into() },
        ];
        assert!(validate_batch(&ok, ExecutionMode::Drive, false).is_ok());

        let oob = vec![ActionStep::Move { x: 1001.0, y: 10.0 }];
        assert!(matches!(
            validate_batch(&oob, ExecutionMode::Drive, false),
            Err(ValidationError::InvalidCoord { .. })
        ));
    }

    #[test]
    fn pointing_and_guide_forbid_mutating_actions() {
        let click = vec![ActionStep::Click { x: Some(100.0), y: Some(100.0) }];
        assert!(matches!(
            validate_batch(&click, ExecutionMode::Drive, true),
            Err(ValidationError::MutatingActionForbidden { index: 0 })
        ));
        assert!(matches!(
            validate_batch(&click, ExecutionMode::Guide, false),
            Err(ValidationError::MutatingActionForbidden { index: 0 })
        ));

        let label = vec![ActionStep::Label { text: "Save".into(), x: 100.0, y: 200.0 }];
        assert!(validate_batch(&label, ExecutionMode::Guide, true).is_ok());
    }

    #[test]
    fn open_target_enforces_allowlist_plus_user_apps() {
        assert!(validate_batch(
            &[ActionStep::Open { target: "browser".into() }],
            ExecutionMode::Drive,
            false
        )
        .is_ok());
        assert!(matches!(
            validate_batch(
                &[ActionStep::Open { target: "/bin/sh".into() }],
                ExecutionMode::Drive,
                false
            ),
            Err(ValidationError::DisallowedOpenTarget { .. })
        ));

        let mut custom = BTreeMap::new();
        custom.insert("obsidian".to_string(), vec!["obsidian".to_string()]);
        assert!(validate_batch_with_apps(
            &[ActionStep::Open { target: "obsidian".into() }],
            ExecutionMode::Drive,
            false,
            &custom,
        )
        .is_ok());
    }

    #[test]
    fn rejects_embedded_url_credentials() {
        assert!(validate_base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_base_url("https://openrouter.ai/api").is_ok());
        assert!(validate_base_url("http://user:pass@example.com:8081").is_err());
        assert!(validate_base_url("ftp://127.0.0.1:8081").is_err());
    }

    #[test]
    fn parses_generic_and_custom_stack_toml_config() {
        let raw = r#"
mode = "drive"
pointer_mode = "standard"

[stt]
kind = "openai-compat"
base_url = "http://127.0.0.1:8081"
model = "custom-stt"

[vision]
base_url = "https://openrouter.ai/api"
model = "google/gemini-2.5-flash"
api_key_env = "OPENROUTER_API_KEY"
extra_headers = { "X-Title" = "VoiceMagic" }

[decider]
kind = "systemone"
base_url = "http://127.0.0.1:8081"
model = "fast-decider"
escalation_model = "strong-decider"
risk_threshold = 0.65

[apps]
obsidian = ["obsidian"]

[shortcuts]
"open obsidian" = [{ action = "open", target = "obsidian" }]
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.decider.kind, DeciderProviderKind::Systemone);
        assert_eq!(cfg.vision.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
        assert!(cfg.apps.contains_key("obsidian"));
        assert_eq!(cfg.shortcuts["open obsidian"].len(), 1);
    }

    #[test]
    fn wire_messages_roundtrip_json() {
        let msg = ClientMessage::SubmitPrompt {
            text: "point to save".into(),
            pointing_only: Some(true),
        };
        let raw = serde_json::to_string(&msg).unwrap();
        let back: ClientMessage = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg, back);
    }
}
