//! Native Model Context Protocol (MCP) server built on `rmcp` (official Rust MCP SDK).
//!
//! Supports both `stdio` transport and Streamable HTTP transport (`--transport stdio|http`),
//! exposes `check_collision`, `list_worktrees`, `list_collisions`, and `get_policy` tools,
//! and provides live conflict update subscriptions via MCP resources (`wt-radar://collisions`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::routing::get;
use axum::Router;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData as McpError, Implementation, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ServerCapabilities, ServerConfig, SubscribeRequestParams,
    SubscriptionFilter, UnsubscribeRequestParams,
};
use rmcp::service::{RequestContext, RoleServer, SubscriptionContext};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use wt_radar_proto::domain::normalize_rel_path;
use wt_radar_proto::{
    CollisionEvent, IpcResponse, LineRange, PolicyConfig, ProtectedRule, Severity, WorktreeState,
};

use crate::cli::McpTransport;
use crate::engine::{EngineBackend, ScanSnapshot};
use crate::ipc_server::IpcClient;
use crate::tui::recommended_action;

/// Resource URI for the live active collisions feed.
pub const COLLISIONS_RESOURCE_URI: &str = "wt-radar://collisions";
/// Resource URI for the active worktrees inventory.
pub const WORKTREES_RESOURCE_URI: &str = "wt-radar://worktrees";

/// Shared state backing `WtRadarMcpServer`.
pub struct McpServerState {
    pub engine: Arc<dyn EngineBackend>,
    pub socket_path: Option<PathBuf>,
    pub remote_peers: RwLock<Vec<WorktreeState>>,
    pub collision_tx: broadcast::Sender<CollisionEvent>,
    pub legacy_subscribers: RwLock<Vec<String>>,
}

impl McpServerState {
    pub fn new(engine: Arc<dyn EngineBackend>, socket_path: Option<PathBuf>) -> Arc<Self> {
        let (collision_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            engine,
            socket_path,
            remote_peers: RwLock::new(Vec::new()),
            collision_tx,
            legacy_subscribers: RwLock::new(Vec::new()),
        })
    }

    /// Push a live collision notification to all subscribed MCP clients.
    pub fn notify_collision(&self, event: CollisionEvent) {
        let _ = self.collision_tx.send(event);
    }

    /// Update synced remote peers visible to MCP tools.
    pub async fn set_remote_peers(&self, peers: Vec<WorktreeState>) {
        let mut guard = self.remote_peers.write().await;
        *guard = peers;
    }

    /// Fetch the latest snapshot (preferring a live daemon over IPC when available).
    pub async fn current_snapshot(&self) -> Result<ScanSnapshot> {
        if let Some(ref sock) = self.socket_path {
            let client = IpcClient::new(Some(sock.clone()));
            if let Ok(IpcResponse::Status {
                active_worktrees,
                active_collisions,
                rss_bytes,
                ..
            }) = client.get_status(None).await
            {
                return Ok(ScanSnapshot {
                    repo_hash: self.engine.repo_hash().to_string(),
                    worktrees: active_worktrees,
                    collisions: active_collisions,
                    degraded_ast: false,
                    scan_duration_ms: 0,
                    rss_bytes,
                });
            }
        }
        let peers = self.remote_peers.read().await.clone();
        self.engine.scan_with_remote(&peers)
    }

    /// Core evaluation logic for `check_collision` (also directly unit-testable).
    pub async fn evaluate_check_collision(
        &self,
        params: &CheckCollisionParams,
    ) -> Result<CheckCollisionResponse> {
        let normalized = normalize_rel_path(&params.file_path);
        let path_hash = self.engine.hasher().hash_path(&normalized);
        let critical_rule = self.engine.policy().matches_critical_asset(&normalized);

        let peers = self.remote_peers.read().await.clone();
        let mut collisions = if let Some(ref sock) = self.socket_path {
            let client = IpcClient::new(Some(sock.clone()));
            match client
                .check_file(
                    normalized.clone(),
                    Some(self.engine.repo_root().to_string_lossy().to_string()),
                    params.worktree_id.clone(),
                )
                .await
            {
                Ok(IpcResponse::FileCheckResult { collisions, .. }) => collisions,
                _ => self.engine.check_file(Path::new(&normalized), &peers)?,
            }
        } else {
            self.engine.check_file(Path::new(&normalized), &peers)?
        };

        // Optional worktree_id scoping: keep collisions involving other worktrees.
        if let Some(ref caller_wt) = params.worktree_id {
            collisions.retain(|c| {
                !(c.local_worktree_id == *caller_wt && c.remote_worktree_id == *caller_wt)
            });
        }

        // Optional line range filter: if the caller specified a line range, filter hunk-bearing
        // collisions to those overlapping the requested range (always retaining whole-file/critical
        // collisions with empty `overlapping_ranges`).
        if let Some(start) = params.line_start {
            let end = params.line_end.unwrap_or(start).max(start);
            let query_range = LineRange::new(start, end);
            let proximity = self.engine.policy().severity.hunk_proximity_lines;
            collisions.retain(|c| {
                c.overlapping_ranges.is_empty()
                    || c.overlapping_ranges
                        .iter()
                        .any(|r| r.overlaps_with_proximity(&query_range, proximity))
            });
        }

        let highest_severity = collisions.iter().map(|c| c.severity).max();
        let is_critical_asset = critical_rule.is_some();

        let (action, guidance) = compute_agent_decision(
            &normalized,
            &collisions,
            highest_severity,
            critical_rule.as_ref(),
        );

        Ok(CheckCollisionResponse {
            file_path: normalized,
            path_hash,
            action,
            highest_severity,
            is_critical_asset,
            critical_rule_id: critical_rule.as_ref().map(|r| r.id.clone()),
            matching_collisions: collisions,
            guidance,
        })
    }
}

fn compute_agent_decision(
    file_path: &str,
    collisions: &[CollisionEvent],
    highest_severity: Option<Severity>,
    critical_rule: Option<&ProtectedRule>,
) -> (AgentAction, String) {
    match highest_severity {
        Some(Severity::Block) => {
            let msg = collisions
                .first()
                .map(recommended_action)
                .unwrap_or("BLOCK: High-risk collision detected; coordinate before editing.");
            (AgentAction::Block, msg.to_string())
        }
        Some(Severity::Warn) => {
            if let Some(rule) = critical_rule {
                if rule.severity == Severity::Block {
                    return (
                        AgentAction::Block,
                        format!(
                            "BLOCK: '{}' matches protected critical asset rule '{}' and has active peer edits.",
                            file_path, rule.id
                        ),
                    );
                }
            }
            let msg = collisions
                .first()
                .map(recommended_action)
                .unwrap_or("WARN: Active overlapping edits detected; coordinate before modifying.");
            (AgentAction::Warn, msg.to_string())
        }
        Some(Severity::Info) => {
            if let Some(rule) = critical_rule {
                if rule.severity == Severity::Block {
                    return (
                        AgentAction::Block,
                        format!(
                            "BLOCK: '{}' is a protected critical asset ('{}') currently touched in another worktree.",
                            file_path, rule.id
                        ),
                    );
                }
                return (
                    AgentAction::Warn,
                    format!(
                        "WARN: '{}' matches protected rule '{}' and is also touched in another worktree.",
                        file_path, rule.id
                    ),
                );
            }
            (
                AgentAction::Allow,
                format!(
                    "ALLOW (info): '{}' is touched on disjoint lines in another worktree. Proceed carefully.",
                    file_path
                ),
            )
        }
        None => {
            if let Some(rule) = critical_rule {
                let reason = rule
                    .reason
                    .as_deref()
                    .unwrap_or("Protected critical asset");
                if rule.severity == Severity::Block {
                    return (
                        AgentAction::Warn,
                        format!(
                            "WARN: '{}' is a protected critical asset ({}: {}). No peer edits right now, but coordinate before mutating.",
                            file_path, rule.id, reason
                        ),
                    );
                }
            }
            (
                AgentAction::Allow,
                format!("ALLOW: No active collisions detected for '{file_path}'."),
            )
        }
    }
}

/// Recommended enforcement decision returned to AI coding agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentAction {
    Allow,
    Warn,
    Block,
}

/// Input parameters for the `check_collision` MCP tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CheckCollisionParams {
    /// Repository-relative (or absolute) path to the file the agent intends to edit.
    pub file_path: String,
    /// Optional 1-indexed start line of the planned edit.
    #[serde(default)]
    pub line_start: Option<u32>,
    /// Optional 1-indexed inclusive end line of the planned edit.
    #[serde(default)]
    pub line_end: Option<u32>,
    /// Optional identifier of the caller's own worktree.
    #[serde(default)]
    pub worktree_id: Option<String>,
}

/// Structured JSON response returned by `check_collision`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckCollisionResponse {
    pub file_path: String,
    pub path_hash: String,
    pub action: AgentAction,
    pub highest_severity: Option<Severity>,
    pub is_critical_asset: bool,
    pub critical_rule_id: Option<String>,
    pub matching_collisions: Vec<CollisionEvent>,
    pub guidance: String,
}

/// Input parameters for the `list_collisions` MCP tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListCollisionsParams {
    /// Optional minimum severity filter: `"info"`, `"warn"`, or `"block"`.
    #[serde(default)]
    pub min_severity: Option<String>,
}

/// Structured JSON response returned by `list_worktrees`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListWorktreesResponse {
    pub repo_hash: String,
    pub count: usize,
    pub worktrees: Vec<WorktreeState>,
}

/// Structured JSON response returned by `list_collisions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListCollisionsResponse {
    pub count: usize,
    pub highest_severity: Option<Severity>,
    pub collisions: Vec<CollisionEvent>,
}

/// Structured JSON response returned by `get_policy`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetPolicyResponse {
    pub policy: PolicyConfig,
    pub effective_critical_rules: Vec<ProtectedRule>,
}

/// Native `rmcp` MCP Server for `wt-radar`.
#[derive(Clone)]
pub struct WtRadarMcpServer {
    state: Arc<McpServerState>,
    tool_router: ToolRouter<Self>,
}

impl WtRadarMcpServer {
    pub fn new(state: Arc<McpServerState>) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    pub fn state(&self) -> &Arc<McpServerState> {
        &self.state
    }
}

#[tool_router(router = tool_router)]
impl WtRadarMcpServer {
    /// Check a file (and optional line range) for active worktree collisions and critical asset rules.
    #[tool(
        name = "check_collision",
        description = "Check whether editing a file (and optional line range) collides with another active Git worktree or protected critical asset. Returns action: allow | warn | block."
    )]
    pub async fn check_collision(
        &self,
        Parameters(params): Parameters<CheckCollisionParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.state.evaluate_check_collision(&params).await {
            Ok(resp) => json_tool_result(&resp),
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "check_collision failed: {err}"
            ))])),
        }
    }

    /// List all active local and synced remote Git worktrees.
    #[tool(
        name = "list_worktrees",
        description = "List active local and synced remote Git worktrees being tracked by wt-radar."
    )]
    pub async fn list_worktrees(&self) -> Result<CallToolResult, McpError> {
        match self.state.current_snapshot().await {
            Ok(snap) => {
                let resp = ListWorktreesResponse {
                    repo_hash: snap.repo_hash,
                    count: snap.worktrees.len(),
                    worktrees: snap.worktrees,
                };
                json_tool_result(&resp)
            }
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "list_worktrees failed: {err}"
            ))])),
        }
    }

    /// List all active collisions, optionally filtered by minimum severity (`info`, `warn`, `block`).
    #[tool(
        name = "list_collisions",
        description = "List active worktree collisions, optionally filtered by min_severity (info, warn, block)."
    )]
    pub async fn list_collisions(
        &self,
        Parameters(params): Parameters<ListCollisionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let min_sev = match params.min_severity.as_deref().map(str::to_lowercase) {
            None => None,
            Some(ref s) if s == "info" => Some(Severity::Info),
            Some(ref s) if s == "warn" || s == "warning" => Some(Severity::Warn),
            Some(ref s) if s == "block" || s == "error" => Some(Severity::Block),
            Some(other) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "invalid min_severity '{other}': expected info, warn, or block"
                ))]));
            }
        };

        match self.state.current_snapshot().await {
            Ok(snap) => {
                let collisions: Vec<CollisionEvent> = snap
                    .filtered_collisions(min_sev)
                    .into_iter()
                    .cloned()
                    .collect();
                let highest_severity = collisions.iter().map(|c| c.severity).max();
                let resp = ListCollisionsResponse {
                    count: collisions.len(),
                    highest_severity,
                    collisions,
                };
                json_tool_result(&resp)
            }
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "list_collisions failed: {err}"
            ))])),
        }
    }

    /// Retrieve the active `.wtradar.toml` policy configuration and effective critical asset rules.
    #[tool(
        name = "get_policy",
        description = "Return the active .wtradar.toml policy configuration and effective Tier 4 critical asset rules."
    )]
    pub async fn get_policy(&self) -> Result<CallToolResult, McpError> {
        let policy = self.state.engine.policy().clone();
        let effective_critical_rules = policy.critical_assets.effective_rules();
        let resp = GetPolicyResponse {
            policy,
            effective_critical_rules,
        };
        json_tool_result(&resp)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WtRadarMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
        .with_server_info(Implementation::new(
            "wt-radar",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "wt-radar monitors active Git worktrees for real-time file, hunk, AST semantic, and critical asset collisions. Call `check_collision` before editing shared or sensitive files, and subscribe to `wt-radar://collisions` for live conflict updates.",
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new(COLLISIONS_RESOURCE_URI, "active-collisions")
                .with_title("Active Worktree Collisions")
                .with_description("Live JSON feed of detected cross-worktree collisions")
                .with_mime_type("application/json"),
            Resource::new(WORKTREES_RESOURCE_URI, "active-worktrees")
                .with_title("Active Worktrees")
                .with_description("Inventory of tracked local and remote Git worktrees")
                .with_mime_type("application/json"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let snap = self.state.current_snapshot().await.map_err(|err| {
            McpError::internal_error(format!("failed to scan worktrees: {err}"), None)
        })?;

        match request.uri.as_str() {
            COLLISIONS_RESOURCE_URI => {
                let text = serde_json::to_string_pretty(&snap.collisions).map_err(|err| {
                    McpError::internal_error(format!("serialization error: {err}"), None)
                })?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::text(text, COLLISIONS_RESOURCE_URI)
                        .with_mime_type("application/json"),
                ])
                .into())
            }
            WORKTREES_RESOURCE_URI => {
                let text = serde_json::to_string_pretty(&snap.worktrees).map_err(|err| {
                    McpError::internal_error(format!("serialization error: {err}"), None)
                })?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::text(text, WORKTREES_RESOURCE_URI)
                        .with_mime_type("application/json"),
                ])
                .into())
            }
            other => Err(McpError::resource_not_found(
                format!("unknown resource URI: {other}"),
                None,
            )),
        }
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.supported_by(&self.get_info().capabilities))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        let mut rx = self.state.collision_tx.subscribe();
        loop {
            tokio::select! {
                _ = context.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(_event) => {
                            if let Err(err) = context
                                .sink()
                                .notify_resource_updated(COLLISIONS_RESOURCE_URI)
                                .await
                            {
                                debug!(error = ?err, "MCP subscription notification ended");
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            debug!(skipped, "MCP collision subscription lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let mut subs = self.state.legacy_subscribers.write().await;
        if !subs.contains(&request.uri) {
            subs.push(request.uri);
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let mut subs = self.state.legacy_subscribers.write().await;
        subs.retain(|u| u != &request.uri);
        Ok(())
    }
}

fn json_tool_result<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| McpError::internal_error(format!("JSON serialize error: {err}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

/// Start the MCP server on the requested transport (`stdio` or Streamable `http`).
pub async fn run_mcp(
    state: Arc<McpServerState>,
    transport: McpTransport,
    bind_addr: SocketAddr,
) -> Result<()> {
    match transport {
        McpTransport::Stdio => serve_stdio(state).await,
        McpTransport::Http => serve_http(state, bind_addr, CancellationToken::new()).await,
    }
}

/// Serve MCP over standard input/output (`--transport stdio`).
pub async fn serve_stdio(state: Arc<McpServerState>) -> Result<()> {
    info!("starting wt-radar MCP server over stdio");
    let server = WtRadarMcpServer::new(state);
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start MCP stdio server")?;
    running
        .waiting()
        .await
        .context("MCP stdio server terminated with error")?;
    Ok(())
}

/// Build an Axum `Router` hosting the Streamable HTTP MCP service at `/mcp` and `/healthz`.
pub fn build_http_router(
    state: Arc<McpServerState>,
    cancellation_token: CancellationToken,
) -> Router {
    let config = StreamableHttpServerConfig::default().with_cancellation_token(cancellation_token);
    let service: StreamableHttpService<WtRadarMcpServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(WtRadarMcpServer::new(Arc::clone(&state))),
            Default::default(),
            config,
        );

    Router::new()
        .nest_service("/mcp", service)
        .route("/healthz", get(|| async { "ok\n" }))
}

/// Serve MCP over Streamable HTTP (`--transport http --bind 127.0.0.1:3849`).
pub async fn serve_http(
    state: Arc<McpServerState>,
    bind_addr: SocketAddr,
    shutdown: CancellationToken,
) -> Result<()> {
    let router = build_http_router(state, shutdown.clone());
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind MCP Streamable HTTP server on {bind_addr}"))?;
    info!(%bind_addr, endpoint = %format!("http://{bind_addr}/mcp"), "wt-radar MCP Streamable HTTP server listening");

    let shutdown_wait = shutdown.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_wait.cancelled() => {}
                _ = tokio::signal::ctrl_c() => {
                    shutdown_wait.cancel();
                }
            }
        })
        .await
        .map_err(|err| {
            warn!(error = %err, "MCP HTTP server exited with error");
            err
        })?;
    Ok(())
}

