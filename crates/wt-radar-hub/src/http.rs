//! HTTP observability & privacy-preserving cluster API (`axum`).
//!
//! Endpoints:
//! - `GET /metrics` — Prometheus exposition format
//! - `GET /healthz` — liveness probe
//! - `GET /readyz` — readiness probe verifying storage connectivity
//! - `GET /api/v1/cluster` — privacy-preserving cluster summary (counts & repo hashes only)

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use metrics_exporter_prometheus::PrometheusHandle;
use serde::Serialize;

use crate::grpc::HubState;

#[derive(Clone)]
struct HttpAppState {
    hub: Arc<HubState>,
    prometheus: PrometheusHandle,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    uptime_secs: u64,
}

#[derive(Debug, Serialize)]
struct ReadyResponse {
    status: &'static str,
    storage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ClusterSummaryResponse {
    version: &'static str,
    mode: String,
    storage: &'static str,
    uptime_secs: u64,
    cluster_version: u64,
    active_worktrees: usize,
    active_streams: u64,
    active_repo_count: usize,
    active_repo_hashes: Vec<String>,
    recent_collision_count: usize,
}

/// Build the `axum` HTTP observability router.
pub fn router(hub: Arc<HubState>, prometheus: PrometheusHandle) -> Router {
    let app_state = HttpAppState { hub, prometheus };
    Router::new()
        .route("/metrics", get(metrics_handler))
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .route("/api/v1/cluster", get(cluster_summary_handler))
        .with_state(app_state)
}

async fn metrics_handler(State(state): State<HttpAppState>) -> impl IntoResponse {
    let body = state.prometheus.render();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
}

async fn healthz_handler(State(state): State<HttpAppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(HealthResponse {
            status: "ok",
            version: env!("CARGO_PKG_VERSION"),
            uptime_secs: state.hub.uptime_secs(),
        }),
    )
}

async fn readyz_handler(State(state): State<HttpAppState>) -> impl IntoResponse {
    let backend = state.hub.health_check.backend_name();
    match state.hub.health_check.check_ready().await {
        Ok(()) => (
            StatusCode::OK,
            Json(ReadyResponse {
                status: "ready",
                storage: backend,
                error: None,
            }),
        ),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyResponse {
                status: "not_ready",
                storage: backend,
                error: Some(err.to_string()),
            }),
        ),
    }
}

async fn cluster_summary_handler(State(state): State<HttpAppState>) -> impl IntoResponse {
    let worktrees = match state.hub.store.list_all_worktrees().await {
        Ok(w) => w,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let active_repo_hashes: Vec<String> = worktrees
        .iter()
        .map(|w| w.repo_hash.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let recent_collision_count = state
        .hub
        .audit
        .recent_collision_count()
        .await
        .unwrap_or(0);

    let summary = ClusterSummaryResponse {
        version: env!("CARGO_PKG_VERSION"),
        mode: state.hub.mode.to_string(),
        storage: state.hub.health_check.backend_name(),
        uptime_secs: state.hub.uptime_secs(),
        cluster_version: state.hub.current_cluster_version(),
        active_worktrees: worktrees.len(),
        active_streams: state.hub.active_streams.load(Ordering::SeqCst),
        active_repo_count: active_repo_hashes.len(),
        active_repo_hashes,
        recent_collision_count,
    };

    (StatusCode::OK, Json(summary)).into_response()
}
