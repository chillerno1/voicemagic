use thiserror::Error;

/// Errors produced by STT, Vision Planner, Decider, or endpoint probe adapters.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider '{0}' is disabled")]
    Disabled(&'static str),
    #[error("invalid provider configuration: {0}")]
    InvalidConfig(String),
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("provider returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("provider request timed out after {0}ms")]
    Timeout(u64),
    #[error("invalid provider response: {0}")]
    InvalidResponse(String),
    #[error("planned action batch failed validation: {0}")]
    Validation(#[from] vm_protocol::ValidationError),
}
