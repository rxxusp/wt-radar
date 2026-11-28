//! `wt-radar-hub` zero-code coordination hub server entrypoint.

use std::sync::Arc;

use clap::Parser;
use tokio::sync::watch;
use tonic::transport::Server;
use wt_radar_hub::config::HubConfig;
use wt_radar_hub::{build_runtime, http, metrics, spawn_background_tasks};
use wt_radar_proto::pb::hub_sync_service_server::HubSyncServiceServer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = HubConfig::parse();
    config.validate()?;

    let otel_provider = metrics::init_tracing(config.log_format, config.otlp_endpoint.as_deref())?;
    let prometheus = metrics::init_prometheus();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        mode = %config.mode,
        storage = %config.storage,
        pubsub = %config.pubsub,
        auth_mode = %config.auth_mode,
        grpc_addr = %config.grpc_addr,
        http_addr = %config.http_addr,
        "starting wt-radar-hub"
    );

    let runtime = build_runtime(&config).await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let bg_handles = spawn_background_tasks(
        runtime.reaper,
        runtime.oidc_validator,
        shutdown_rx.clone(),
    );

    let http_router = http::router(Arc::clone(&runtime.state), prometheus);
    let http_listener = tokio::net::TcpListener::bind(config.http_addr).await?;
    let mut http_shutdown_rx = shutdown_rx.clone();
    let http_future = async move {
        axum::serve(http_listener, http_router)
            .with_graceful_shutdown(async move {
                let _ = http_shutdown_rx.changed().await;
            })
            .await
            .map_err(anyhow::Error::from)
    };

    let mut grpc_builder = Server::builder();
    if let Some(tls) = runtime.tls_config {
        grpc_builder = grpc_builder.tls_config(tls)?;
    }

    let grpc_service =
        HubSyncServiceServer::with_interceptor(runtime.grpc_service, runtime.auth_interceptor);
    let grpc_addr = config.grpc_addr;
    let mut grpc_shutdown_rx = shutdown_rx.clone();
    let grpc_future = async move {
        grpc_builder
            .add_service(grpc_service)
            .serve_with_shutdown(grpc_addr, async move {
                let _ = grpc_shutdown_rx.changed().await;
            })
            .await
            .map_err(anyhow::Error::from)
    };

    tokio::select! {
        res = grpc_future => {
            if let Err(err) = res {
                tracing::error!(error = %err, "gRPC server exited with error");
                let _ = shutdown_tx.send(true);
                return Err(err);
            }
        }
        res = http_future => {
            if let Err(err) = res {
                tracing::error!(error = %err, "HTTP server exited with error");
                let _ = shutdown_tx.send(true);
                return Err(err);
            }
        }
        _ = wait_for_shutdown_signal() => {
            tracing::info!("shutdown signal received, draining servers");
            let _ = shutdown_tx.send(true);
        }
    }

    for handle in bg_handles {
        let _ = handle.await;
    }

    if let Some(provider) = otel_provider {
        let _ = provider.shutdown();
    }

    tracing::info!("wt-radar-hub stopped cleanly");
    Ok(())
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
