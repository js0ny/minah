use thiserror::Error;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("provider not found: {0}")]
    ProviderNotFound(String),

    #[error("provider unavailable: {0}")]
    Unavailable(String),

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("timed out waiting for {0}")]
    Timeout(String),

    #[error("session closed")]
    Closed,

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
