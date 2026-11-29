//! CLI argument definitions for `wt-radar`.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use wt_radar_proto::Severity;

/// `wt-radar` — Real-time Git worktree collision detection for humans and AI coding agents.
#[derive(Debug, Parser)]
#[command(
    name = "wt-radar",
    version,
    about = "Real-time Git worktree collision radar for parallel developers and AI coding agents",
    propagate_version = true
)]
pub struct Cli {
    /// Increase diagnostic log verbosity (written to stderr).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Inspect active worktrees and detected collisions.
    Status(StatusArgs),
    /// Check a specific file path for active collisions or critical asset protection.
    Check(CheckArgs),
    /// Run the lightweight background daemon (IPC socket, periodic scans, optional Hub sync & metrics).
    Watch(WatchArgs),
    /// Launch the interactive terminal dashboard (ratatui).
    Tui(TuiArgs),
    /// Output a fast shell/tmux/Starship status indicator (e.g. `wt:3 ⚡1` or `wt:3 ✓`).
    Prompt(PromptArgs),
    /// Run the native Model Context Protocol (MCP) server over stdio or Streamable HTTP.
    Mcp(McpArgs),
    /// Generate a starter `.wtradar.toml` Policy-as-Code configuration file.
    Init(InitArgs),
    /// Manage the opt-in Git `pre-commit` hook that runs `wt-radar status --fail-on <severity>`.
    Hook(HookArgs),
}

/// Output format for `wt-radar status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
    Sarif,
}

/// Prompt rendering format for `wt-radar prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PromptFormat {
    Starship,
    Tmux,
    Plain,
}

/// Transport mode for `wt-radar mcp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpTransport {
    Stdio,
    Http,
}

/// CLI severity filter / gate argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum CliSeverity {
    Info,
    Warn,
    Block,
}

impl From<CliSeverity> for Severity {
    fn from(value: CliSeverity) -> Self {
        match value {
            CliSeverity::Info => Severity::Info,
            CliSeverity::Warn => Severity::Warn,
            CliSeverity::Block => Severity::Block,
        }
    }
}

impl CliSeverity {
    /// Lowercase CLI spelling (`info`, `warn`, or `block`).
    pub fn as_str(self) -> &'static str {
        match self {
            CliSeverity::Info => "info",
            CliSeverity::Warn => "warn",
            CliSeverity::Block => "block",
        }
    }

    /// Parse the lowercase CLI spelling (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "info" => Some(CliSeverity::Info),
            "warn" => Some(CliSeverity::Warn),
            "block" => Some(CliSeverity::Block),
            _ => None,
        }
    }
}

impl std::fmt::Display for CliSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Output format (`table`, `json`, or `sarif`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    /// Shorthand for `--format json`.
    #[arg(long, conflicts_with = "sarif")]
    pub json: bool,

    /// Shorthand for `--format sarif`.
    #[arg(long, conflicts_with = "json")]
    pub sarif: bool,

    /// Minimum collision severity to display (`info`, `warn`, or `block`).
    #[arg(long, value_enum)]
    pub severity: Option<CliSeverity>,

    /// Exit with non-zero status code if any collision meets or exceeds this severity.
    #[arg(long = "fail-on", value_enum)]
    pub fail_on: Option<CliSeverity>,

    /// Optional wt-radar-hub gRPC URL to include remote peer worktrees.
    #[arg(long, env = "WT_RADAR_HUB_URL")]
    pub hub: Option<String>,

    /// Optional local daemon IPC socket path to query if running.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,
}

impl StatusArgs {
    /// Resolve the effective output format accounting for `--json` and `--sarif` shorthands.
    pub fn effective_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else if self.sarif {
            OutputFormat::Sarif
        } else {
            self.format
        }
    }
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// File path to check for active collisions and critical asset rules.
    pub file: PathBuf,

    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Output structured JSON instead of human-readable text.
    #[arg(long)]
    pub json: bool,

    /// Optional local daemon IPC socket path.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Repository or worktree path to monitor (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Local IPC Unix socket (or Windows named pipe) path.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,

    /// Optional wt-radar-hub gRPC URL for zero-code team sync.
    #[arg(long, env = "WT_RADAR_HUB_URL")]
    pub hub: Option<String>,

    /// Optional Prometheus `/metrics` HTTP bind address (e.g. `127.0.0.1:9108`).
    #[arg(long)]
    pub metrics_addr: Option<SocketAddr>,

    /// Scan polling interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    pub interval_ms: u64,
}

#[derive(Debug, Args)]
pub struct TuiArgs {
    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Optional local daemon IPC socket path.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct PromptArgs {
    /// Prompt output format (`starship`, `tmux`, or `plain`).
    #[arg(long, value_enum, default_value_t = PromptFormat::Plain)]
    pub format: PromptFormat,

    /// Optional local daemon IPC socket path.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,

    /// Optional repository path fallback when the daemon is not running.
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Print nothing when there are zero active collisions.
    #[arg(long)]
    pub quiet_clean: bool,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    /// MCP server transport (`stdio` or `http` for Streamable HTTP).
    #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
    pub transport: McpTransport,

    /// Bind address when `--transport http` is selected.
    #[arg(long, default_value = "127.0.0.1:3849")]
    pub bind: SocketAddr,

    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Optional local daemon IPC socket path.
    #[arg(long, env = "WT_RADAR_SOCKET")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Target directory where `.wtradar.toml` will be created (defaults to current directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Overwrite an existing `.wtradar.toml` file.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub command: HookCommand,
}

/// `wt-radar hook` subcommands.
#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Install (or append) the managed wt-radar block into the shared Git `pre-commit` hook.
    Install(HookInstallArgs),
    /// Remove only the managed wt-radar block from the Git `pre-commit` hook.
    Uninstall(HookPathArgs),
    /// Report whether the managed hook is installed, where, and its `--fail-on` severity.
    Status(HookStatusArgs),
}

#[derive(Debug, Args)]
pub struct HookPathArgs {
    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct HookInstallArgs {
    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Block the commit when any collision meets or exceeds this severity.
    #[arg(long = "fail-on", value_enum, default_value_t = CliSeverity::Block)]
    pub fail_on: CliSeverity,

    /// Replace an existing managed wt-radar block (e.g. to change `--fail-on`).
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct HookStatusArgs {
    /// Repository or worktree path (defaults to current working directory).
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Output structured JSON instead of human-readable text.
    #[arg(long)]
    pub json: bool,
}
