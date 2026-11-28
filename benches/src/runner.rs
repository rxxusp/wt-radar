//! End-to-end 100k-file benchmark runner, budget verification, and Markdown/JSON report output.

use std::hint::black_box;
use std::time::Instant;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use wt_radar_proto::domain::SaltedHasher;
use wt_radar_proto::policy::PolicyConfig;

use crate::dataset::{write_synthetic_path, MonorepoIndex, WorktreeScenario};
use crate::detector::{default_engine_hook, BenchmarkEngineHook};
use crate::memory::{current_memory_snapshot, MemorySnapshot};

/// Benchmark configuration options.
#[derive(Debug, Clone)]
pub struct BenchmarkConfig {
    pub files: usize,
    pub worktrees: usize,
    pub changes_per_worktree: usize,
    pub iterations: usize,
    pub max_latency_ms: f64,
    pub max_rss_mb: f64,
    pub assert_budgets: bool,
    pub salt: String,
}

impl Default for BenchmarkConfig {
    fn default() -> Self {
        Self {
            files: 100_000,
            worktrees: 20,
            changes_per_worktree: 16,
            iterations: 200,
            max_latency_ms: 50.0,
            max_rss_mb: 30.0,
            assert_budgets: false,
            salt: "wt-radar-v1-bench-salt".to_string(),
        }
    }
}

/// Latency distribution statistics in milliseconds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyStats {
    pub iterations: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

/// Complete structured benchmark report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub engine: String,
    pub os: String,
    pub arch: String,
    pub file_count: usize,
    pub critical_assets_indexed: usize,
    pub worktree_count: usize,
    pub collisions_detected: usize,
    pub index_build_ms: f64,
    pub index_heap_mb: f64,
    pub blake3_raw_paths_per_sec: f64,
    pub blake3_hex_total_ms: f64,
    pub blake3_hex_paths_per_sec: f64,
    pub incremental_collision: LatencyStats,
    pub memory: MemorySnapshot,
    pub live_rss_mb: f64,
    pub peak_rss_mb: f64,
    pub budget_max_latency_ms: f64,
    pub budget_max_rss_mb: f64,
    pub latency_budget_passed: bool,
    pub rss_budget_passed: bool,
    pub all_budgets_passed: bool,
}

impl BenchmarkReport {
    /// Render a clean, README-ready Markdown summary table.
    pub fn to_markdown(&self) -> String {
        let lat_status = if self.latency_budget_passed {
            "PASS"
        } else {
            "FAIL"
        };
        let rss_status = if self.rss_budget_passed {
            "PASS"
        } else {
            "FAIL"
        };

        format!(
            "### wt-radar 100k-File Monorepo Benchmark Results\n\
             \n\
             - **Engine:** `{engine}` (`{os}/{arch}`)\n\
             - **Dataset:** `{files}` indexed files (`{critical}` critical assets), `{worktrees}` concurrent peer worktrees, `{collisions}` collisions detected (Tiers 1-4)\n\
             \n\
             | Metric | Measured | Budget | Status |\n\
             | :--- | ---: | ---: | :---: |\n\
             | 100k-File Monorepo Index Build | `{index_ms:.2} ms` | — | INFO |\n\
             | Compact Path-Hash Index Heap | `{index_heap:.2} MB` | — | INFO |\n\
             | Salted BLAKE3 Raw Throughput ({files} paths) | `{raw_tput:.0} paths/s` | — | INFO |\n\
             | Salted BLAKE3 Hex Throughput ({files} paths) | `{hex_tput:.0} paths/s` (`{hex_ms:.2} ms`) | — | INFO |\n\
             | Incremental Collision Check ({worktrees} wt, p50) | `{p50:.3} ms` | `< {max_lat:.1} ms` | {lat_status} |\n\
             | Incremental Collision Check ({worktrees} wt, p95) | `{p95:.3} ms` | `< {max_lat:.1} ms` | {lat_status} |\n\
             | Incremental Collision Check ({worktrees} wt, p99) | `{p99:.3} ms` | `< {max_lat:.1} ms` | {lat_status} |\n\
             | Live Process RSS (index + 20 wt active) | `{live_rss:.2} MB` | `< {max_rss:.1} MB` | {rss_status} |\n\
             | Peak Process RSS | `{peak_rss:.2} MB` | — | INFO |\n",
            engine = self.engine,
            os = self.os,
            arch = self.arch,
            files = self.file_count,
            critical = self.critical_assets_indexed,
            worktrees = self.worktree_count,
            collisions = self.collisions_detected,
            index_ms = self.index_build_ms,
            index_heap = self.index_heap_mb,
            raw_tput = self.blake3_raw_paths_per_sec,
            hex_tput = self.blake3_hex_paths_per_sec,
            hex_ms = self.blake3_hex_total_ms,
            p50 = self.incremental_collision.p50_ms,
            p95 = self.incremental_collision.p95_ms,
            p99 = self.incremental_collision.p99_ms,
            max_lat = self.budget_max_latency_ms,
            live_rss = self.live_rss_mb,
            peak_rss = self.peak_rss_mb,
            max_rss = self.budget_max_rss_mb,
        )
    }
}

/// Run the full benchmark suite using the default engine hook.
pub fn run_benchmark(config: &BenchmarkConfig) -> Result<BenchmarkReport> {
    let policy = PolicyConfig::default();
    let engine = default_engine_hook(&policy);
    run_benchmark_with_engine(config, engine.as_ref())
}

/// Run the full benchmark suite against any [`BenchmarkEngineHook`] implementation.
pub fn run_benchmark_with_engine(
    config: &BenchmarkConfig,
    engine: &dyn BenchmarkEngineHook,
) -> Result<BenchmarkReport> {
    // 1. Build compact 100k-file monorepo path-hash index.
    let idx_start = Instant::now();
    let index = MonorepoIndex::generate(config.files, &config.salt);
    let index_build_secs = idx_start.elapsed().as_secs_f64();
    let index_build_ms = index_build_secs * 1_000.0;
    let blake3_raw_paths_per_sec = if index_build_secs > 0.0 {
        config.files as f64 / index_build_secs
    } else {
        0.0
    };

    // 2. Measure full `SaltedHasher::hash_path` (normalize + keyed BLAKE3 + hex) throughput.
    let hasher = SaltedHasher::from_salt(&config.salt);
    let mut path_buf = String::with_capacity(96);
    let mut digest_acc: usize = 0;
    let hex_start = Instant::now();
    for i in 0..config.files {
        path_buf.clear();
        write_synthetic_path(i, &mut path_buf);
        let hex = hasher.hash_path(&path_buf);
        digest_acc = digest_acc.wrapping_add(hex.as_bytes()[0] as usize);
    }
    black_box(digest_acc);
    let hex_secs = hex_start.elapsed().as_secs_f64();
    let blake3_hex_total_ms = hex_secs * 1_000.0;
    let blake3_hex_paths_per_sec = if hex_secs > 0.0 {
        config.files as f64 / hex_secs
    } else {
        0.0
    };

    // 3. Generate 20 concurrent worktrees & benchmark incremental 4-tier collision detection.
    let scenario =
        WorktreeScenario::generate(config.worktrees, config.changes_per_worktree, &config.salt);
    let policy = PolicyConfig::default();

    // Warm-up passes.
    for _ in 0..5 {
        let warmed = engine.run_incremental_check(&scenario.local, &scenario.peers, &policy);
        black_box(warmed);
    }

    let iters = config.iterations.max(1);
    let mut samples_ms = Vec::with_capacity(iters);
    let mut last_collision_count = 0usize;

    for _ in 0..iters {
        let t0 = Instant::now();
        let events = engine.run_incremental_check(&scenario.local, &scenario.peers, &policy);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        last_collision_count = events.len();
        black_box(events);
        samples_ms.push(elapsed_ms);
    }

    let incremental_collision = compute_latency_stats(&mut samples_ms);

    // 4. Measure live RSS while keeping the 100k-file index and 20 worktrees alive in memory.
    let memory = current_memory_snapshot();
    black_box(&index);
    black_box(&scenario.local);
    black_box(&scenario.peers);

    let live_rss_mb = memory.live_rss_mb();
    let peak_rss_mb = memory.peak_rss_mb();
    let index_heap_mb = index.index_heap_bytes() as f64 / (1024.0 * 1024.0);

    let latency_budget_passed = incremental_collision.p99_ms < config.max_latency_ms;
    let rss_budget_passed = live_rss_mb < config.max_rss_mb;
    let all_budgets_passed = latency_budget_passed && rss_budget_passed;

    let report = BenchmarkReport {
        engine: engine.engine_name().to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        file_count: index.len(),
        critical_assets_indexed: index.critical_count(),
        worktree_count: scenario.peers.len(),
        collisions_detected: last_collision_count,
        index_build_ms,
        index_heap_mb,
        blake3_raw_paths_per_sec,
        blake3_hex_total_ms,
        blake3_hex_paths_per_sec,
        incremental_collision,
        memory,
        live_rss_mb,
        peak_rss_mb,
        budget_max_latency_ms: config.max_latency_ms,
        budget_max_rss_mb: config.max_rss_mb,
        latency_budget_passed,
        rss_budget_passed,
        all_budgets_passed,
    };

    if config.assert_budgets && !report.all_budgets_passed {
        bail!(
            "Performance budget violation: incremental p99={:.3}ms (budget < {:.1}ms), live RSS={:.2}MB (budget < {:.1}MB)",
            report.incremental_collision.p99_ms,
            report.budget_max_latency_ms,
            report.live_rss_mb,
            report.budget_max_rss_mb,
        );
    }

    Ok(report)
}

fn compute_latency_stats(samples: &mut [f64]) -> LatencyStats {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let sum: f64 = samples.iter().sum();
    LatencyStats {
        iterations: n,
        min_ms: samples[0],
        p50_ms: percentile(samples, 0.50),
        p95_ms: percentile(samples, 0.95),
        p99_ms: percentile(samples, 0.99),
        max_ms: samples[n - 1],
        mean_ms: sum / n as f64,
    }
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_runner_passes_budgets_and_renders_markdown_and_json() {
        let cfg = BenchmarkConfig {
            files: 5_000,
            worktrees: 20,
            changes_per_worktree: 12,
            iterations: 30,
            assert_budgets: true,
            ..Default::default()
        };
        let report = run_benchmark(&cfg).expect("5k benchmark should pass budgets");
        assert!(report.all_budgets_passed);
        assert_eq!(report.file_count, 5_000);
        assert_eq!(report.worktree_count, 20);
        assert!(report.collisions_detected >= 4);

        let md = report.to_markdown();
        assert!(md.contains("| Metric | Measured | Budget | Status |"));
        assert!(md.contains("PASS"));

        let json_str = serde_json::to_string_pretty(&report).expect("serialize json");
        assert!(json_str.contains("\"all_budgets_passed\": true"));
    }
}
