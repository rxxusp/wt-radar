//! Core engine error definitions.

use std::path::PathBuf;

use thiserror::Error;
use wt_radar_proto::{PolicyError, WatchError};

/// Result alias for `wt-radar-core` operations.
pub type Result<T> = std::result::Result<T, CoreError>;

/// Errors returned by the `wt-radar-core` engine.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("git repository error: {0}")]
    Git(String),

    #[error("path is not inside a git worktree: {0}")]
    NotInWorktree(PathBuf),

    #[error("policy error: {0}")]
    Policy(#[from] PolicyError),

    #[error("filesystem watcher error: {0}")]
    Watch(#[from] WatchError),

    #[error("AST analysis error: {0}")]
    Ast(String),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl CoreError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
