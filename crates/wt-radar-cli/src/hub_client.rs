//! Zero-code gRPC Hub Sync Client connecting `wt-radar` to `wt-radar-hub`.
//!
//! Privacy guarantee: all outbound messages are converted through `wt_radar_proto`'s
//! `From<SyncStateDelta> for pb::SyncDelta` implementation, which strips every
//! local-only plaintext field (`local_path`, `local_branch`, `local_root`, `local_name`)
//! before serialization. Raw source code NEVER leaves the machine.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tonic::metadata::MetadataValue;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::Request;
use tracing::{debug, info, warn};
use wt_radar_proto::pb::hub_broadcast::Payload;
use wt_radar_proto::pb::hub_sync_service_client::HubSyncServiceClient;
use wt_radar_proto::{
    now_unix_ms, pb, CollisionEvent, HubAuthConfig, HubPolicy, SyncStateDelta, WorktreeState,
};

use crate::ipc_server::DaemonState;

/// Configuration for connecting to `wt-radar-hub`.
#[derive(Debug, Clone)]
pub struct HubClientConfig {
    pub endpoint: String,
    pub lease_ttl_secs: u32,
    pub heartbeat_interval_secs: u32,
    pub reconnect_backoff_ms: u64,
    pub max_reconnect_backoff_ms: u64,
    pub auth: HubAuthConfig,
}

impl HubClientConfig {
    /// Build a `HubClientConfig` from `HubPolicy` with an optional CLI `--hub` override.
    pub fn from_policy(policy: &HubPolicy, endpoint_override: Option<&str>) -> Option<Self> {
        let endpoint = endpoint_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                if policy.enabled {
                    policy.endpoint.clone()
                } else {
                    None
                }
            })?;

        Some(Self {
            endpoint,
            lease_ttl_secs: policy.lease_ttl_secs,
            heartbeat_interval_secs: policy.heartbeat_interval_secs.max(1),
            reconnect_backoff_ms: policy.reconnect_backoff_ms.max(100),
            max_reconnect_backoff_ms: policy.max_reconnect_backoff_ms.max(1000),
            auth: policy.auth.clone(),
        })
    }

    /// Resolve the optional OIDC Bearer token from the configured environment variable.
    pub fn resolve_oidc_token(&self) -> Option<String> {
        let env_var = self.auth.oidc_token_env_var.trim();
        if env_var.is_empty() {
            return None;
        }
        std::env::var(env_var)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }
}

/// gRPC client for `wt-radar-hub` supporting mTLS, OIDC Bearer auth, `StreamSync`,
/// `Heartbeat`, `GetClusterState`, and `CheckHealth`.
#[derive(Clone)]
pub struct HubClient {
    config: HubClientConfig,
    sequence: Arc<AtomicU64>,
}

impl HubClient {
    pub fn new(config: HubClientConfig) -> Self {
        Self {
            config,
            sequence: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn config(&self) -> &HubClientConfig {
        &self.config
    }

    /// Build a configured `tonic::transport::Channel` with optional mTLS CA & client identity.
    pub async fn connect_channel(&self) -> Result<Channel> {
        let mut endpoint = Endpoint::from_shared(self.config.endpoint.clone())
            .with_context(|| format!("invalid hub endpoint URL '{}'", self.config.endpoint))?
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Some(Duration::from_secs(30)));

        let tls_needed = self.config.endpoint.starts_with("https://")
            || self.config.auth.ca_cert_path.is_some()
            || self.config.auth.client_cert_path.is_some();

        if tls_needed {
            let tls_cfg = build_tls_config(&self.config.auth)?;
            endpoint = endpoint
                .tls_config(tls_cfg)
                .context("failed to apply TLS/mTLS configuration for hub client")?;
        }

        endpoint.connect().await.with_context(|| {
            format!(
                "failed to connect to wt-radar-hub at {}",
                self.config.endpoint
            )
        })
    }

    /// Attach OIDC `Authorization: Bearer <token>` metadata to a tonic `Request` if configured.
    pub fn attach_auth<T>(&self, mut request: Request<T>) -> Result<Request<T>> {
        if let Some(token) = self.config.resolve_oidc_token() {
            let header = format!("Bearer {token}");
            let value = MetadataValue::try_from(header)
                .context("OIDC token contains invalid gRPC metadata characters")?;
            request.metadata_mut().insert("authorization", value);
        }
        Ok(request)
    }

    /// Convert a local `WorktreeState` into a strictly zero-code `pb::SyncDelta`.
    ///
    /// Local plaintext fields (`local_path`, `local_branch`, `local_root`, `local_name`)
    /// are stripped by `wt_radar_proto`'s `From` conversions.
    pub fn build_zero_code_delta(
        &self,
        state: WorktreeState,
        is_full_snapshot: bool,
        remove_worktree: bool,
    ) -> pb::SyncDelta {
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        let delta = SyncStateDelta {
            repo_hash: state.repo_hash.clone(),
            worktree_id: state.worktree_id.clone(),
            sequence: seq,
            state: if remove_worktree { None } else { Some(state) },
            is_full_snapshot,
            remove_worktree,
            sent_at_ms: now_unix_ms(),
        };
        pb::SyncDelta::from(delta)
    }

    /// Query `CheckHealth` on the hub.
    pub async fn check_health(&self) -> Result<pb::HealthCheckResponse> {
        let channel = self.connect_channel().await?;
        let mut client = HubSyncServiceClient::new(channel);
        let req = self.attach_auth(Request::new(pb::HealthCheckRequest {
            service: "wt_radar.v1.HubSyncService".to_string(),
        }))?;
        let resp = client.check_health(req).await?.into_inner();
        Ok(resp)
    }

    /// Fetch remote peer worktree states for `repo_hash` via `GetClusterState`.
    pub async fn get_cluster_state(&self, repo_hash: &str) -> Result<Vec<WorktreeState>> {
        let channel = self.connect_channel().await?;
        let mut client = HubSyncServiceClient::new(channel);
        let req = self.attach_auth(Request::new(pb::GetClusterStateRequest {
            repo_hash: repo_hash.to_string(),
        }))?;
        let resp = client.get_cluster_state(req).await?.into_inner();
        let mut peers = Vec::with_capacity(resp.worktrees.len());
        for pb_wt in resp.worktrees {
            match WorktreeState::try_from(pb_wt) {
                Ok(wt) => peers.push(wt),
                Err(err) => warn!(error = %err, "skipping malformed remote WorktreeState"),
            }
        }
        Ok(peers)
    }

    /// Renew a single worktree lease TTL via `Heartbeat`.
    pub async fn send_heartbeat(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<pb::HeartbeatAck> {
        let channel = self.connect_channel().await?;
        let mut client = HubSyncServiceClient::new(channel);
        let req = self.attach_auth(Request::new(pb::HeartbeatRequest {
            repo_hash: repo_hash.to_string(),
            worktree_id: worktree_id.to_string(),
            lease_ttl_secs: self.config.lease_ttl_secs,
            client_time_ms: now_unix_ms(),
        }))?;
        let ack = client.heartbeat(req).await?.into_inner();
        Ok(ack)
    }

    /// Run a resilient background sync loop maintaining `StreamSync` and periodic `Heartbeat`s.
    pub async fn run_sync_loop(
        self,
        daemon_state: Arc<DaemonState>,
        mut local_updates_rx: mpsc::Receiver<Vec<WorktreeState>>,
        shutdown: CancellationToken,
    ) {
        let mut backoff_ms = self.config.reconnect_backoff_ms;

        loop {
            if shutdown.is_cancelled() {
                break;
            }

            match self
                .run_single_session(&daemon_state, &mut local_updates_rx, shutdown.clone())
                .await
            {
                Ok(()) => {
                    info!("hub sync session closed cleanly");
                    break;
                }
                Err(err) => {
                    daemon_state.set_hub_connected(false);
                    warn!(
                        endpoint = %self.config.endpoint,
                        error = %err,
                        backoff_ms,
                        "hub sync disconnected; reconnecting with backoff"
                    );
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                    backoff_ms =
                        (backoff_ms.saturating_mul(2)).min(self.config.max_reconnect_backoff_ms);
                }
            }
        }

        daemon_state.set_hub_connected(false);
    }

    async fn run_single_session(
        &self,
        daemon_state: &Arc<DaemonState>,
        local_updates_rx: &mut mpsc::Receiver<Vec<WorktreeState>>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let channel = self.connect_channel().await?;
        let mut stream_client = HubSyncServiceClient::new(channel.clone());
        let mut hb_client = HubSyncServiceClient::new(channel);

        let (tx, rx) = mpsc::channel::<pb::SyncDelta>(64);
        let outbound = ReceiverStream::new(rx);
        let req = self.attach_auth(Request::new(outbound))?;

        let response = stream_client.stream_sync(req).await?;
        let mut inbound = response.into_inner();

        daemon_state.set_hub_connected(true);
        info!(endpoint = %self.config.endpoint, "connected to wt-radar-hub StreamSync");

        // Send initial full snapshots for local worktrees only (never re-upload remote peers).
        let remote_ids: std::collections::HashSet<String> = daemon_state
            .remote_peers
            .read()
            .await
            .iter()
            .map(|p| p.worktree_id.clone())
            .collect();
        let initial_wts: Vec<WorktreeState> = daemon_state
            .snapshot
            .read()
            .await
            .worktrees
            .iter()
            .filter(|w| !remote_ids.contains(&w.worktree_id))
            .cloned()
            .collect();
        let mut local_ids: Vec<(String, String)> = Vec::new();
        for wt in initial_wts {
            local_ids.push((wt.repo_hash.clone(), wt.worktree_id.clone()));
            let wire = self.build_zero_code_delta(wt, true, false);
            tx.send(wire).await?;
        }

        let mut peer_map: HashMap<String, WorktreeState> = HashMap::new();
        let mut hb_interval = tokio::time::interval(Duration::from_secs(u64::from(
            self.config.heartbeat_interval_secs,
        )));
        hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick since we just sent full snapshots.
        hb_interval.tick().await;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    return Ok(());
                }
                _ = hb_interval.tick() => {
                    for (repo_hash, wt_id) in &local_ids {
                        let hb_req = self.attach_auth(Request::new(pb::HeartbeatRequest {
                            repo_hash: repo_hash.clone(),
                            worktree_id: wt_id.clone(),
                            lease_ttl_secs: self.config.lease_ttl_secs,
                            client_time_ms: now_unix_ms(),
                        }))?;
                        if let Err(err) = hb_client.heartbeat(hb_req).await {
                            warn!(worktree = %wt_id, error = %err, "hub heartbeat failed");
                            return Err(err.into());
                        }
                    }
                }
                maybe_wts = local_updates_rx.recv() => {
                    let Some(wts) = maybe_wts else {
                        return Ok(());
                    };
                    local_ids = wts
                        .iter()
                        .map(|w| (w.repo_hash.clone(), w.worktree_id.clone()))
                        .collect();
                    for wt in wts {
                        let wire = self.build_zero_code_delta(wt, false, false);
                        tx.send(wire).await?;
                    }
                }
                maybe_msg = inbound.next() => {
                    match maybe_msg {
                        Some(Ok(broadcast)) => {
                            handle_hub_broadcast(broadcast, &mut peer_map, daemon_state).await;
                        }
                        Some(Err(status)) => {
                            return Err(anyhow::anyhow!("hub stream error: {status}"));
                        }
                        None => {
                            return Err(anyhow::anyhow!("hub stream closed by server"));
                        }
                    }
                }
            }
        }
    }
}

async fn handle_hub_broadcast(
    broadcast: pb::HubBroadcast,
    peer_map: &mut HashMap<String, WorktreeState>,
    daemon_state: &Arc<DaemonState>,
) {
    let Some(payload) = broadcast.payload else {
        return;
    };

    match payload {
        Payload::PeerDelta(delta) => {
            if delta.remove_worktree {
                peer_map.remove(&delta.worktree_id);
            } else if let Some(pb_state) = delta.state {
                match WorktreeState::try_from(pb_state) {
                    Ok(wt) => {
                        peer_map.insert(wt.worktree_id.clone(), wt);
                    }
                    Err(err) => {
                        debug!(error = %err, "ignoring invalid peer_delta WorktreeState");
                    }
                }
            }
            let peers: Vec<WorktreeState> = peer_map.values().cloned().collect();
            let _ = daemon_state.set_remote_peers(peers).await;
        }
        Payload::Expired(expired) => {
            peer_map.remove(&expired.worktree_id);
            let peers: Vec<WorktreeState> = peer_map.values().cloned().collect();
            let _ = daemon_state.set_remote_peers(peers).await;
        }
        Payload::Collision(pb_collision) => {
            if let Ok(collision) = CollisionEvent::try_from(pb_collision) {
                daemon_state.push_collision_event(collision);
            }
        }
        Payload::HeartbeatAck(ack) => {
            debug!(
                worktree = %ack.worktree_id,
                expires_at_ms = ack.lease_expires_at_ms,
                "received hub heartbeat ack"
            );
        }
    }
}

/// Build a `tonic::transport::ClientTlsConfig` from `HubAuthConfig` (CA + optional mTLS client cert/key).
pub fn build_tls_config(auth: &HubAuthConfig) -> Result<ClientTlsConfig> {
    let mut tls = ClientTlsConfig::new().with_native_roots();

    if let Some(ref ca_path) = auth.ca_cert_path {
        let pem = fs::read(ca_path)
            .with_context(|| format!("failed to read hub CA cert at {ca_path}"))?;
        tls = tls.ca_certificate(Certificate::from_pem(pem));
    }

    match (&auth.client_cert_path, &auth.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let cert = fs::read(cert_path)
                .with_context(|| format!("failed to read mTLS client cert at {cert_path}"))?;
            let key = fs::read(key_path)
                .with_context(|| format!("failed to read mTLS client key at {key_path}"))?;
            tls = tls.identity(Identity::from_pem(cert, key));
        }
        (Some(_), None) | (None, Some(_)) => {
            anyhow::bail!(
                "both hub.auth.client_cert_path and hub.auth.client_key_path must be set for mTLS"
            );
        }
        (None, None) => {}
    }

    Ok(tls)
}
