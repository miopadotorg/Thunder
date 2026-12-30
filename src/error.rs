// src/error.rs — Structured error types across Thunder File Manager
use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, ThunderError>;

#[derive(Debug, Error)]
pub enum ThunderError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Permission denied: {0}")]
    PermissionDenied(PathBuf),

    #[error("Not found: {0}")]
    NotFound(PathBuf),

    #[error("Already exists: {0}")]
    AlreadyExists(PathBuf),

    #[error("{0}")]
    Op(String),

    #[error("Broken symlink: {0} -> {1}")]
    BrokenSymlink(PathBuf, String),

    #[error("Network/remote mount timed out after {timeout_ms}ms: {path}")]
    NetworkTimeout { path: PathBuf, timeout_ms: u64 },

    #[error("Archive error: {0}")]
    Archive(String),

    #[error("Archive path traversal blocked: {0}")]
    ArchiveTraversal(String),

    #[error("Invalid regex pattern: {0}")]
    Regex(#[from] regex::Error),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Shell quoting error: {0}")]
    ShellQuote(String),

    #[error("PTY error: {0}")]
    Pty(String),

    #[error("Thumbnail rejected: {0}")]
    Thumbnail(String),

    #[error("Operation cancelled")]
    Cancelled,
}

impl ThunderError {
    pub fn from_io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        let path = path.into();
        match source.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied(path),
            std::io::ErrorKind::NotFound => Self::NotFound(path),
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists(path),
            _ => Self::Io { path, source },
        }
    }
}
