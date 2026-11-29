//! `wt-radar` CLI, local daemon, interactive TUI, and native MCP server entrypoint.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;
use wt_radar_proto::{IpcResponse, PolicyConfig, Severity};

use wt_radar_cli::cli::{
    CheckArgs, Cli, Command, InitArgs, McpTransport, OutputFormat, PromptArgs, StatusArgs,
};
use wt_radar_cli::daemon::run_watch;
use wt_radar_cli::engine::{open_default_engine, ScanSnapshot};
use wt_radar_cli::hook::run_hook_command;
use wt_radar_cli::hub_client::{HubClient, HubClientConfig};
use wt_radar_cli::ipc_server::IpcClient;
use wt_radar_cli::mcp::{run_mcp, McpServerState};
use wt_radar_cli::output::{render_json, render_prompt, render_sarif, render_table, should_fail};
use wt_radar_cli::tui::run_tui;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    match dispatch(cli.command).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8) {
    let default_level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));

    // Always write logs to stderr so stdout remains clean for JSON, SARIF, prompt, and MCP stdio.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}

async fn dispatch(command: Command) -> Result<ExitCode> {
    match command {
        Command::Status(args) => cmd_status(args).await,
        Command::Check(args) => cmd_check(args).await,
        Command::Watch(args) => {
            run_watch(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Tui(args) => {
            run_tui(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Prompt(args) => cmd_prompt(args).await,
        Command::Mcp(args) => {
            let target_dir = resolve_dir(args.path);
            let engine = open_default_engine(&target_dir)?;
            let state = McpServerState::new(engine, args.socket);
            match args.transport {
                McpTransport::Stdio => run_mcp(state, McpTransport::Stdio, args.bind).await?,
                McpTransport::Http => run_mcp(state, McpTransport::Http, args.bind).await?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Init(args) => cmd_init(args),
        Command::Hook(args) => run_hook_command(args.command),
    }
}

fn resolve_dir(path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

async fn cmd_status(args: StatusArgs) -> Result<ExitCode> {
    let format = args.effective_format();
    let min_severity: Option<Severity> = args.severity.map(Into::into);
    let fail_on: Option<Severity> = args.fail_on.map(Into::into);

    let target_dir = resolve_dir(args.path);
    let engine = open_default_engine(&target_dir)?;

    // Prefer live daemon IPC status if no explicit --hub override was passed and daemon is running.
    let snapshot = if args.hub.is_none() {
        let ipc = IpcClient::new(args.socket);
        match ipc.get_status(Some(engine.repo_hash().to_string())).await {
            Ok(IpcResponse::Status {
                active_worktrees,
                active_collisions,
                rss_bytes,
                ..
            }) if !active_worktrees.is_empty() => ScanSnapshot {
                repo_hash: engine.repo_hash().to_string(),
                worktrees: active_worktrees,
                collisions: active_collisions,
                degraded_ast: false,
                scan_duration_ms: 0,
                rss_bytes,
            },
            _ => engine.scan_once()?,
        }
    } else {
        let remote_peers =
            match HubClientConfig::from_policy(&engine.policy().hub, args.hub.as_deref()) {
                Some(cfg) => {
                    let hub = HubClient::new(cfg);
                    hub.get_cluster_state(engine.repo_hash())
                        .await
                        .unwrap_or_default()
                }
                None => Vec::new(),
            };
        engine.scan_with_remote(&remote_peers)?
    };

    let output = match format {
        OutputFormat::Table => render_table(&snapshot, min_severity),
        OutputFormat::Json => render_json(&snapshot, min_severity)?,
        OutputFormat::Sarif => render_sarif(&snapshot, min_severity)?,
    };
    println!("{output}");

    if should_fail(&snapshot.collisions, fail_on) {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

async fn cmd_check(args: CheckArgs) -> Result<ExitCode> {
    let target_dir = resolve_dir(args.path);
    let engine = open_default_engine(&target_dir)?;
    let ipc = IpcClient::new(args.socket);
    let file_str = args.file.to_string_lossy().to_string();

    let (collisions, is_critical_asset, path_hash) = match ipc
        .check_file(
            file_str.clone(),
            Some(engine.repo_root().to_string_lossy().to_string()),
            None,
        )
        .await
    {
        Ok(IpcResponse::FileCheckResult {
            collisions,
            is_critical_asset,
            path_hash,
            ..
        }) => (collisions, is_critical_asset, path_hash),
        _ => {
            let collisions = engine.check_file(&args.file, &[])?;
            let is_critical = engine.policy().matches_critical_asset(&file_str).is_some();
            let hash = engine.hasher().hash_path(&file_str);
            (collisions, is_critical, hash)
        }
    };

    let highest = collisions.iter().map(|c| c.severity).max();
    let action = match highest {
        Some(Severity::Block) => "block",
        Some(Severity::Warn) => "warn",
        Some(Severity::Info) | None => "allow",
    };

    if args.json {
        let payload = serde_json::json!({
            "file": file_str,
            "path_hash": path_hash,
            "action": action,
            "is_critical_asset": is_critical_asset,
            "highest_severity": highest,
            "collisions": collisions,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if collisions.is_empty() {
        let critical_note = if is_critical_asset {
            " (protected critical asset)"
        } else {
            ""
        };
        println!("✓ No collisions on {file_str}{critical_note}");
    } else {
        println!(
            "⚡ {} collision(s) on {} [action: {}]",
            collisions.len(),
            file_str,
            action.to_uppercase()
        );
        for c in &collisions {
            println!(
                "  - [{}] {} ({} ↔ {}): {}",
                c.severity, c.tier, c.local_worktree_id, c.remote_worktree_id, c.summary
            );
        }
    }

    if highest == Some(Severity::Block) {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

async fn cmd_prompt(args: PromptArgs) -> Result<ExitCode> {
    let ipc = IpcClient::new(args.socket);
    let (wt_count, collisions) = match ipc.get_status(None).await {
        Ok(IpcResponse::Status {
            active_worktrees,
            active_collisions,
            ..
        }) => (active_worktrees.len(), active_collisions),
        _ => {
            let target_dir = resolve_dir(args.path);
            match open_default_engine(&target_dir).and_then(|e| e.scan_once()) {
                Ok(snap) => (snap.worktrees.len(), snap.collisions),
                Err(_) => (0, Vec::new()),
            }
        }
    };

    let rendered = render_prompt(wt_count, &collisions, args.format, args.quiet_clean);
    if !rendered.is_empty() {
        println!("{rendered}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_init(args: InitArgs) -> Result<ExitCode> {
    let target_dir = resolve_dir(args.path);
    let config_path = target_dir.join(".wtradar.toml");
    write_starter_config(&config_path, args.force)?;
    println!("Created starter policy config at {}", config_path.display());
    Ok(ExitCode::SUCCESS)
}

fn write_starter_config(config_path: &Path, force: bool) -> Result<()> {
    if config_path.exists() && !force {
        anyhow::bail!(
            "{} already exists (pass --force to overwrite)",
            config_path.display()
        );
    }
    let default_cfg = PolicyConfig::default();
    let toml_body = default_cfg
        .to_toml()
        .context("failed to serialize default PolicyConfig")?;
    let header = "# wt-radar Policy-as-Code configuration (.wtradar.toml)\n# Generated by `wt-radar init`\n\n";
    std::fs::write(config_path, format!("{header}{toml_body}"))
        .with_context(|| format!("failed to write {}", config_path.display()))?;
    Ok(())
}
