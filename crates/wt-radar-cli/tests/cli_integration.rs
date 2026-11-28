//! Comprehensive unit & async integration tests for `wt-radar-cli`:
//! - CLI argument parsing
//! - Table, JSON, SARIF 2.1.0, and shell prompt formatters
//! - Unix socket NDJSON IPC server & client (`Ping`, `GetStatus`, `CheckFile`, `Subscribe`)
//! - Zero-code Hub gRPC sync client (privacy stripping + live mock gRPC RPCs)
//! - Native `rmcp` MCP server (`check_collision` allow/warn/block, tools, Streamable HTTP)
//! - Interactive `ratatui` TUI rendering via `TestBackend`

use std::pin::Pin;
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use clap::Parser;
use crossterm::event::KeyCode;
use futures::Stream;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use rmcp::ServerHandler;
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};
use wt_radar_cli::cli::{Cli, CliSeverity, Command, McpTransport, OutputFormat, PromptFormat};
use wt_radar_cli::engine::{EngineBackend, LocalFallbackEngine, ScanSnapshot};
use wt_radar_cli::hub_client::{HubClient, HubClientConfig};
#[cfg(unix)]
use wt_radar_cli::ipc_server::{DaemonState, IpcClient, IpcServer};
use wt_radar_cli::mcp::{
    build_http_router, AgentAction, CheckCollisionParams, McpServerState, WtRadarMcpServer,
};
use wt_radar_cli::output::{
    render_json, render_prompt, render_sarif, render_table, should_fail, SARIF_SCHEMA_URL,
    SARIF_VERSION,
};
use wt_radar_cli::tui::{render_app, ActivePane, TuiAction, TuiState};
use wt_radar_proto::pb::hub_sync_service_server::{HubSyncService, HubSyncServiceServer};
use wt_radar_proto::{
    now_unix_ms, pb, ChangeKind, CollisionEvent, FileChange, HashedSymbol, HubAuthConfig,
    HubPolicy, LineRange, PolicyConfig, SaltedHasher, Severity, SymbolKind, WorktreeState,
};
#[cfg(unix)]
use wt_radar_proto::{CollisionTier, IpcEvent, IpcResponse, PROTOCOL_VERSION};

fn build_fixture_engine() -> (TempDir, Arc<LocalFallbackEngine>) {
    let dir = TempDir::new().expect("tempdir");
    let policy = PolicyConfig::default();
    let engine = LocalFallbackEngine::with_policy(dir.path().to_path_buf(), policy).unwrap();
    let hasher = engine.hasher().clone();
    let repo_hash = engine.repo_hash().to_string();
    let now = now_unix_ms();

    let sym_hash = hasher.hash_symbol("src/auth.rs", SymbolKind::Function, "verify_token");
    let sig_hash = hasher.hash_signature("pub fn verify_token(tok: &str) -> bool");

    let wt_local = WorktreeState {
        worktree_id: "wt-agent-a".into(),
        repo_hash: repo_hash.clone(),
        branch_hash: hasher.hash_branch("feat/auth-refactor"),
        local_branch: Some("feat/auth-refactor".into()),
        local_root: Some(dir.path().to_string_lossy().to_string()),
        developer_id: "alice".into(),
        agent_id: Some("claude-code".into()),
        base_commit_hash: "aaaa1111".into(),
        changes: vec![
            FileChange {
                path_hash: hasher.hash_path("Cargo.lock"),
                local_path: Some("Cargo.lock".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(10, 25)],
                symbols: vec![],
                is_critical_asset: true,
                critical_rule_id: Some("builtin:lockfile:cargo".into()),
                modified_at_ms: now,
            },
            FileChange {
                path_hash: hasher.hash_path("src/auth.rs"),
                local_path: Some("src/auth.rs".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(40, 65)],
                symbols: vec![HashedSymbol {
                    symbol_hash: sym_hash.clone(),
                    kind: SymbolKind::Function,
                    range: LineRange::new(42, 60),
                    signature_hash: sig_hash.clone(),
                    local_name: Some("verify_token".into()),
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: now,
            },
            FileChange {
                path_hash: hasher.hash_path("src/utils.rs"),
                local_path: Some("src/utils.rs".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(5, 10)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: now,
            },
        ],
        updated_at_ms: now,
        lease_ttl_secs: 60,
    };

    let wt_peer = WorktreeState {
        worktree_id: "wt-agent-b".into(),
        repo_hash,
        branch_hash: hasher.hash_branch("fix/oauth-scopes"),
        local_branch: Some("fix/oauth-scopes".into()),
        local_root: Some("/tmp/wt-agent-b".into()),
        developer_id: "bob".into(),
        agent_id: Some("cursor".into()),
        base_commit_hash: "aaaa1111".into(),
        changes: vec![
            FileChange {
                path_hash: hasher.hash_path("Cargo.lock"),
                local_path: Some("Cargo.lock".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(12, 30)],
                symbols: vec![],
                is_critical_asset: true,
                critical_rule_id: Some("builtin:lockfile:cargo".into()),
                modified_at_ms: now,
            },
            FileChange {
                path_hash: hasher.hash_path("src/auth.rs"),
                local_path: Some("src/auth.rs".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(50, 72)],
                symbols: vec![HashedSymbol {
                    symbol_hash: sym_hash,
                    kind: SymbolKind::Function,
                    range: LineRange::new(42, 60),
                    signature_hash: sig_hash,
                    local_name: Some("verify_token".into()),
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: now,
            },
            FileChange {
                path_hash: hasher.hash_path("src/utils.rs"),
                local_path: Some("src/utils.rs".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(200, 215)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: now,
            },
        ],
        updated_at_ms: now,
        lease_ttl_secs: 60,
    };

    let engine = Arc::new(engine.with_worktrees(vec![wt_local, wt_peer]));
    (dir, engine)
}

// ---------------------------------------------------------------------------
// 1. CLI Argument Parsing Tests
// ---------------------------------------------------------------------------

#[test]
fn cli_parses_all_subcommands_and_flags() {
    let status = Cli::try_parse_from([
        "wt-radar",
        "status",
        "--path",
        "/tmp/repo",
        "--sarif",
        "--severity",
        "warn",
        "--fail-on",
        "block",
        "--hub",
        "https://hub.example.internal:50051",
    ])
    .unwrap();
    match status.command {
        Command::Status(args) => {
            assert_eq!(args.effective_format(), OutputFormat::Sarif);
            assert_eq!(args.severity, Some(CliSeverity::Warn));
            assert_eq!(args.fail_on, Some(CliSeverity::Block));
            assert_eq!(
                args.hub.as_deref(),
                Some("https://hub.example.internal:50051")
            );
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let check = Cli::try_parse_from([
        "wt-radar",
        "check",
        "Cargo.lock",
        "--json",
        "--socket",
        "/tmp/test.sock",
    ])
    .unwrap();
    match check.command {
        Command::Check(args) => {
            assert_eq!(args.file.to_str(), Some("Cargo.lock"));
            assert!(args.json);
        }
        other => panic!("expected Check, got {other:?}"),
    }

    let watch = Cli::try_parse_from([
        "wt-radar",
        "watch",
        "--metrics-addr",
        "127.0.0.1:9108",
        "--interval-ms",
        "500",
    ])
    .unwrap();
    match watch.command {
        Command::Watch(args) => {
            assert_eq!(args.interval_ms, 500);
            assert_eq!(args.metrics_addr.unwrap().to_string(), "127.0.0.1:9108");
        }
        other => panic!("expected Watch, got {other:?}"),
    }

    let prompt =
        Cli::try_parse_from(["wt-radar", "prompt", "--format", "tmux", "--quiet-clean"]).unwrap();
    match prompt.command {
        Command::Prompt(args) => {
            assert_eq!(args.format, PromptFormat::Tmux);
            assert!(args.quiet_clean);
        }
        other => panic!("expected Prompt, got {other:?}"),
    }

    let mcp = Cli::try_parse_from([
        "wt-radar",
        "mcp",
        "--transport",
        "http",
        "--bind",
        "127.0.0.1:3849",
    ])
    .unwrap();
    match mcp.command {
        Command::Mcp(args) => {
            assert_eq!(args.transport, McpTransport::Http);
            assert_eq!(args.bind.to_string(), "127.0.0.1:3849");
        }
        other => panic!("expected Mcp, got {other:?}"),
    }

    let tui = Cli::try_parse_from(["wt-radar", "tui", "--path", "/tmp/repo"]).unwrap();
    assert!(matches!(tui.command, Command::Tui(_)));

    let init = Cli::try_parse_from(["wt-radar", "init", "--force"]).unwrap();
    match init.command {
        Command::Init(args) => assert!(args.force),
        other => panic!("expected Init, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 2. Output Formatters: Table, JSON, SARIF 2.1.0, Prompt
// ---------------------------------------------------------------------------

#[test]
fn table_json_and_sarif_2_1_0_formatters_are_valid() {
    let (_dir, engine) = build_fixture_engine();
    let snap = engine.scan_once().unwrap();
    assert_eq!(snap.worktrees.len(), 2);
    assert_eq!(snap.collisions.len(), 3);

    // Table output includes worktrees and all three tiers (T4 Block, T3 Warn, T1 Info).
    let table = render_table(&snap, None);
    assert!(table.contains("ACTIVE WORKTREES"));
    assert!(table.contains("wt-agent-a"));
    assert!(table.contains("wt-agent-b"));
    assert!(table.contains("BLOCK"));
    assert!(table.contains("T4:Critical"));
    assert!(table.contains("T3:AST"));
    assert!(table.contains("T1:Path"));
    assert!(table.contains("Cargo.lock"));
    assert!(table.contains("src/auth.rs"));

    // JSON output respects severity filter and includes summary metadata.
    let json_str = render_json(&snap, Some(Severity::Warn)).unwrap();
    let json_val: Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(json_val["active_worktrees"], 2);
    assert_eq!(json_val["collision_count"], 2);
    assert_eq!(json_val["highest_severity"], "block");
    assert_eq!(json_val["collisions"].as_array().unwrap().len(), 2);

    // SARIF 2.1.0 validation.
    let sarif_str = render_sarif(&snap, None).unwrap();
    let sarif: Value = serde_json::from_str(&sarif_str).unwrap();
    assert_eq!(sarif["$schema"], SARIF_SCHEMA_URL);
    assert_eq!(sarif["version"], SARIF_VERSION);
    let run = &sarif["runs"][0];
    assert_eq!(run["tool"]["driver"]["name"], "wt-radar");
    assert!(run["tool"]["driver"]["rules"].as_array().unwrap().len() >= 4);

    let results = run["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["level"], "error");
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "Cargo.lock"
    );
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["region"]["startLine"],
        12
    );
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["region"]["endLine"],
        25
    );
    assert_eq!(results[1]["level"], "warning");
    assert_eq!(results[2]["level"], "note");

    // Exit-code threshold checks.
    assert!(should_fail(&snap.collisions, Some(Severity::Block)));
    assert!(should_fail(&snap.collisions, Some(Severity::Warn)));
    assert!(!should_fail(&[], Some(Severity::Info)));
}

#[test]
fn prompt_formatter_supports_plain_tmux_starship_and_quiet_clean() {
    let (_dir, engine) = build_fixture_engine();
    let snap = engine.scan_once().unwrap();

    // Clean state
    assert_eq!(render_prompt(3, &[], PromptFormat::Plain, false), "wt:3 ✓");
    assert_eq!(
        render_prompt(3, &[], PromptFormat::Tmux, false),
        "#[fg=green]wt:3 ✓#[default]"
    );
    assert!(render_prompt(3, &[], PromptFormat::Starship, false).contains("wt:3 ✓"));
    assert_eq!(render_prompt(3, &[], PromptFormat::Plain, true), "");

    // Colliding state (Block highest severity)
    assert_eq!(
        render_prompt(3, &snap.collisions, PromptFormat::Plain, true),
        "wt:3 ⚡3"
    );
    assert_eq!(
        render_prompt(3, &snap.collisions, PromptFormat::Tmux, false),
        "#[fg=red,bold]wt:3 ⚡3#[default]"
    );
    assert_eq!(
        render_prompt(3, &snap.collisions, PromptFormat::Starship, false),
        "\x1b[31;1mwt:3 ⚡3\x1b[0m"
    );

    // Warn-only collision
    let warn_only: Vec<CollisionEvent> = snap
        .collisions
        .iter()
        .filter(|c| c.severity == Severity::Warn)
        .cloned()
        .collect();
    assert_eq!(
        render_prompt(2, &warn_only, PromptFormat::Tmux, false),
        "#[fg=yellow,bold]wt:2 ⚡1#[default]"
    );
}

// ---------------------------------------------------------------------------
// 3. Local Unix Socket IPC Server & Client Integration Tests
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_ipc_handles_ping_status_check_and_live_subscribe() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, engine) = build_fixture_engine();
    let sock_path = dir.path().join("wt-radar-test.sock");

    // Pre-create a stale file at the socket path to verify stale-socket cleanup.
    std::fs::write(&sock_path, b"stale").unwrap();

    let state = DaemonState::new(engine.clone()).unwrap();
    let server = IpcServer::new(sock_path.clone(), Arc::clone(&state));
    let ct = CancellationToken::new();
    let server_ct = ct.clone();
    let server_task = tokio::spawn(async move { server.serve(server_ct).await });

    // Wait briefly until the socket binds.
    let client = IpcClient::new(Some(sock_path.clone())).with_timeout(Duration::from_secs(2));
    let mut ready = false;
    for _ in 0..30 {
        if client.ping().await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready, "IPC server did not become ready in time");

    // Verify socket permissions are strictly 0600.
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 1. Ping -> Pong
    match client.ping().await.unwrap() {
        IpcResponse::Pong {
            protocol_version,
            daemon_version,
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(daemon_version, env!("CARGO_PKG_VERSION"));
        }
        other => panic!("expected Pong, got {other:?}"),
    }

    // 2. GetStatus -> Status
    match client.get_status(None).await.unwrap() {
        IpcResponse::Status {
            active_worktrees,
            active_collisions,
            hub_connected,
            ..
        } => {
            assert_eq!(active_worktrees.len(), 2);
            assert_eq!(active_collisions.len(), 3);
            assert!(!hub_connected);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    // 3. CheckFile -> FileCheckResult (including when caller is remote_worktree_id!)
    match client
        .check_file("Cargo.lock".into(), None, Some("wt-agent-b".into()))
        .await
        .unwrap()
    {
        IpcResponse::FileCheckResult {
            path,
            collisions,
            highest_severity,
            is_critical_asset,
            ..
        } => {
            assert_eq!(path, "Cargo.lock");
            assert!(is_critical_asset);
            assert_eq!(highest_severity, Some(Severity::Block));
            assert_eq!(collisions.len(), 1);
            assert_eq!(collisions[0].remote_worktree_id, "wt-agent-b");
        }
        other => panic!("expected FileCheckResult, got {other:?}"),
    }

    // 4. Subscribe -> receive live pushed CollisionNotification
    let mut sub = client
        .subscribe(None, Some(Severity::Warn))
        .await
        .expect("subscribe");
    assert!(!sub.subscription_id.is_empty());

    let pushed = CollisionEvent {
        event_id: "evt-live-1".into(),
        repo_hash: engine.repo_hash().to_string(),
        path_hash: engine.hasher().hash_path("db/migrations/001_init.sql"),
        local_path: Some("db/migrations/001_init.sql".into()),
        tier: CollisionTier::Tier4CriticalAsset,
        severity: Severity::Block,
        local_worktree_id: "wt-agent-a".into(),
        remote_worktree_id: "wt-agent-c".into(),
        remote_developer_id: "carol".into(),
        remote_agent_id: Some("codex".into()),
        overlapping_ranges: vec![LineRange::new(1, 20)],
        overlapping_symbol_hashes: vec![],
        rule_id: Some("builtin:migration:dir".into()),
        summary: "Migration collision in db/migrations/001_init.sql".into(),
        detected_at_ms: now_unix_ms(),
    };
    state.push_collision_event(pushed.clone());

    let received = tokio::time::timeout(Duration::from_secs(2), sub.next_event())
        .await
        .expect("event timeout")
        .expect("event io")
        .expect("some event");
    match received {
        IpcEvent::CollisionNotification { collision, .. } => {
            assert_eq!(collision.event_id, "evt-live-1");
            assert_eq!(collision.severity, Severity::Block);
            assert_eq!(collision.tier, CollisionTier::Tier4CriticalAsset);
        }
        other => panic!("expected CollisionNotification, got {other:?}"),
    }

    sub.unsubscribe().await.unwrap();
    ct.cancel();
    server_task.await.unwrap().unwrap();
    assert!(
        !sock_path.exists(),
        "socket should be cleaned up on shutdown"
    );
}

// ---------------------------------------------------------------------------
// 4. Hub gRPC Client Zero-Code Privacy & RPC Tests
// ---------------------------------------------------------------------------

struct MockHubService;

#[tonic::async_trait]
impl HubSyncService for MockHubService {
    type StreamSyncStream =
        Pin<Box<dyn Stream<Item = Result<pb::HubBroadcast, Status>> + Send + 'static>>;

    async fn stream_sync(
        &self,
        _request: Request<Streaming<pb::SyncDelta>>,
    ) -> Result<Response<Self::StreamSyncStream>, Status> {
        let stream = tokio_stream::empty();
        Ok(Response::new(Box::pin(stream)))
    }

    async fn heartbeat(
        &self,
        request: Request<pb::HeartbeatRequest>,
    ) -> Result<Response<pb::HeartbeatAck>, Status> {
        let req = request.into_inner();
        let now = now_unix_ms();
        Ok(Response::new(pb::HeartbeatAck {
            repo_hash: req.repo_hash,
            worktree_id: req.worktree_id,
            lease_expires_at_ms: now + u64::from(req.lease_ttl_secs) * 1000,
            server_time_ms: now,
        }))
    }

    async fn get_cluster_state(
        &self,
        request: Request<pb::GetClusterStateRequest>,
    ) -> Result<Response<pb::GetClusterStateResponse>, Status> {
        let repo_hash = request.into_inner().repo_hash;
        let hasher = SaltedHasher::from_salt("test");
        let peer = WorktreeState {
            worktree_id: "wt-remote-peer".into(),
            repo_hash: repo_hash.clone(),
            branch_hash: hasher.hash_branch("feat/remote"),
            local_branch: Some("secret-branch-stripped".into()),
            local_root: Some("/secret/root".into()),
            developer_id: "dave".into(),
            agent_id: None,
            base_commit_hash: "deadbeef".into(),
            changes: vec![],
            updated_at_ms: now_unix_ms(),
            lease_ttl_secs: 60,
        };
        Ok(Response::new(pb::GetClusterStateResponse {
            repo_hash,
            cluster_version: 1,
            worktrees: vec![peer.into()],
            active_collisions: vec![],
            server_time_ms: now_unix_ms(),
        }))
    }

    async fn check_health(
        &self,
        _request: Request<pb::HealthCheckRequest>,
    ) -> Result<Response<pb::HealthCheckResponse>, Status> {
        Ok(Response::new(pb::HealthCheckResponse {
            status: pb::health_check_response::ServingStatus::Serving as i32,
            version: "1.0.0".into(),
            active_worktrees: 1,
            uptime_secs: 42,
        }))
    }
}

#[tokio::test]
async fn hub_client_strips_plaintext_and_communicates_via_grpc() {
    let (_dir, engine) = build_fixture_engine();
    let snap = engine.scan_once().unwrap();

    // Start ephemeral in-process tonic HubSyncService.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let ct = CancellationToken::new();
    let shutdown_ct = ct.clone();

    let server_handle = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(HubSyncServiceServer::new(MockHubService))
            .serve_with_incoming_shutdown(incoming, async move {
                shutdown_ct.cancelled().await;
            })
            .await
            .unwrap();
    });

    let cfg = HubClientConfig {
        endpoint: format!("http://{addr}"),
        lease_ttl_secs: 60,
        heartbeat_interval_secs: 20,
        reconnect_backoff_ms: 100,
        max_reconnect_backoff_ms: 1000,
        auth: HubAuthConfig::default(),
    };
    let client = HubClient::new(cfg);

    // Verify zero-code delta conversion strips all local plaintext fields.
    let pb_delta = client.build_zero_code_delta(snap.worktrees[0].clone(), true, false);
    let roundtrip = WorktreeState::try_from(pb_delta.state.unwrap()).unwrap();
    assert!(roundtrip.local_branch.is_none());
    assert!(roundtrip.local_root.is_none());
    assert!(roundtrip.changes.iter().all(|c| c.local_path.is_none()));
    assert!(roundtrip
        .changes
        .iter()
        .flat_map(|c| c.symbols.iter())
        .all(|s| s.local_name.is_none()));

    // Verify HubClientConfig::from_policy override.
    let policy_hub = HubPolicy::default();
    assert!(HubClientConfig::from_policy(&policy_hub, None).is_none());
    let overridden =
        HubClientConfig::from_policy(&policy_hub, Some("http://127.0.0.1:50051")).unwrap();
    assert_eq!(overridden.endpoint, "http://127.0.0.1:50051");

    // Verify live gRPC RPCs: CheckHealth, GetClusterState, Heartbeat.
    let health = client.check_health().await.unwrap();
    assert_eq!(
        health.status,
        pb::health_check_response::ServingStatus::Serving as i32
    );
    assert_eq!(health.uptime_secs, 42);

    let peers = client.get_cluster_state(engine.repo_hash()).await.unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].worktree_id, "wt-remote-peer");
    assert!(peers[0].local_branch.is_none());

    let ack = client
        .send_heartbeat(engine.repo_hash(), "wt-agent-a")
        .await
        .unwrap();
    assert_eq!(ack.worktree_id, "wt-agent-a");
    assert!(ack.lease_expires_at_ms > now_unix_ms());

    ct.cancel();
    server_handle.await.unwrap();
}

// ---------------------------------------------------------------------------
// 5. Native MCP Server (`rmcp`) Tests: check_collision allow/warn/block & HTTP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_check_collision_enforces_allow_warn_block_and_line_filtering() {
    let (_dir, engine) = build_fixture_engine();
    let state = McpServerState::new(engine, None);

    // 1. Clean non-critical file -> ALLOW
    let clean = state
        .evaluate_check_collision(&CheckCollisionParams {
            file_path: "src/brand_new_module.rs".into(),
            line_start: Some(1),
            line_end: Some(20),
            worktree_id: Some("wt-agent-a".into()),
        })
        .await
        .unwrap();
    assert_eq!(clean.action, AgentAction::Allow);
    assert!(!clean.is_critical_asset);
    assert!(clean.matching_collisions.is_empty());

    // 2. Overlapping AST/Hunk file (`src/auth.rs` lines 48-55) -> WARN
    let warn_res = state
        .evaluate_check_collision(&CheckCollisionParams {
            file_path: "src/auth.rs".into(),
            line_start: Some(48),
            line_end: Some(55),
            worktree_id: Some("wt-agent-a".into()),
        })
        .await
        .unwrap();
    assert_eq!(warn_res.action, AgentAction::Warn);
    assert_eq!(warn_res.highest_severity, Some(Severity::Warn));
    assert_eq!(warn_res.matching_collisions.len(), 1);

    // 3. Disjoint lines in `src/auth.rs` (lines 500-520) -> filtered out -> ALLOW
    let disjoint = state
        .evaluate_check_collision(&CheckCollisionParams {
            file_path: "src/auth.rs".into(),
            line_start: Some(500),
            line_end: Some(520),
            worktree_id: Some("wt-agent-a".into()),
        })
        .await
        .unwrap();
    assert_eq!(disjoint.action, AgentAction::Allow);
    assert!(disjoint.matching_collisions.is_empty());

    // 4. Tier 4 critical asset (`Cargo.lock`) with active peer collision -> BLOCK
    let block_res = state
        .evaluate_check_collision(&CheckCollisionParams {
            file_path: "Cargo.lock".into(),
            line_start: None,
            line_end: None,
            worktree_id: Some("wt-agent-a".into()),
        })
        .await
        .unwrap();
    assert_eq!(block_res.action, AgentAction::Block);
    assert!(block_res.is_critical_asset);
    assert_eq!(
        block_res.critical_rule_id.as_deref(),
        Some("builtin:lockfile:cargo")
    );
    assert_eq!(block_res.highest_severity, Some(Severity::Block));

    // 5. Protected critical asset with NO peer collision (`db/migrations/002_add_users.sql`) -> WARN
    let solo_critical = state
        .evaluate_check_collision(&CheckCollisionParams {
            file_path: "db/migrations/002_add_users.sql".into(),
            line_start: None,
            line_end: None,
            worktree_id: None,
        })
        .await
        .unwrap();
    assert_eq!(solo_critical.action, AgentAction::Warn);
    assert!(solo_critical.is_critical_asset);
    assert_eq!(
        solo_critical.critical_rule_id.as_deref(),
        Some("builtin:migration:dir")
    );

    // 6. Verify MCP server capabilities (tools + resources + subscriptions) and tool router.
    let server = WtRadarMcpServer::new(Arc::clone(&state));
    let info = server.get_info();
    assert_eq!(info.server_info.name, "wt-radar");
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());
    assert!(server.get_tool("check_collision").is_some());
    assert!(server.get_tool("list_worktrees").is_some());
    assert!(server.get_tool("list_collisions").is_some());
    assert!(server.get_tool("get_policy").is_some());

    // 7. Verify Streamable HTTP router mounts `/mcp` and `/healthz`.
    let ct = CancellationToken::new();
    let router = build_http_router(Arc::clone(&state), ct.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_ct = ct.clone();
    let http_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                server_ct.cancelled().await;
            })
            .await
            .unwrap();
    });

    // Simple TCP HTTP GET to /healthz confirms the Axum Streamable HTTP server is alive.
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tcp.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response_buf = String::new();
    tcp.read_to_string(&mut response_buf).await.unwrap();
    assert!(response_buf.contains("200 OK"));
    assert!(response_buf.contains("ok"));

    ct.cancel();
    http_task.await.unwrap();
}

// ---------------------------------------------------------------------------
// 6. Interactive TUI Rendering & Key Handling Tests (`TestBackend`)
// ---------------------------------------------------------------------------

#[test]
fn tui_renders_all_panes_and_handles_navigation_and_filtering() {
    let (_dir, engine) = build_fixture_engine();
    let snap: ScanSnapshot = engine.scan_once().unwrap();

    let mut state = TuiState::from_snapshot("wt-radar".into(), snap, true);
    assert_eq!(state.active_pane, ActivePane::Collisions);
    assert_eq!(state.visible_collisions().len(), 3);

    // Render into TestBackend and verify full UI content.
    let backend = TestBackend::new(120, 32);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_app(frame, &state))
        .expect("draw initial frame");

    let rendered = buffer_to_string(terminal.backend().buffer());
    assert!(rendered.contains("wt-radar"));
    assert!(rendered.contains("wt:2 ⚡3"));
    assert!(rendered.contains("Hub: Connected"));
    assert!(rendered.contains("Active Worktrees (2)"));
    assert!(rendered.contains("Collisions (3/3)"));
    assert!(rendered.contains("Collision Detail Inspector"));
    assert!(rendered.contains("Cargo.lock"));
    assert!(rendered.contains("BLOCK"));

    // Navigate down with `j`, switch pane with `Tab`, cycle filter with `f`.
    assert_eq!(state.handle_key(KeyCode::Char('j')), TuiAction::None);
    assert_eq!(state.collision_index, 1);

    // Cycle filter: None -> Info -> Warn -> Block
    state.handle_key(KeyCode::Char('f'));
    assert_eq!(state.severity_filter, Some(Severity::Info));
    state.handle_key(KeyCode::Char('f'));
    assert_eq!(state.severity_filter, Some(Severity::Warn));
    assert_eq!(state.visible_collisions().len(), 2);
    state.handle_key(KeyCode::Char('f'));
    assert_eq!(state.severity_filter, Some(Severity::Block));
    assert_eq!(state.visible_collisions().len(), 1);

    // Re-render filtered state cleanly.
    terminal
        .draw(|frame| render_app(frame, &state))
        .expect("draw filtered frame");
    let filtered_rendered = buffer_to_string(terminal.backend().buffer());
    assert!(filtered_rendered.contains("Collisions (1/3)"));
    assert!(filtered_rendered.contains("Filter: BLOCK"));

    // Tab switches to Worktrees pane and j/k moves worktree selection.
    state.handle_key(KeyCode::Tab);
    assert_eq!(state.active_pane, ActivePane::Worktrees);
    state.handle_key(KeyCode::Char('j'));
    assert_eq!(state.worktree_index, 1);
    state.handle_key(KeyCode::Char('k'));
    assert_eq!(state.worktree_index, 0);

    // Refresh and Quit actions.
    assert_eq!(state.handle_key(KeyCode::Char('r')), TuiAction::Refresh);
    assert_eq!(state.handle_key(KeyCode::Char('q')), TuiAction::Quit);
}

fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut x = 0;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            // Wide glyphs (e.g. `⚡`) occupy 2 cells in ratatui's buffer with a trailing space cell.
            if sym == "⚡" {
                x += 2;
            } else {
                x += 1;
            }
        }
        out.push('\n');
    }
    out
}

#[tokio::test]
async fn mcp_tool_handlers_return_valid_json_and_notify_subscribers() {
    use rmcp::handler::server::wrapper::Parameters;
    use wt_radar_cli::mcp::{ListCollisionsParams, ListCollisionsResponse, ListWorktreesResponse};

    let (_dir, engine) = build_fixture_engine();
    let state = McpServerState::new(engine.clone(), None);
    let server = WtRadarMcpServer::new(Arc::clone(&state));

    // list_worktrees tool
    let wt_res = server.list_worktrees().await.unwrap();
    assert_ne!(wt_res.is_error, Some(true));
    let wt_text = wt_res.content[0].as_text().unwrap().text.as_str();
    let wt_parsed: ListWorktreesResponse = serde_json::from_str(wt_text).unwrap();
    assert_eq!(wt_parsed.count, 2);

    // list_collisions tool with min_severity = "warn"
    let col_res = server
        .list_collisions(Parameters(ListCollisionsParams {
            min_severity: Some("warn".into()),
        }))
        .await
        .unwrap();
    assert_ne!(col_res.is_error, Some(true));
    let col_text = col_res.content[0].as_text().unwrap().text.as_str();
    let col_parsed: ListCollisionsResponse = serde_json::from_str(col_text).unwrap();
    assert_eq!(col_parsed.count, 2);
    assert_eq!(col_parsed.highest_severity, Some(Severity::Block));

    // get_policy tool
    let pol_res = server.get_policy().await.unwrap();
    assert_ne!(pol_res.is_error, Some(true));
    let pol_text = pol_res.content[0].as_text().unwrap().text.as_str();
    let pol_val: Value = serde_json::from_str(pol_text).unwrap();
    assert_eq!(pol_val["policy"]["version"], 1);
    assert!(
        pol_val["effective_critical_rules"]
            .as_array()
            .unwrap()
            .len()
            >= 26
    );

    // Collision broadcast channel delivers live conflict notifications.
    let mut rx = state.collision_tx.subscribe();
    let sample_evt = engine.scan_once().unwrap().collisions.remove(0);
    state.notify_collision(sample_evt.clone());
    let got = rx.recv().await.unwrap();
    assert_eq!(got.event_id, sample_evt.event_id);
}

#[test]
fn hub_client_injects_oidc_bearer_metadata() {
    let var_name = "WT_RADAR_TEST_OIDC_TOKEN_CLI";
    std::env::set_var(var_name, "eyJhbGciOiJSUzI1NiJ9.test.sig");
    let cfg = HubClientConfig {
        endpoint: "http://127.0.0.1:50051".into(),
        lease_ttl_secs: 60,
        heartbeat_interval_secs: 20,
        reconnect_backoff_ms: 100,
        max_reconnect_backoff_ms: 1000,
        auth: HubAuthConfig {
            oidc_token_env_var: var_name.into(),
            ..HubAuthConfig::default()
        },
    };
    let client = HubClient::new(cfg);
    let req = client.attach_auth(Request::new(())).unwrap();
    assert_eq!(
        req.metadata()
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer eyJhbGciOiJSUzI1NiJ9.test.sig"
    );
    std::env::remove_var(var_name);
}
