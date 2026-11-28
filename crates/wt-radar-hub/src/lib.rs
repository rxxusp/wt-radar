//! Self-hosted zero-code coordination hub for `wt-radar`.
//!
//! Supports single-node Team Mode (memory or WAL-mode SQLite, zero external
//! dependencies) and multi-replica Fleet Mode (PostgreSQL / Valkey-Redis / NATS),
//! mTLS & OIDC JWT authentication, automatic worktree lease expiration,
//! Slack/Discord/Mattermost webhook alerts, and Prometheus + OpenTelemetry
//! observability.

pub mod auth;
pub mod config;
pub mod grpc;
pub mod http;
pub mod matcher;
pub mod metrics;
pub mod reaper;
pub mod store;
pub mod webhooks;

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tonic::transport::ServerTlsConfig;

use crate::auth::{load_mtls_config, AuthInterceptor, OidcConfig, OidcValidator};
use crate::config::{AuthMode, HubConfig};
use crate::grpc::{HubGrpcService, HubState};
use crate::matcher::HubCollisionMatcher;
use crate::reaper::LeaseReaper;
use crate::store::build_stores;
use crate::webhooks::{WebhookConfig, WebhookDispatcher};

/// Assembled hub runtime components ready to bind listeners and serve traffic.
pub struct HubRuntime {
    pub state: Arc<HubState>,
    pub grpc_service: HubGrpcService,
    pub auth_interceptor: AuthInterceptor,
    pub tls_config: Option<ServerTlsConfig>,
    pub oidc_validator: Option<Arc<OidcValidator>>,
    pub reaper: LeaseReaper,
}

/// Build all hub subsystems from a validated [`HubConfig`].
pub async fn build_runtime(config: &HubConfig) -> anyhow::Result<HubRuntime> {
    config.validate()?;

    let stores = build_stores(config).await?;
    let webhooks = Arc::new(WebhookDispatcher::new(WebhookConfig::from_hub_config(
        config,
    )));

    let (auth_interceptor, tls_config, oidc_validator) = match config.auth_mode {
        AuthMode::None => (AuthInterceptor::none(), None, None),
        AuthMode::Mtls => {
            let cert = config
                .tls_cert
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing --tls-cert"))?;
            let key = config
                .tls_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing --tls-key"))?;
            let ca = config
                .tls_client_ca
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing --tls-client-ca"))?;
            let tls = load_mtls_config(cert, key, ca)?;
            (AuthInterceptor::mtls(), Some(tls), None)
        }
        AuthMode::Oidc => {
            let validator = Arc::new(OidcValidator::new(OidcConfig::from_hub_config(config))?);
            if config.oidc_jwks_url.is_some() {
                let count = validator.refresh_jwks().await?;
                tracing::info!(keys = count, "loaded initial OIDC JWKS keyset");
            }
            (
                AuthInterceptor::oidc(Arc::clone(&validator)),
                None,
                Some(validator),
            )
        }
    };

    let reaper = LeaseReaper::new(
        Arc::clone(&stores.state_store),
        Arc::clone(&stores.pubsub),
        Duration::from_secs(config.reaper_interval_secs),
    );

    let state = Arc::new(HubState {
        mode: config.mode,
        store: stores.state_store,
        pubsub: stores.pubsub,
        audit: stores.audit_store,
        health_check: stores.health_check,
        matcher: HubCollisionMatcher::default(),
        webhooks,
        default_lease_ttl_secs: config.lease_ttl_secs,
        cluster_version: AtomicU64::new(0),
        active_streams: AtomicU64::new(0),
        started_at: Instant::now(),
    });

    let grpc_service = HubGrpcService::new(Arc::clone(&state));

    Ok(HubRuntime {
        state,
        grpc_service,
        auth_interceptor,
        tls_config,
        oidc_validator,
        reaper,
    })
}

/// Spawn background helper tasks (lease reaper and optional JWKS refresher).
pub fn spawn_background_tasks(
    reaper: LeaseReaper,
    oidc_validator: Option<Arc<OidcValidator>>,
    shutdown_rx: watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    let reaper_rx = shutdown_rx.clone();
    handles.push(tokio::spawn(async move {
        reaper.run(reaper_rx).await;
    }));
    if let Some(validator) = oidc_validator {
        handles.push(validator.spawn_refresh_task(shutdown_rx));
    }
    handles
}
