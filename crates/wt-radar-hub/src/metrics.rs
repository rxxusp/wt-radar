//! Prometheus metrics exposition and structured tracing / OpenTelemetry setup.

use std::sync::OnceLock;
use std::time::Duration;

use metrics::{counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::trace::TracerProvider;
use opentelemetry_sdk::Resource;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use wt_radar_proto::{CollisionTier, Severity};

use crate::config::LogFormat;

pub const METRIC_ACTIVE_WORKTREES: &str = "wt_radar_hub_active_worktrees";
pub const METRIC_ACTIVE_STREAMS: &str = "wt_radar_hub_active_streams";
pub const METRIC_COLLISIONS_TOTAL: &str = "wt_radar_hub_collisions_total";
pub const METRIC_SYNC_DELTAS_TOTAL: &str = "wt_radar_hub_sync_deltas_total";
pub const METRIC_SYNC_LATENCY_SECONDS: &str = "wt_radar_hub_sync_latency_seconds";
pub const METRIC_LEASES_EXPIRED_TOTAL: &str = "wt_radar_hub_leases_expired_total";
pub const METRIC_WEBHOOK_DELIVERIES_TOTAL: &str = "wt_radar_hub_webhook_deliveries_total";

static PROMETHEUS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Initialize (or fetch the existing process-wide) Prometheus metrics recorder and handle.
pub fn init_prometheus() -> PrometheusHandle {
    PROMETHEUS_HANDLE
        .get_or_init(|| {
            let handle = PrometheusBuilder::new()
                .install_recorder()
                .expect("failed to install Prometheus metrics recorder");
            register_metric_descriptions();
            handle
        })
        .clone()
}

fn register_metric_descriptions() {
    describe_gauge!(
        METRIC_ACTIVE_WORKTREES,
        "Number of currently active non-expired worktree leases in the hub"
    );
    describe_gauge!(
        METRIC_ACTIVE_STREAMS,
        "Number of open bidirectional StreamSync gRPC client streams"
    );
    describe_counter!(
        METRIC_COLLISIONS_TOTAL,
        "Total cross-workstation collisions detected by tier and severity"
    );
    describe_counter!(
        METRIC_SYNC_DELTAS_TOTAL,
        "Total SyncDelta messages processed on StreamSync"
    );
    describe_histogram!(
        METRIC_SYNC_LATENCY_SECONDS,
        "Processing latency in seconds for each inbound SyncDelta"
    );
    describe_counter!(
        METRIC_LEASES_EXPIRED_TOTAL,
        "Total worktree leases evicted by the background expiration reaper"
    );
    describe_counter!(
        METRIC_WEBHOOK_DELIVERIES_TOTAL,
        "Total webhook alert deliveries by provider and status"
    );

    // Seed baseline gauges so /metrics exposes them immediately after startup.
    gauge!(METRIC_ACTIVE_WORKTREES).set(0.0);
    gauge!(METRIC_ACTIVE_STREAMS).set(0.0);
}

pub fn set_active_worktrees(count: usize) {
    gauge!(METRIC_ACTIVE_WORKTREES).set(count as f64);
}

pub fn set_active_streams(count: u64) {
    gauge!(METRIC_ACTIVE_STREAMS).set(count as f64);
}

pub fn inc_collision(tier: CollisionTier, severity: Severity) {
    counter!(
        METRIC_COLLISIONS_TOTAL,
        "tier" => tier.to_string(),
        "severity" => severity.to_string()
    )
    .increment(1);
}

pub fn inc_sync_deltas() {
    counter!(METRIC_SYNC_DELTAS_TOTAL).increment(1);
}

pub fn observe_sync_latency(duration: Duration) {
    histogram!(METRIC_SYNC_LATENCY_SECONDS).record(duration.as_secs_f64());
}

pub fn inc_leases_expired(count: u64) {
    if count > 0 {
        counter!(METRIC_LEASES_EXPIRED_TOTAL).increment(count);
    }
}

pub fn inc_webhook_delivery(provider: &'static str, status: &'static str) {
    counter!(
        METRIC_WEBHOOK_DELIVERIES_TOTAL,
        "provider" => provider,
        "status" => status
    )
    .increment(1);
}

/// Initialize structured tracing (JSON or pretty) and optional OpenTelemetry OTLP exporter.
///
/// Returns the [`TracerProvider`] if OTLP tracing was enabled so the caller can flush on shutdown.
pub fn init_tracing(
    format: LogFormat,
    otlp_endpoint: Option<&str>,
) -> anyhow::Result<Option<TracerProvider>> {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("wt_radar_hub=info,tower_http=info,warn"));

    let (otel_layer, provider) = match otlp_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(endpoint) => {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .build()?;
            let provider = TracerProvider::builder()
                .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
                .with_resource(Resource::new(vec![
                    KeyValue::new("service.name", "wt-radar-hub"),
                    KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                ]))
                .build();
            let tracer = provider.tracer("wt-radar-hub");
            (
                Some(tracing_opentelemetry::layer().with_tracer(tracer)),
                Some(provider),
            )
        }
        None => (None, None),
    };

    match format {
        LogFormat::Json => {
            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(otel_layer)
                .with(tracing_subscriber::fmt::layer().json())
                .try_init();
        }
        LogFormat::Pretty => {
            let _ = tracing_subscriber::registry()
                .with(env_filter)
                .with(otel_layer)
                .with(tracing_subscriber::fmt::layer().pretty())
                .try_init();
        }
    }

    Ok(provider)
}
