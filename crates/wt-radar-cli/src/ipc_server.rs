//! Local Daemon IPC server and async client speaking newline-delimited JSON (NDJSON)
//! over Unix domain sockets (macOS/Linux, `0600` permissions) and Windows named pipe scaffolding.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;
#[cfg(unix)]
use tracing::warn;
use tracing::{debug, info};
use uuid::Uuid;
use wt_radar_proto::domain::normalize_rel_path;
use wt_radar_proto::{
    decode_ndjson, default_socket_path, encode_ndjson, CollisionEvent, IpcEvent, IpcRequest,
    IpcResponse, Severity, WorktreeState, PROTOCOL_VERSION,
};

use crate::engine::{current_rss_bytes, EngineBackend, ScanSnapshot};

/// Shared runtime state exposed by the local daemon to IPC clients, TUI, and MCP.
pub struct DaemonState {
    pub engine: Arc<dyn EngineBackend>,
    pub snapshot: RwLock<ScanSnapshot>,
    pub remote_peers: RwLock<Vec<WorktreeState>>,
    pub hub_connected: AtomicBool,
    pub started_at: Instant,
    pub event_tx: broadcast::Sender<IpcEvent>,
}

impl DaemonState {
    /// Initialize daemon state from an `EngineBackend` and run an initial scan.
    pub fn new(engine: Arc<dyn EngineBackend>) -> Result<Arc<Self>> {
        let initial = engine.scan_once()?;
        let (event_tx, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            engine,
            snapshot: RwLock::new(initial),
            remote_peers: RwLock::new(Vec::new()),
            hub_connected: AtomicBool::new(false),
            started_at: Instant::now(),
            event_tx,
        }))
    }

    /// Update snapshot with a newly scanned result and broadcast diffed events.
    pub async fn publish_snapshot(&self, next: ScanSnapshot) {
        let prev = {
            let mut guard = self.snapshot.write().await;
            std::mem::replace(&mut *guard, next.clone())
        };

        let now_ms = wt_radar_proto::now_unix_ms();

        // Broadcast newly detected collisions.
        for c in &next.collisions {
            let existed = prev.collisions.iter().any(|old| {
                old.path_hash == c.path_hash
                    && old.local_worktree_id == c.local_worktree_id
                    && old.remote_worktree_id == c.remote_worktree_id
                    && old.tier == c.tier
                    && old.severity == c.severity
            });
            if !existed {
                let _ = self.event_tx.send(IpcEvent::CollisionNotification {
                    collision: c.clone(),
                    timestamp_ms: now_ms,
                });
            }
        }

        // Broadcast resolved collisions.
        for old in &prev.collisions {
            let still_active = next.collisions.iter().any(|c| {
                c.path_hash == old.path_hash
                    && c.local_worktree_id == old.local_worktree_id
                    && c.remote_worktree_id == old.remote_worktree_id
            });
            if !still_active {
                let _ = self.event_tx.send(IpcEvent::CollisionResolved {
                    event_id: old.event_id.clone(),
                    path_hash: old.path_hash.clone(),
                    timestamp_ms: now_ms,
                });
            }
        }

        // Always emit a concise StatusUpdate summary.
        let _ = self.event_tx.send(IpcEvent::StatusUpdate {
            active_worktrees: next.worktrees.len(),
            collision_count: next.collisions.len(),
            highest_severity: next.highest_severity(),
            hub_connected: self.hub_connected.load(Ordering::Relaxed),
            timestamp_ms: now_ms,
        });
    }

    /// Directly push a collision notification (e.g. from Hub broadcast or tests).
    pub fn push_collision_event(&self, collision: CollisionEvent) {
        let _ = self.event_tx.send(IpcEvent::CollisionNotification {
            collision,
            timestamp_ms: wt_radar_proto::now_unix_ms(),
        });
    }

    /// Trigger a fresh scan using the latest synced remote peers.
    pub async fn refresh_scan(&self) -> Result<ScanSnapshot> {
        let peers = self.remote_peers.read().await.clone();
        let next = self.engine.scan_with_remote(&peers)?;
        self.publish_snapshot(next.clone()).await;
        Ok(next)
    }

    /// Replace synced remote peer worktrees and re-scan.
    pub async fn set_remote_peers(&self, peers: Vec<WorktreeState>) -> Result<ScanSnapshot> {
        {
            let mut guard = self.remote_peers.write().await;
            *guard = peers;
        }
        self.refresh_scan().await
    }

    /// Mark hub connection status.
    pub fn set_hub_connected(&self, connected: bool) {
        self.hub_connected.store(connected, Ordering::Relaxed);
    }

    /// Seconds elapsed since daemon start.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// Resolve the effective IPC socket path (`override_path` or `default_socket_path()`).
pub fn resolve_socket_path(override_path: Option<&Path>) -> PathBuf {
    override_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_socket_path)
}

/// Local IPC server listening on a Unix domain socket (or Windows named pipe stub).
pub struct IpcServer {
    socket_path: PathBuf,
    state: Arc<DaemonState>,
}

impl IpcServer {
    pub fn new(socket_path: PathBuf, state: Arc<DaemonState>) -> Self {
        Self { socket_path, state }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Run the IPC server until `shutdown` is cancelled.
    #[cfg(unix)]
    pub async fn serve(self, shutdown: CancellationToken) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::{UnixListener, UnixStream};

        if let Some(parent) = self.socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create socket parent dir {}", parent.display())
                })?;
            }
        }

        // Stale socket cleanup: check if an active daemon is already listening.
        if self.socket_path.exists() {
            match UnixStream::connect(&self.socket_path).await {
                Ok(_) => {
                    return Err(anyhow!(
                        "another wt-radar daemon is already listening on {}",
                        self.socket_path.display()
                    ));
                }
                Err(_) => {
                    debug!(
                        path = %self.socket_path.display(),
                        "removing stale IPC socket file"
                    );
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
        }

        let listener = UnixListener::bind(&self.socket_path).with_context(|| {
            format!(
                "failed to bind Unix domain socket at {}",
                self.socket_path.display()
            )
        })?;

        // Restrict socket permissions strictly to owner read/write (0600).
        std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "failed to set 0600 permissions on {}",
                    self.socket_path.display()
                )
            })?;

        info!(path = %self.socket_path.display(), "local IPC server listening");

        let socket_path_cleanup = self.socket_path.clone();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!(path = %socket_path_cleanup.display(), "local IPC server shutting down");
                    break;
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let state = Arc::clone(&self.state);
                            let child_ct = shutdown.child_token();
                            tokio::spawn(async move {
                                if let Err(err) = handle_unix_connection(stream, state, child_ct).await {
                                    debug!(error = %err, "IPC client connection closed");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to accept IPC client connection");
                        }
                    }
                }
            }
        }

        let _ = std::fs::remove_file(&socket_path_cleanup);
        Ok(())
    }

    /// Windows named pipe server scaffolding (`\\.\pipe\wt-radar`).
    #[cfg(windows)]
    pub async fn serve(self, shutdown: CancellationToken) -> Result<()> {
        use tokio::net::windows::named_pipe::ServerOptions;
        use wt_radar_proto::default_pipe_name;

        let pipe_name = if self.socket_path.as_os_str().is_empty() {
            default_pipe_name().to_string()
        } else {
            self.socket_path.to_string_lossy().to_string()
        };

        info!(pipe = %pipe_name, "local Windows named pipe IPC server listening");

        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)?;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    break;
                }
                res = server.connect() => {
                    res?;
                    let connected = server;
                    server = ServerOptions::new().create(&pipe_name)?;
                    let state = Arc::clone(&self.state);
                    let child_ct = shutdown.child_token();
                    tokio::spawn(async move {
                        let _ = handle_stream_connection(connected, state, child_ct).await;
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct SubscriptionFilter {
    repo_hash: Option<String>,
    min_severity: Option<Severity>,
}

impl SubscriptionFilter {
    fn matches(&self, event: &IpcEvent) -> bool {
        match event {
            IpcEvent::CollisionNotification { collision, .. } => {
                if let Some(ref rh) = self.repo_hash {
                    if &collision.repo_hash != rh {
                        return false;
                    }
                }
                if let Some(min_sev) = self.min_severity {
                    if collision.severity < min_sev {
                        return false;
                    }
                }
                true
            }
            IpcEvent::StatusUpdate {
                highest_severity, ..
            } => {
                if let Some(min_sev) = self.min_severity {
                    match highest_severity {
                        Some(sev) => *sev >= min_sev,
                        None => true,
                    }
                } else {
                    true
                }
            }
            IpcEvent::CollisionResolved { .. } => true,
        }
    }
}

#[cfg(unix)]
async fn handle_unix_connection(
    stream: tokio::net::UnixStream,
    state: Arc<DaemonState>,
    shutdown: CancellationToken,
) -> Result<()> {
    handle_stream_connection(stream, state, shutdown).await
}

async fn handle_stream_connection<S>(
    stream: S,
    state: Arc<DaemonState>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let mut active_sub: Option<(broadcast::Receiver<IpcEvent>, SubscriptionFilter)> = None;

    loop {
        if let Some((ref mut rx, ref filter)) = active_sub {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                read_res = reader.read_line(&mut line) => {
                    let n = read_res?;
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim().to_string();
                    line.clear();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let (resp, sub_update) = process_request(&trimmed, &state).await;
                    let wire = encode_ndjson(&resp)?;
                    write_half.write_all(wire.as_bytes()).await?;
                    write_half.flush().await?;
                    match sub_update {
                        SubAction::Subscribe(new_filter) => {
                            active_sub = Some((state.event_tx.subscribe(), new_filter));
                        }
                        SubAction::Unsubscribe => {
                            active_sub = None;
                        }
                        SubAction::Keep => {}
                    }
                }
                evt_res = rx.recv() => {
                    match evt_res {
                        Ok(event) => {
                            if filter.matches(&event) {
                                let wire = encode_ndjson(&event)?;
                                write_half.write_all(wire.as_bytes()).await?;
                                write_half.flush().await?;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            debug!(skipped, "IPC subscriber lagged behind event stream");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        } else {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                read_res = reader.read_line(&mut line) => {
                    let n = read_res?;
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim().to_string();
                    line.clear();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let (resp, sub_update) = process_request(&trimmed, &state).await;
                    let wire = encode_ndjson(&resp)?;
                    write_half.write_all(wire.as_bytes()).await?;
                    write_half.flush().await?;
                    if let SubAction::Subscribe(new_filter) = sub_update {
                        active_sub = Some((state.event_tx.subscribe(), new_filter));
                    }
                }
            }
        }
    }

    Ok(())
}

enum SubAction {
    Keep,
    Subscribe(SubscriptionFilter),
    Unsubscribe,
}

async fn process_request(raw_line: &str, state: &Arc<DaemonState>) -> (IpcResponse, SubAction) {
    let req: IpcRequest = match decode_ndjson(raw_line) {
        Ok(r) => r,
        Err(err) => {
            return (
                IpcResponse::Error {
                    request_id: None,
                    code: "invalid_request".to_string(),
                    message: err.to_string(),
                },
                SubAction::Keep,
            );
        }
    };

    match req {
        IpcRequest::Ping { request_id } => (
            IpcResponse::Pong {
                request_id,
                protocol_version: PROTOCOL_VERSION,
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                uptime_secs: state.uptime_secs(),
            },
            SubAction::Keep,
        ),
        IpcRequest::GetStatus {
            request_id,
            repo_hash,
        } => {
            let snap = state.snapshot.read().await.clone();
            let active_worktrees = match &repo_hash {
                Some(rh) => snap
                    .worktrees
                    .into_iter()
                    .filter(|w| &w.repo_hash == rh)
                    .collect(),
                None => snap.worktrees,
            };
            let active_collisions = match &repo_hash {
                Some(rh) => snap
                    .collisions
                    .into_iter()
                    .filter(|c| &c.repo_hash == rh)
                    .collect(),
                None => snap.collisions,
            };
            let rss_bytes = if snap.rss_bytes > 0 {
                snap.rss_bytes
            } else {
                current_rss_bytes()
            };
            (
                IpcResponse::Status {
                    request_id,
                    active_worktrees,
                    active_collisions,
                    hub_connected: state.hub_connected.load(Ordering::Relaxed),
                    rss_bytes,
                },
                SubAction::Keep,
            )
        }
        IpcRequest::CheckFile {
            request_id,
            path,
            repo_root: _,
            worktree_id,
        } => {
            let normalized = normalize_rel_path(&path);
            let path_hash = state.engine.hasher().hash_path(&normalized);
            let is_critical_asset = state
                .engine
                .policy()
                .matches_critical_asset(&normalized)
                .is_some();
            let peers = state.remote_peers.read().await.clone();
            match state.engine.check_file(Path::new(&normalized), &peers) {
                Ok(mut collisions) => {
                    if let Some(ref wt_id) = worktree_id {
                        collisions.retain(|c| {
                            !(c.local_worktree_id == *wt_id && c.remote_worktree_id == *wt_id)
                        });
                    }
                    let highest_severity = collisions.iter().map(|c| c.severity).max();
                    (
                        IpcResponse::FileCheckResult {
                            request_id,
                            path: normalized,
                            path_hash,
                            collisions,
                            highest_severity,
                            is_critical_asset,
                        },
                        SubAction::Keep,
                    )
                }
                Err(err) => (
                    IpcResponse::Error {
                        request_id,
                        code: "check_failed".to_string(),
                        message: err.to_string(),
                    },
                    SubAction::Keep,
                ),
            }
        }
        IpcRequest::Subscribe {
            request_id,
            repo_hash,
            min_severity,
        } => {
            let subscription_id = Uuid::new_v4().to_string();
            (
                IpcResponse::Subscribed {
                    request_id,
                    subscription_id,
                },
                SubAction::Subscribe(SubscriptionFilter {
                    repo_hash,
                    min_severity,
                }),
            )
        }
        IpcRequest::Unsubscribe { request_id } => (
            IpcResponse::Unsubscribed { request_id },
            SubAction::Unsubscribe,
        ),
    }
}

/// Async IPC client for CLI subcommands (`status`, `check`, `prompt`, `tui`, `mcp`).
pub struct IpcClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl IpcClient {
    /// Create a client targeting `socket_path` (or `default_socket_path()`).
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.unwrap_or_else(default_socket_path),
            timeout: Duration::from_millis(500),
        }
    }

    /// Override connection/request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Send a single request and await a single response.
    #[cfg(unix)]
    pub async fn request(&self, req: &IpcRequest) -> Result<IpcResponse> {
        use tokio::net::UnixStream;

        let stream = tokio::time::timeout(self.timeout, UnixStream::connect(&self.socket_path))
            .await
            .context("timed out connecting to wt-radar daemon socket")?
            .with_context(|| {
                format!(
                    "failed to connect to wt-radar daemon at {}",
                    self.socket_path.display()
                )
            })?;

        let (read_half, mut write_half) = stream.into_split();
        let wire = encode_ndjson(req)?;
        write_half.write_all(wire.as_bytes()).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = tokio::time::timeout(self.timeout, reader.read_line(&mut line))
            .await
            .context("timed out reading IPC response")??;
        if n == 0 {
            return Err(anyhow!("IPC daemon closed connection before responding"));
        }
        Ok(decode_ndjson(&line)?)
    }

    #[cfg(windows)]
    pub async fn request(&self, req: &IpcRequest) -> Result<IpcResponse> {
        use tokio::net::windows::named_pipe::ClientOptions;

        let pipe = ClientOptions::new().open(&self.socket_path)?;
        let (read_half, mut write_half) = tokio::io::split(pipe);
        let wire = encode_ndjson(req)?;
        write_half.write_all(wire.as_bytes()).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = tokio::time::timeout(self.timeout, reader.read_line(&mut line))
            .await
            .context("timed out reading IPC response")??;
        if n == 0 {
            return Err(anyhow!("IPC daemon closed connection before responding"));
        }
        Ok(decode_ndjson(&line)?)
    }

    /// Perform a `Ping` handshake with the daemon.
    pub async fn ping(&self) -> Result<IpcResponse> {
        self.request(&IpcRequest::Ping {
            request_id: Some(Uuid::new_v4().to_string()),
        })
        .await
    }

    /// Request current daemon status.
    pub async fn get_status(&self, repo_hash: Option<String>) -> Result<IpcResponse> {
        self.request(&IpcRequest::GetStatus {
            request_id: Some(Uuid::new_v4().to_string()),
            repo_hash,
        })
        .await
    }

    /// Check a specific file path against the running daemon.
    pub async fn check_file(
        &self,
        path: String,
        repo_root: Option<String>,
        worktree_id: Option<String>,
    ) -> Result<IpcResponse> {
        self.request(&IpcRequest::CheckFile {
            request_id: Some(Uuid::new_v4().to_string()),
            path,
            repo_root,
            worktree_id,
        })
        .await
    }

    /// Open a persistent streaming subscription for `IpcEvent` notifications.
    #[cfg(unix)]
    pub async fn subscribe(
        &self,
        repo_hash: Option<String>,
        min_severity: Option<Severity>,
    ) -> Result<IpcSubscription> {
        use tokio::net::UnixStream;

        let stream = tokio::time::timeout(self.timeout, UnixStream::connect(&self.socket_path))
            .await
            .context("timed out connecting to wt-radar daemon socket")?
            .with_context(|| {
                format!(
                    "failed to connect to wt-radar daemon at {}",
                    self.socket_path.display()
                )
            })?;

        let (read_half, mut write_half) = stream.into_split();
        let req = IpcRequest::Subscribe {
            request_id: Some(Uuid::new_v4().to_string()),
            repo_hash,
            min_severity,
        };
        let wire = encode_ndjson(&req)?;
        write_half.write_all(wire.as_bytes()).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let mut ack_line = String::new();
        let n = tokio::time::timeout(self.timeout, reader.read_line(&mut ack_line))
            .await
            .context("timed out waiting for Subscribed ack")??;
        if n == 0 {
            return Err(anyhow!(
                "IPC daemon closed connection before Subscribed ack"
            ));
        }
        let ack: IpcResponse = decode_ndjson(&ack_line)?;
        let subscription_id = match ack {
            IpcResponse::Subscribed {
                subscription_id, ..
            } => subscription_id,
            IpcResponse::Error { code, message, .. } => {
                return Err(anyhow!("subscribe rejected ({code}): {message}"));
            }
            other => {
                return Err(anyhow!("unexpected subscribe response: {other:?}"));
            }
        };

        Ok(IpcSubscription {
            subscription_id,
            reader,
            write_half,
        })
    }
}

/// Active streaming IPC subscription handle.
#[cfg(unix)]
pub struct IpcSubscription {
    pub subscription_id: String,
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    write_half: tokio::net::unix::OwnedWriteHalf,
}

#[cfg(unix)]
impl IpcSubscription {
    /// Receive the next streamed `IpcEvent` from the daemon.
    pub async fn next_event(&mut self) -> Result<Option<IpcEvent>> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let event: IpcEvent = decode_ndjson(&line)?;
        Ok(Some(event))
    }

    /// Gracefully send `Unsubscribe` and read the `Unsubscribed` acknowledgement.
    pub async fn unsubscribe(mut self) -> Result<()> {
        let wire = encode_ndjson(&IpcRequest::Unsubscribe {
            request_id: Some(Uuid::new_v4().to_string()),
        })?;
        self.write_half.write_all(wire.as_bytes()).await?;
        self.write_half.flush().await?;
        Ok(())
    }
}
