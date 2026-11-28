//! Stateless gRPC `HubSyncService` implementation (`tonic`).
//!
//! Enforces the zero-code privacy invariant: processes ONLY salted BLAKE3 hashes
//! (`repo_hash`, `path_hash`, `symbol_hash`, `signature_hash`) and numeric `LineRange`s.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use futures::Stream;
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tonic::{Request, Response, Status, Streaming};
use wt_radar_proto::pb;
use wt_radar_proto::pb::hub_broadcast::Payload;
use wt_radar_proto::pb::hub_sync_service_server::HubSyncService;
use wt_radar_proto::{
    now_unix_ms, BusMessage, PubSubBus, StateStore, StoreError, SyncStateDelta,
};

use crate::auth::AuthenticatedIdentity;
use crate::config::HubMode;
use crate::matcher::{sanitize_worktree_state, short_hash, HubCollisionMatcher};
use crate::metrics;
use crate::store::{AuditRecord, HubAuditStore, StoreHealthCheck};
use crate::webhooks::WebhookDispatcher;

/// Shared runtime state backing both the gRPC service and HTTP observability server.
pub struct HubState {
    pub mode: HubMode,
    pub store: Arc<dyn StateStore>,
    pub pubsub: Arc<dyn PubSubBus>,
    pub audit: Arc<dyn HubAuditStore>,
    pub health_check: Arc<dyn StoreHealthCheck>,
    pub matcher: HubCollisionMatcher,
    pub webhooks: Arc<WebhookDispatcher>,
    pub default_lease_ttl_secs: u32,
    pub cluster_version: AtomicU64,
    pub active_streams: AtomicU64,
    pub started_at: Instant,
}

impl HubState {
    pub fn next_cluster_version(&self) -> u64 {
        self.cluster_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_cluster_version(&self) -> u64 {
        self.cluster_version.load(Ordering::SeqCst)
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// RAII guard ensuring `active_streams` and Prometheus gauge decrement on stream drop.
struct ActiveStreamGuard {
    state: Arc<HubState>,
}

impl ActiveStreamGuard {
    fn new(state: Arc<HubState>) -> Self {
        let count = state.active_streams.fetch_add(1, Ordering::SeqCst) + 1;
        metrics::set_active_streams(count);
        Self { state }
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        let prev = self.state.active_streams.fetch_sub(1, Ordering::SeqCst);
        let next = prev.saturating_sub(1);
        metrics::set_active_streams(next);
    }
}

/// Tonic gRPC handler implementing [`HubSyncService`].
#[derive(Clone)]
pub struct HubGrpcService {
    state: Arc<HubState>,
}

impl HubGrpcService {
    pub fn new(state: Arc<HubState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl HubSyncService for HubGrpcService {
    type StreamSyncStream =
        Pin<Box<dyn Stream<Item = Result<pb::HubBroadcast, Status>> + Send + 'static>>;

    #[tracing::instrument(skip(self, request), name = "grpc.stream_sync")]
    async fn stream_sync(
        &self,
        request: Request<Streaming<pb::SyncDelta>>,
    ) -> Result<Response<Self::StreamSyncStream>, Status> {
        let actor_id = request
            .extensions()
            .get::<AuthenticatedIdentity>()
            .map(|id| id.subject.clone());

        let mut inbound = request.into_inner();
        let state = Arc::clone(&self.state);
        let (outbound_tx, outbound_rx) = mpsc::channel::<Result<pb::HubBroadcast, Status>>(256);

        tokio::spawn(async move {
            let _stream_guard = ActiveStreamGuard::new(Arc::clone(&state));
            let owned_worktrees: Arc<RwLock<HashSet<String>>> =
                Arc::new(RwLock::new(HashSet::new()));
            let mut subscribed_repos: HashSet<String> = HashSet::new();
            let mut forwarders: Vec<JoinHandle<()>> = Vec::new();

            while let Some(item) = inbound.next().await {
                let started = Instant::now();
                let wire_delta = match item {
                    Ok(delta) => delta,
                    Err(status) => {
                        tracing::debug!(code = ?status.code(), "client stream terminated");
                        break;
                    }
                };

                if wire_delta.repo_hash.trim().is_empty()
                    || wire_delta.worktree_id.trim().is_empty()
                {
                    let _ = outbound_tx
                        .send(Err(Status::invalid_argument(
                            "repo_hash and worktree_id are required",
                        )))
                        .await;
                    continue;
                }

                let mut delta = match SyncStateDelta::try_from(wire_delta) {
                    Ok(d) => d,
                    Err(err) => {
                        let _ = outbound_tx
                            .send(Err(Status::invalid_argument(format!(
                                "invalid SyncDelta payload: {err}"
                            ))))
                            .await;
                        continue;
                    }
                };

                // Record owned worktree_id before subscribing so self-deltas are not echoed back.
                {
                    let mut owned = owned_worktrees.write().await;
                    owned.insert(delta.worktree_id.clone());
                }

                // Subscribe to this repository's pub/sub topic BEFORE publishing so the
                // sender immediately receives collision events triggered by its own delta.
                if subscribed_repos.insert(delta.repo_hash.clone()) {
                    match state.pubsub.subscribe(&delta.repo_hash).await {
                        Ok(mut bus_rx) => {
                            let tx_clone = outbound_tx.clone();
                            let owned_clone = Arc::clone(&owned_worktrees);
                            let state_clone = Arc::clone(&state);
                            let repo_for_log = delta.repo_hash.clone();
                            let handle = tokio::spawn(async move {
                                loop {
                                    match bus_rx.recv().await {
                                        Ok(msg) => {
                                            if let BusMessage::Delta(ref d) = msg {
                                                if owned_clone.read().await.contains(&d.worktree_id)
                                                {
                                                    continue;
                                                }
                                            }
                                            let broadcast = bus_message_to_broadcast(
                                                msg,
                                                state_clone.current_cluster_version(),
                                            );
                                            if tx_clone.send(Ok(broadcast)).await.is_err() {
                                                break;
                                            }
                                        }
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(
                                            skipped,
                                        )) => {
                                            tracing::warn!(
                                                repo_hash = short_hash(&repo_for_log),
                                                skipped,
                                                "stream subscriber lagged behind pub/sub bus"
                                            );
                                        }
                                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                            break;
                                        }
                                    }
                                }
                            });
                            forwarders.push(handle);
                        }
                        Err(err) => {
                            tracing::error!(
                                repo_hash = short_hash(&delta.repo_hash),
                                error = %err,
                                "failed to subscribe to pubsub bus"
                            );
                            let _ = outbound_tx
                                .send(Err(Status::internal("failed to subscribe to repo topic")))
                                .await;
                            break;
                        }
                    }
                }

                metrics::inc_sync_deltas();

                if delta.remove_worktree {
                    if let Err(err) = state
                        .store
                        .remove_worktree(&delta.repo_hash, &delta.worktree_id)
                        .await
                    {
                        tracing::error!(error = %err, "failed to remove worktree from store");
                    } else {
                        state.next_cluster_version();
                        let _ = state
                            .pubsub
                            .publish(&delta.repo_hash, BusMessage::Delta(delta.clone()))
                            .await;
                    }
                } else if let Some(mut wt_state) = delta.state.take() {
                    wt_state.repo_hash = delta.repo_hash.clone();
                    wt_state.worktree_id = delta.worktree_id.clone();
                    if wt_state.lease_ttl_secs == 0 {
                        wt_state.lease_ttl_secs = state.default_lease_ttl_secs;
                    }
                    sanitize_worktree_state(&mut wt_state);

                    if let Err(err) = state.store.upsert_worktree(wt_state.clone()).await {
                        tracing::error!(error = %err, "failed to upsert worktree state");
                        let _ = outbound_tx
                            .send(Err(Status::internal("failed to persist worktree state")))
                            .await;
                        continue;
                    }

                    delta.state = Some(wt_state.clone());
                    state.next_cluster_version();

                    if let Err(err) = state
                        .pubsub
                        .publish(&delta.repo_hash, BusMessage::Delta(delta.clone()))
                        .await
                    {
                        tracing::warn!(error = %err, "failed to publish delta to pubsub");
                    }

                    // Run hub-side cross-workstation collision matching.
                    match state.store.list_worktrees(&wt_state.repo_hash).await {
                        Ok(peers) => {
                            let collisions = state.matcher.detect(&wt_state, &peers);
                            for collision in collisions {
                                metrics::inc_collision(collision.tier, collision.severity);

                                if let Err(err) = state.audit.record_collision(&collision).await {
                                    tracing::warn!(error = %err, "failed to record collision");
                                }

                                let _ = state
                                    .audit
                                    .record_audit(&AuditRecord {
                                        event_type: "collision_detected".to_string(),
                                        repo_hash: collision.repo_hash.clone(),
                                        worktree_id: Some(collision.local_worktree_id.clone()),
                                        actor_id: actor_id.clone(),
                                        detail_json: serde_json::json!({
                                            "event_id": collision.event_id,
                                            "path_hash": short_hash(&collision.path_hash),
                                            "tier": collision.tier.to_string(),
                                            "severity": collision.severity.to_string(),
                                            "remote_worktree_id": collision.remote_worktree_id,
                                        })
                                        .to_string(),
                                        created_at_ms: collision.detected_at_ms,
                                    })
                                    .await;

                                if let Err(err) = state
                                    .pubsub
                                    .publish(
                                        &collision.repo_hash,
                                        BusMessage::Collision(collision.clone()),
                                    )
                                    .await
                                {
                                    tracing::warn!(
                                        error = %err,
                                        "failed to broadcast collision event"
                                    );
                                }

                                if state.webhooks.is_enabled() {
                                    let dispatcher = Arc::clone(&state.webhooks);
                                    let event_clone = collision.clone();
                                    tokio::spawn(async move {
                                        let _ = dispatcher.dispatch(&event_clone).await;
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "failed to list peers for matching");
                        }
                    }
                }

                if let Ok(all) = state.store.list_all_worktrees().await {
                    metrics::set_active_worktrees(all.len());
                }
                metrics::observe_sync_latency(started.elapsed());
            }

            for handle in forwarders {
                handle.abort();
            }
        });

        let stream = ReceiverStream::new(outbound_rx);
        Ok(Response::new(Box::pin(stream)))
    }

    #[tracing::instrument(skip(self, request), name = "grpc.heartbeat")]
    async fn heartbeat(
        &self,
        request: Request<pb::HeartbeatRequest>,
    ) -> Result<Response<pb::HeartbeatAck>, Status> {
        let req = request.into_inner();
        if req.repo_hash.trim().is_empty() || req.worktree_id.trim().is_empty() {
            return Err(Status::invalid_argument(
                "repo_hash and worktree_id are required",
            ));
        }

        let ttl_secs = if req.lease_ttl_secs > 0 {
            req.lease_ttl_secs
        } else {
            self.state.default_lease_ttl_secs
        };

        let lease_expires_at_ms = self
            .state
            .store
            .renew_lease(&req.repo_hash, &req.worktree_id, ttl_secs)
            .await
            .map_err(|err| match err {
                StoreError::NotFound { .. } => {
                    Status::not_found("worktree lease not found or already expired")
                }
                StoreError::Backend(msg) => Status::internal(msg),
            })?;

        Ok(Response::new(pb::HeartbeatAck {
            repo_hash: req.repo_hash,
            worktree_id: req.worktree_id,
            lease_expires_at_ms,
            server_time_ms: now_unix_ms(),
        }))
    }

    #[tracing::instrument(skip(self, request), name = "grpc.get_cluster_state")]
    async fn get_cluster_state(
        &self,
        request: Request<pb::GetClusterStateRequest>,
    ) -> Result<Response<pb::GetClusterStateResponse>, Status> {
        let req = request.into_inner();
        if req.repo_hash.trim().is_empty() {
            return Err(Status::invalid_argument("repo_hash is required"));
        }

        let worktrees = self
            .state
            .store
            .list_worktrees(&req.repo_hash)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        let active_collisions = self.state.matcher.detect_all(&worktrees);

        Ok(Response::new(pb::GetClusterStateResponse {
            repo_hash: req.repo_hash,
            cluster_version: self.state.current_cluster_version(),
            worktrees: worktrees.into_iter().map(Into::into).collect(),
            active_collisions: active_collisions.into_iter().map(Into::into).collect(),
            server_time_ms: now_unix_ms(),
        }))
    }

    #[tracing::instrument(skip(self, _request), name = "grpc.check_health")]
    async fn check_health(
        &self,
        _request: Request<pb::HealthCheckRequest>,
    ) -> Result<Response<pb::HealthCheckResponse>, Status> {
        let ready = self.state.health_check.check_ready().await.is_ok();
        let active_worktrees = self
            .state
            .store
            .list_all_worktrees()
            .await
            .map(|w| w.len() as u64)
            .unwrap_or(0);

        let status = if ready {
            pb::health_check_response::ServingStatus::Serving
        } else {
            pb::health_check_response::ServingStatus::NotServing
        };

        Ok(Response::new(pb::HealthCheckResponse {
            status: status as i32,
            version: env!("CARGO_PKG_VERSION").to_string(),
            active_worktrees,
            uptime_secs: self.state.uptime_secs(),
        }))
    }
}

fn bus_message_to_broadcast(msg: BusMessage, cluster_version: u64) -> pb::HubBroadcast {
    let server_time_ms = now_unix_ms();
    match msg {
        BusMessage::Delta(delta) => pb::HubBroadcast {
            repo_hash: delta.repo_hash.clone(),
            cluster_version,
            payload: Some(Payload::PeerDelta(delta.into())),
            server_time_ms,
        },
        BusMessage::Collision(collision) => pb::HubBroadcast {
            repo_hash: collision.repo_hash.clone(),
            cluster_version,
            payload: Some(Payload::Collision(collision.into())),
            server_time_ms,
        },
        BusMessage::WorktreeExpired {
            repo_hash,
            worktree_id,
            expired_at_ms,
        } => pb::HubBroadcast {
            repo_hash: repo_hash.clone(),
            cluster_version,
            payload: Some(Payload::Expired(pb::WorktreeExpired {
                repo_hash,
                worktree_id,
                expired_at_ms,
            })),
            server_time_ms,
        },
    }
}
