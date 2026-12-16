use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, HyprError>;

#[derive(Debug, Error)]
pub enum HyprError {
    #[error("missing environment variable: {0}")]
    MissingEnv(&'static str),
    #[error("Hyprland IPC socket error at {path}: {source}")]
    SocketIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Hyprland IPC timeout after {timeout_ms}ms for '{command}'")]
    IpcTimeout { command: String, timeout_ms: u64 },
    #[error("Hyprland IPC response error: {0}")]
    IpcResponse(String),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no focused monitor found")]
    NoFocusedMonitor,
    #[error("command '{program}' failed: {message}")]
    CommandFailed { program: String, message: String },
    #[error("image processing error: {0}")]
    Image(#[from] image::ImageError),
    #[error("invalid key chord '{chord}': {reason}")]
    InvalidChord { chord: String, reason: String },
    #[error("disallowed open target: '{0}'")]
    DisallowedOpenTarget(String),
    #[error("invalid workspace target: '{0}'")]
    InvalidWorkspace(String),
    #[error("invalid window address: '{0}'")]
    InvalidWindowAddress(String),
    #[error("invalid geometry or coordinates: {0}")]
    InvalidGeometry(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
