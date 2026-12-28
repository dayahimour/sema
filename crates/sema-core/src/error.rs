use thiserror::Error;

/// Canonical result alias for Sema library crates.
pub type Result<T> = std::result::Result<T, SemaError>;

/// Structured error type shared across Sema library crates.
#[derive(Debug, Error)]
pub enum SemaError {
    /// Invalid or unsafe workspace path or glob pattern.
    #[error("invalid path or pattern '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    /// Requested entity (workspace, agent, lease, handoff) does not exist.
    #[error("{entity} not found: {id}")]
    NotFound { entity: &'static str, id: String },

    /// Configuration parsing or validation error.
    #[error("configuration error: {0}")]
    Config(String),

    /// SQLite or persistence layer failure.
    #[error("storage error: {0}")]
    Storage(String),

    /// Local Unix socket / IPC transport failure.
    #[error("ipc error: {0}")]
    Ipc(String),

    /// Protocol framing or JSON-RPC violation.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// Filesystem or OS I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization/deserialization error.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl SemaError {
    /// Machine-readable error code for IPC and MCP error responses.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidPath { .. } => "INVALID_PATH",
            Self::NotFound { .. } => "NOT_FOUND",
            Self::Config(_) => "CONFIG_ERROR",
            Self::Storage(_) => "STORAGE_ERROR",
            Self::Ipc(_) => "IPC_ERROR",
            Self::Protocol(_) => "PROTOCOL_ERROR",
            Self::Io(_) => "IO_ERROR",
            Self::Serialization(_) => "SERIALIZATION_ERROR",
        }
    }
}
