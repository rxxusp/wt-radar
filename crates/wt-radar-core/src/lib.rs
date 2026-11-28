//! Core collision detection engine for `wt-radar`.
//!
//! This stub crate is owned by the core engine track.

pub use wt_radar_proto as proto;

/// Placeholder version helper so downstream tracks can verify workspace linkage.
pub fn crate_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
