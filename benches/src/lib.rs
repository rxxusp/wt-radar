//! 100k-file monorepo benchmark suite and budget enforcement harness for `wt-radar`.
//!
//! Benchmarks salted BLAKE3 path hashing throughput, compact 100,000-file metadata
//! indexing memory footprint (`< 30 MB RSS`), and 4-tier incremental collision
//! detection latency across 20 concurrent worktrees (`< 50 ms`).

pub mod dataset;
pub mod detector;
pub mod memory;
pub mod runner;

/// Returns the linked `wt-radar-core` crate version.
pub fn bench_target_version() -> &'static str {
    wt_radar_core::crate_version()
}
