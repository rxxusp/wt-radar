//! Core collision detection engine, pure-Rust Git worktree discovery (`gix`),
//! native filesystem watcher + adaptive burst debouncer, Tree-sitter AST analyzer,
//! policy loader, and RSS resource guard for `wt-radar`.

pub mod ast;
pub mod detector;
pub mod engine;
pub mod error;
pub mod git;
pub mod policy;
pub mod resources;
pub mod watcher;

pub use wt_radar_proto as proto;

pub use ast::{AstAnalyzer, AstLanguage, CROSS_FILE_SYMBOL_SCOPE};
pub use detector::FourTierDetector;
pub use engine::{RadarEngine, ScanReport};
pub use error::{CoreError, Result};
pub use git::{
    compute_line_hunks, discover_repo_context, resolve_hooks_dir, scan_all_worktrees,
    HooksDirLocation, RepoContext,
};
pub use policy::{build_hasher, load_policy, resolve_salt, POLICY_FILE_NAME};
pub use resources::{current_rss_bytes, ResourceGuard, ResourceSnapshot};
pub use watcher::{AdaptiveDebouncer, DebouncedBatch, NativeFsWatcher};

/// Returns the version of the `wt-radar-core` crate.
pub fn crate_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
