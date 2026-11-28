//! CLI entrypoint for `wt-radar-bench` — 100k-file monorepo benchmark & budget gate.

use anyhow::Result;
use clap::{Parser, ValueEnum};
use wt_radar_bench::runner::{run_benchmark, BenchmarkConfig};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Markdown,
    Json,
}

#[derive(Debug, Parser)]
#[command(
    name = "wt-radar-bench",
    version,
    about = "100k-file monorepo hashing, incremental collision latency, and RSS budget benchmark suite"
)]
struct Cli {
    /// Number of synthetic monorepo files to generate and hash-index.
    #[arg(long, default_value_t = 100_000)]
    files: usize,

    /// Number of concurrent peer worktrees for incremental collision checks.
    #[arg(long, default_value_t = 20)]
    worktrees: usize,

    /// Modified files per worktree during collision benchmarking.
    #[arg(long, default_value_t = 16)]
    changes_per_worktree: usize,

    /// Number of timed incremental collision check iterations.
    #[arg(long, default_value_t = 200)]
    iterations: usize,

    /// Fail with non-zero exit code if latency or RSS exceeds configured budgets.
    #[arg(long, default_value_t = false)]
    assert_budgets: bool,

    /// Maximum allowed p99 incremental collision latency in milliseconds.
    #[arg(long, default_value_t = 50.0)]
    max_latency_ms: f64,

    /// Maximum allowed live process RSS in MiB.
    #[arg(long, default_value_t = 30.0)]
    max_rss_mb: f64,

    /// Output format for benchmark results.
    #[arg(long, value_enum, default_value_t = OutputFormat::Markdown)]
    format: OutputFormat,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = BenchmarkConfig {
        files: cli.files,
        worktrees: cli.worktrees,
        changes_per_worktree: cli.changes_per_worktree,
        iterations: cli.iterations,
        max_latency_ms: cli.max_latency_ms,
        max_rss_mb: cli.max_rss_mb,
        assert_budgets: false,
        ..Default::default()
    };

    let report = run_benchmark(&config)?;

    match cli.format {
        OutputFormat::Markdown => print!("{}", report.to_markdown()),
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
    }

    if cli.assert_budgets && !report.all_budgets_passed {
        anyhow::bail!(
            "Budget check failed: p99={:.3}ms (limit {:.1}ms), live_rss={:.2}MB (limit {:.1}MB)",
            report.incremental_collision.p99_ms,
            report.budget_max_latency_ms,
            report.live_rss_mb,
            report.budget_max_rss_mb,
        );
    }

    Ok(())
}
