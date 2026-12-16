use thiserror::Error;

pub type Result<T> = std::result::Result<T, AudioError>;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("failed spawning '{program}': {message}")]
    SpawnFailed { program: String, message: String },
    #[error("PipeWire unavailable: {0}")]
    PipeWireUnavailable(String),
    #[error("audio I/O error: {0}")]
    Io(#[from] std::io::Error),
}
