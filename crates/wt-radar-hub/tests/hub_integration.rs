//! End-to-end integration tests for `wt-radar-hub`:
//! - In-process gRPC `StreamSync`, `Heartbeat`, `GetClusterState`, `CheckHealth`
//! - OIDC JWT auth enforcement over gRPC + live JWKS HTTP refresh
//! - HTTP `/metrics`, `/healthz`, `/readyz`, `/api/v1/cluster`
//! - SQLite-backed hub + lease reaper broadcasting `WorktreeExpired` over `StreamSync`

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use tower::ServiceExt;
use wt_radar_hub::auth::{AuthInterceptor, OidcConfig, OidcValidator};
use wt_radar_hub::config::{HubConfig, HubMode, StorageBackend};
use wt_radar_hub::grpc::{HubGrpcService, HubState};
use wt_radar_hub::matcher::HubCollisionMatcher;
use wt_radar_hub::reaper::LeaseReaper;
use wt_radar_hub::store::{
    InMemoryAuditStore, MemoryHealthCheck, SqliteStateStore, StoreHealthCheck,
};
use wt_radar_hub::webhooks::{WebhookConfig, WebhookDispatcher};
use wt_radar_hub::{build_runtime, http, metrics};
use wt_radar_proto::pb::hub_broadcast::Payload;
use wt_radar_proto::pb::hub_sync_service_client::HubSyncServiceClient;
use wt_radar_proto::pb::hub_sync_service_server::HubSyncServiceServer;
use wt_radar_proto::{
    now_unix_ms, pb, ChangeKind, CollisionTier, FileChange, HashedSymbol, InMemoryPubSub,
    InMemoryStateStore, LineRange, SaltedHasher, Severity, StoreError, SymbolKind, SyncStateDelta,
    WorktreeState,
};

async fn spawn_grpc_server(
    grpc_service: HubGrpcService,
    interceptor: AuthInterceptor,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = TcpListenerStream::new(listener);

    let handle = tokio::spawn(async move {
        Server::builder()
            .add_service(HubSyncServiceServer::with_interceptor(
                grpc_service,
                interceptor,
            ))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    (format!("http://{addr}"), handle)
}

fn colliding_worktree(
    hasher: &SaltedHasher,
    repo_hash: &str,
    worktree_id: &str,
    dev: &str,
    hunk: LineRange,
) -> WorktreeState {
    let secret_path = "src/payments/processor.rs";
    let symbol_hash = hasher.hash_symbol(secret_path, SymbolKind::Function, "charge_card");
    let sig_hash = hasher.hash_signature("fn charge_card(amount: u64) -> Result<()>");

    WorktreeState {
        worktree_id: worktree_id.to_string(),
        repo_hash: repo_hash.to_string(),
        branch_hash: hasher.hash_branch(&format!("feat/{worktree_id}")),
        local_branch: Some(format!("feat/{worktree_id}")),
        local_root: Some(format!("/private/{worktree_id}")),
        developer_id: dev.to_string(),
        agent_id: Some("ai-coder".to_string()),
        base_commit_hash: "deadbeef".to_string(),
        changes: vec![FileChange {
            path_hash: hasher.hash_path(secret_path),
            local_path: Some(secret_path.to_string()),
            kind: ChangeKind::Modified,
            hunks: vec![hunk],
            symbols: vec![HashedSymbol {
                symbol_hash,
                kind: SymbolKind::Function,
                range: hunk,
                signature_hash: sig_hash,
                local_name: Some("charge_card".to_string()),
            }],
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: now_unix_ms(),
        }],
        updated_at_ms: now_unix_ms(),
        lease_ttl_secs: 60,
    }
}

#[tokio::test]
async fn e2e_grpc_stream_sync_collisions_and_heartbeat_renewal() {
    let _prom = metrics::init_prometheus();
    let cfg = HubConfig::default();
    let runtime = build_runtime(&cfg).await.unwrap();
    let (endpoint, server_handle) =
        spawn_grpc_server(runtime.grpc_service, runtime.auth_interceptor).await;

    let mut client1 = HubSyncServiceClient::connect(endpoint.clone())
        .await
        .unwrap();
    let mut client2 = HubSyncServiceClient::connect(endpoint.clone())
        .await
        .unwrap();

    let hasher = SaltedHasher::from_salt("org-salt-integration");
    let repo_hash = hasher.hash_repo("git@github.com:acme/payments.git");

    // Open StreamSync for Client 1 and send wt-1 state.
    let (tx1, rx1) = mpsc::channel::<pb::SyncDelta>(16);
    let stream1 = client1
        .stream_sync(ReceiverStream::new(rx1))
        .await
        .unwrap()
        .into_inner();

    let wt1 = colliding_worktree(&hasher, &repo_hash, "wt-1", "alice", LineRange::new(10, 30));
    let delta1 = SyncStateDelta {
        repo_hash: repo_hash.clone(),
        worktree_id: "wt-1".into(),
        sequence: 1,
        state: Some(wt1),
        is_full_snapshot: true,
        remove_worktree: false,
        sent_at_ms: now_unix_ms(),
    };
    tx1.send(delta1.into()).await.unwrap();

    // Wait briefly so Client 1 is registered and subscribed before Client 2 publishes.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Open StreamSync for Client 2 and send colliding wt-2 state.
    let (tx2, rx2) = mpsc::channel::<pb::SyncDelta>(16);
    let stream2 = client2
        .stream_sync(ReceiverStream::new(rx2))
        .await
        .unwrap()
        .into_inner();

    let wt2 = colliding_worktree(&hasher, &repo_hash, "wt-2", "bob", LineRange::new(20, 40));
    let delta2 = SyncStateDelta {
        repo_hash: repo_hash.clone(),
        worktree_id: "wt-2".into(),
        sequence: 1,
        state: Some(wt2),
        is_full_snapshot: true,
        remove_worktree: false,
        sent_at_ms: now_unix_ms(),
    };
    tx2.send(delta2.into()).await.unwrap();

    // Both clients must receive a Collision HubBroadcast (Client 1 may first receive PeerDelta).
    let wait_for_collision = |mut stream: tonic::Streaming<pb::HubBroadcast>| async move {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let msg = tokio::time::timeout(Duration::from_secs(2), stream.message())
                .await
                .expect("stream timeout")
                .expect("stream status ok")
                .expect("stream stayed open");
            if let Some(Payload::Collision(ev)) = msg.payload {
                return (ev, stream);
            }
        }
        panic!("did not receive collision broadcast within timeout");
    };

    let (ev1, _s1) = wait_for_collision(stream1).await;
    let (ev2, _s2) = wait_for_collision(stream2).await;

    for ev in [&ev1, &ev2] {
        assert_eq!(ev.repo_hash, repo_hash);
        assert_eq!(ev.tier, pb::CollisionTier::Tier3AstSemantic as i32);
        assert!(!ev.overlapping_ranges.is_empty());
        assert!(!ev.overlapping_symbol_hashes.is_empty());
        // Zero-code privacy check on broadcast summary.
        assert!(!ev.summary.contains("processor.rs"));
        assert!(!ev.summary.contains("charge_card"));
    }

    // Heartbeat extends lease on wt-1.
    let hb = client1
        .heartbeat(pb::HeartbeatRequest {
            repo_hash: repo_hash.clone(),
            worktree_id: "wt-1".into(),
            lease_ttl_secs: 120,
            client_time_ms: now_unix_ms(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(hb.worktree_id, "wt-1");
    assert!(hb.lease_expires_at_ms > now_unix_ms() + 60_000);

    // Heartbeat for unknown worktree returns NotFound.
    let hb_err = client1
        .heartbeat(pb::HeartbeatRequest {
            repo_hash: repo_hash.clone(),
            worktree_id: "wt-nonexistent".into(),
            lease_ttl_secs: 60,
            client_time_ms: now_unix_ms(),
        })
        .await
        .unwrap_err();
    assert_eq!(hb_err.code(), tonic::Code::NotFound);

    // GetClusterState reports both worktrees and the active collision.
    let cluster = client1
        .get_cluster_state(pb::GetClusterStateRequest {
            repo_hash: repo_hash.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(cluster.worktrees.len(), 2);
    assert_eq!(cluster.active_collisions.len(), 1);

    // CheckHealth reports SERVING and 2 active worktrees.
    let health = client1
        .check_health(pb::HealthCheckRequest {
            service: "wt_radar.v1.HubSyncService".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        health.status,
        pb::health_check_response::ServingStatus::Serving as i32
    );
    assert_eq!(health.active_worktrees, 2);
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));

    drop(tx1);
    drop(tx2);
    server_handle.abort();
}

#[tokio::test]
async fn e2e_grpc_oidc_auth_enforcement_and_jwks_refresh() {
    #[derive(Serialize)]
    struct Claims {
        sub: String,
        iss: String,
        aud: String,
        exp: usize,
    }

    let secret = "integration-test-hs256-secret";
    let cfg = HubConfig {
        auth_mode: wt_radar_hub::config::AuthMode::Oidc,
        oidc_issuer: Some("https://auth.example.internal".into()),
        oidc_audience: Some("wt-radar-hub".into()),
        oidc_hs256_secret: Some(secret.into()),
        ..Default::default()
    };

    let runtime = build_runtime(&cfg).await.unwrap();
    let (endpoint, server_handle) =
        spawn_grpc_server(runtime.grpc_service, runtime.auth_interceptor).await;

    let mut client = HubSyncServiceClient::connect(endpoint).await.unwrap();

    // 1. Missing token -> Unauthenticated
    let err = client
        .check_health(pb::HealthCheckRequest { service: "".into() })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);

    // 2. Expired token -> Unauthenticated
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after unix epoch")
        .as_secs() as i64;
    let expired_token = encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            sub: "dev-1".into(),
            iss: "https://auth.example.internal".into(),
            aud: "wt-radar-hub".into(),
            exp: (now - 120) as usize,
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();
    let mut req = Request::new(pb::HealthCheckRequest { service: "".into() });
    req.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {expired_token}")).unwrap(),
    );
    assert_eq!(
        client.check_health(req).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );

    // 3. Wrong audience -> Unauthenticated
    let wrong_aud_token = encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            sub: "dev-1".into(),
            iss: "https://auth.example.internal".into(),
            aud: "other-audience".into(),
            exp: (now + 300) as usize,
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();
    let mut req = Request::new(pb::HealthCheckRequest { service: "".into() });
    req.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {wrong_aud_token}")).unwrap(),
    );
    assert_eq!(
        client.check_health(req).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );

    // 4. Valid token -> Accepted
    let valid_token = encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            sub: "dev-1".into(),
            iss: "https://auth.example.internal".into(),
            aud: "wt-radar-hub".into(),
            exp: (now + 300) as usize,
        },
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap();
    let mut req = Request::new(pb::HealthCheckRequest { service: "".into() });
    req.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {valid_token}")).unwrap(),
    );
    let resp = client.check_health(req).await.unwrap().into_inner();
    assert_eq!(
        resp.status,
        pb::health_check_response::ServingStatus::Serving as i32
    );

    // 5. Verify live JWKS refresh against an in-process mock JWKS HTTP endpoint.
    let jwks_app = Router::new().route(
        "/.well-known/jwks.json",
        get(|| async { Json(serde_json::json!({ "keys": [] })) }),
    );
    let jwks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jwks_addr = jwks_listener.local_addr().unwrap();
    let jwks_server = tokio::spawn(async move {
        axum::serve(jwks_listener, jwks_app).await.unwrap();
    });

    let jwks_validator = OidcValidator::new(OidcConfig {
        issuer: None,
        audience: None,
        jwks_url: Some(format!("http://{jwks_addr}/.well-known/jwks.json")),
        hs256_secret: None,
        jwks_refresh_interval: Duration::from_secs(60),
    })
    .unwrap();
    assert_eq!(jwks_validator.refresh_jwks().await.unwrap(), 0);

    jwks_server.abort();
    server_handle.abort();
}

#[tokio::test]
async fn http_observability_endpoints_healthz_readyz_metrics_and_cluster_api() {
    let prometheus = metrics::init_prometheus();
    // Touch all metrics so every metric family appears in Prometheus output.
    metrics::set_active_worktrees(1);
    metrics::set_active_streams(1);
    metrics::inc_collision(CollisionTier::Tier2Hunk, Severity::Warn);
    metrics::inc_sync_deltas();
    metrics::observe_sync_latency(Duration::from_millis(2));
    metrics::inc_leases_expired(1);
    metrics::inc_webhook_delivery("slack", "success");

    let store = Arc::new(InMemoryStateStore::new());
    let hasher = SaltedHasher::from_salt("http-test-salt");
    let repo_hash = hasher.hash_repo("git@github.com:acme/api.git");
    store
        .upsert_worktree_with_ttl(
            colliding_worktree(
                &hasher,
                &repo_hash,
                "wt-http-1",
                "alice",
                LineRange::new(1, 5),
            ),
            Duration::from_secs(60),
        )
        .await;

    let hub_state = Arc::new(HubState {
        mode: HubMode::Team,
        store: store.clone(),
        pubsub: Arc::new(InMemoryPubSub::new(64)),
        audit: Arc::new(InMemoryAuditStore::default()),
        health_check: Arc::new(MemoryHealthCheck),
        matcher: HubCollisionMatcher::default(),
        webhooks: Arc::new(WebhookDispatcher::new(WebhookConfig::default())),
        default_lease_ttl_secs: 60,
        cluster_version: AtomicU64::new(3),
        active_streams: AtomicU64::new(2),
        started_at: Instant::now(),
    });

    let app = http::router(Arc::clone(&hub_state), prometheus.clone());

    // GET /healthz
    let resp = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));

    // GET /readyz (healthy)
    let resp = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ready");
    assert_eq!(json["storage"], "memory");

    // GET /api/v1/cluster
    let resp = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/api/v1/cluster")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body_text = String::from_utf8(body.to_vec()).unwrap();
    let json: Value = serde_json::from_str(&body_text).unwrap();
    assert_eq!(json["active_worktrees"], 1);
    assert_eq!(json["active_streams"], 2);
    assert_eq!(json["active_repo_count"], 1);
    assert_eq!(json["active_repo_hashes"][0], repo_hash);
    assert!(!body_text.contains("processor.rs"));
    assert!(!body_text.contains("charge_card"));

    // GET /metrics
    let resp = app
        .oneshot(
            HttpRequest::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    for expected in [
        metrics::METRIC_ACTIVE_WORKTREES,
        metrics::METRIC_ACTIVE_STREAMS,
        metrics::METRIC_COLLISIONS_TOTAL,
        metrics::METRIC_SYNC_DELTAS_TOTAL,
        metrics::METRIC_SYNC_LATENCY_SECONDS,
        metrics::METRIC_LEASES_EXPIRED_TOTAL,
        metrics::METRIC_WEBHOOK_DELIVERIES_TOTAL,
    ] {
        assert!(
            metrics_text.contains(expected),
            "missing metric {expected} in /metrics output:\n{metrics_text}"
        );
    }

    // GET /readyz when store health check fails -> 503 Service Unavailable
    struct FailingHealthCheck;
    #[async_trait]
    impl StoreHealthCheck for FailingHealthCheck {
        async fn check_ready(&self) -> Result<(), StoreError> {
            Err(StoreError::Backend("db unreachable".into()))
        }
        fn backend_name(&self) -> &'static str {
            "postgres"
        }
    }

    let unhealthy_hub = Arc::new(HubState {
        mode: HubMode::Fleet,
        store,
        pubsub: Arc::new(InMemoryPubSub::new(16)),
        audit: Arc::new(InMemoryAuditStore::default()),
        health_check: Arc::new(FailingHealthCheck),
        matcher: HubCollisionMatcher::default(),
        webhooks: Arc::new(WebhookDispatcher::new(WebhookConfig::default())),
        default_lease_ttl_secs: 60,
        cluster_version: AtomicU64::new(0),
        active_streams: AtomicU64::new(0),
        started_at: Instant::now(),
    });
    let unhealthy_app = http::router(unhealthy_hub, prometheus);
    let resp = unhealthy_app
        .oneshot(
            HttpRequest::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn e2e_sqlite_hub_reaper_broadcasts_worktree_expired_over_stream_sync() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("reaper-test.db");

    let cfg = HubConfig {
        storage: StorageBackend::Sqlite,
        sqlite_path: db_path.clone(),
        lease_ttl_secs: 1,
        reaper_interval_secs: 1,
        ..Default::default()
    };

    let runtime = build_runtime(&cfg).await.unwrap();
    let sqlite_direct = SqliteStateStore::open(&db_path, 60).unwrap();
    let (endpoint, server_handle) =
        spawn_grpc_server(runtime.grpc_service, runtime.auth_interceptor).await;

    let mut client = HubSyncServiceClient::connect(endpoint).await.unwrap();
    let (tx, rx) = mpsc::channel::<pb::SyncDelta>(8);
    let mut stream = client
        .stream_sync(ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();

    let hasher = SaltedHasher::from_salt("reaper-salt");
    let repo_hash = hasher.hash_repo("git@github.com:acme/reaper.git");

    // Register a long-lived subscriber worktree via StreamSync.
    let wt_alive = colliding_worktree(
        &hasher,
        &repo_hash,
        "wt-alive",
        "alice",
        LineRange::new(1, 2),
    );
    tx.send(
        SyncStateDelta {
            repo_hash: repo_hash.clone(),
            worktree_id: "wt-alive".into(),
            sequence: 1,
            state: Some(wt_alive),
            is_full_snapshot: true,
            remove_worktree: false,
            sent_at_ms: now_unix_ms(),
        }
        .into(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Insert a short-lived peer directly into the shared WAL SQLite database (50ms TTL).
    let wt_short = colliding_worktree(
        &hasher,
        &repo_hash,
        "wt-ephemeral",
        "bob",
        LineRange::new(99, 100),
    );
    sqlite_direct
        .upsert_worktree_with_ttl_ms(wt_short, 50)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(90)).await;

    // Trigger a single reaper sweep and verify the StreamSync client receives WorktreeExpired.
    let reaper = LeaseReaper::new(
        Arc::clone(&runtime.state.store),
        Arc::clone(&runtime.state.pubsub),
        Duration::from_secs(5),
    );
    let evicted = reaper.reap_once().await.unwrap();
    assert_eq!(
        evicted,
        vec![(repo_hash.clone(), "wt-ephemeral".to_string())]
    );

    let msg = tokio::time::timeout(Duration::from_secs(2), stream.message())
        .await
        .expect("timeout waiting for expired broadcast")
        .expect("stream status ok")
        .expect("stream open");

    match msg.payload {
        Some(Payload::Expired(exp)) => {
            assert_eq!(exp.repo_hash, repo_hash);
            assert_eq!(exp.worktree_id, "wt-ephemeral");
            assert!(exp.expired_at_ms > 0);
        }
        other => panic!("expected WorktreeExpired broadcast, got {other:?}"),
    }

    drop(tx);
    server_handle.abort();
}
