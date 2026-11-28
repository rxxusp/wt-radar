//! Background watch daemon (`wt-radar watch`) coordinating local IPC socket,
//! periodic repository scans, optional Prometheus `/metrics`, and optional Hub sync.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::routing::get;
use axum::Router;
use metrics_exporter_prometheus::PrometheusBuilder;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wt_radar_proto::WorktreeState;

use crate::cli::WatchArgs;
use crate::engine::open_default_engine;
use crate::hub_client::{HubClient, HubClientConfig};
use crate::ipc_server::{resolve_socket_path, DaemonState, IpcServer};

/// Run `wt-radar watch` until interrupted by Ctrl+C / SIGTERM.
pub async fn run_watch(args: WatchArgs) -> Result<()> {
    let target_dir = args
        .path
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
    let engine = open_default_engine(&target_dir)?;
    let state = DaemonState::new(Arc::clone(&engine))?;
    let socket_path = resolve_socket_path(args.socket.as_deref());
    let shutdown = CancellationToken::new();

    // Optional Prometheus `/metrics` server.
    if let Some(metrics_addr) = args.metrics_addr {
        let ct = shutdown.child_token();
        tokio::spawn(async move {
            if let Err(err) = serve_metrics(metrics_addr, ct).await {
                warn!(addr = %metrics_addr, error = %err, "metrics server exited with error");
            }
        });
    }

    // Optional Hub gRPC sync loop.
    let hub_updates_tx: Option<mpsc::Sender<Vec<WorktreeState>>> =
        HubClientConfig::from_policy(&engine.policy().hub, args.hub.as_deref()).map(|cfg| {
            let (tx, rx) = mpsc::channel(16);
            let client = HubClient::new(cfg);
            let st = Arc::clone(&state);
            let ct = shutdown.child_token();
            tokio::spawn(async move {
                client.run_sync_loop(st, rx, ct).await;
            });
            tx
        });

    // Local IPC Unix socket server.
    let ipc_server = IpcServer::new(socket_path.clone(), Arc::clone(&state));
    let ipc_ct = shutdown.child_token();
    let ipc_handle = tokio::spawn(async move { ipc_server.serve(ipc_ct).await });

    // Periodic scan loop.
    let scan_interval = Duration::from_millis(args.interval_ms.max(100));
    let scan_state = Arc::clone(&state);
    let scan_ct = shutdown.child_token();
    let scan_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(scan_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = scan_ct.cancelled() => break,
                _ = ticker.tick() => {
                    match scan_state.refresh_scan().await {
                        Ok(snap) => {
                            record_metrics(&snap, scan_state.hub_connected.load(Ordering::Relaxed));
                            if let Some(ref tx) = hub_updates_tx {
                                let remote_ids: std::collections::HashSet<String> = scan_state
                                    .remote_peers
                                    .read()
                                    .await
                                    .iter()
                                    .map(|p| p.worktree_id.clone())
                                    .collect();
                                let local_only: Vec<WorktreeState> = snap
                                    .worktrees
                                    .into_iter()
                                    .filter(|w| !remote_ids.contains(&w.worktree_id))
                                    .collect();
                                let _ = tx.try_send(local_only);
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "periodic scan failed");
                        }
                    }
                }
            }
        }
    });

    info!(
        repo_root = %engine.repo_root().display(),
        socket = %socket_path.display(),
        interval_ms = args.interval_ms,
        "wt-radar watch daemon started"
    );

    // Wait for Ctrl+C or IPC server exit.
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received interrupt signal, shutting down wt-radar watch");
        }
        res = ipc_handle => {
            if let Ok(Err(err)) = res {
                shutdown.cancel();
                let _ = scan_handle.await;
                return Err(err);
            }
        }
    }

    shutdown.cancel();
    let _ = scan_handle.await;
    Ok(())
}

fn record_metrics(snap: &crate::engine::ScanSnapshot, hub_connected: bool) {
    metrics::gauge!("wt_radar_active_worktrees").set(snap.worktrees.len() as f64);
    metrics::gauge!("wt_radar_active_collisions").set(snap.collisions.len() as f64);
    metrics::gauge!("wt_radar_scan_duration_ms").set(snap.scan_duration_ms as f64);
    metrics::gauge!("wt_radar_rss_bytes").set(snap.rss_bytes as f64);
    metrics::gauge!("wt_radar_hub_connected").set(if hub_connected { 1.0 } else { 0.0 });
}

async fn serve_metrics(addr: SocketAddr, shutdown: CancellationToken) -> Result<()> {
    let recorder = PrometheusBuilder::new()
        .install_recorder()
        .context("failed to install Prometheus metrics recorder")?;

    let app = Router::new()
        .route("/metrics", get(move || async move { recorder.render() }))
        .route("/healthz", get(|| async { "ok\n" }));

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind metrics server on {addr}"))?;
    info!(%addr, "Prometheus /metrics endpoint listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await?;
    Ok(())
}
