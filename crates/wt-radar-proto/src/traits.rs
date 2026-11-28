//! Core abstraction traits and in-memory/mock implementations for storage,
//! pub/sub event distribution, filesystem watching, and collision detection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{broadcast, RwLock};

use crate::domain::{now_unix_ms, CollisionEvent, SyncStateDelta, WorktreeState};
use crate::policy::PolicyConfig;

// ---------------------------------------------------------------------------
// StateStore
// ---------------------------------------------------------------------------

/// Errors returned by [`StateStore`] implementations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("worktree not found: repo={repo_hash}, worktree={worktree_id}")]
    NotFound {
        repo_hash: String,
        worktree_id: String,
    },
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// Ephemeral, lease-TTL-aware storage of active worktree states.
#[async_trait]
pub trait StateStore: Send + Sync {
    /// Insert or update a worktree state, resetting its lease using `state.lease_ttl_secs`.
    async fn upsert_worktree(&self, state: WorktreeState) -> Result<(), StoreError>;

    /// Extend an existing worktree's lease by `ttl_secs`, returning the new expiration
    /// timestamp in Unix milliseconds.
    async fn renew_lease(
        &self,
        repo_hash: &str,
        worktree_id: &str,
        ttl_secs: u32,
    ) -> Result<u64, StoreError>;

    /// Remove a worktree explicitly. Returns `true` if the entry existed.
    async fn remove_worktree(&self, repo_hash: &str, worktree_id: &str)
        -> Result<bool, StoreError>;

    /// Fetch a non-expired worktree state.
    async fn get_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<Option<WorktreeState>, StoreError>;

    /// List all non-expired worktrees for a given repository hash.
    async fn list_worktrees(&self, repo_hash: &str) -> Result<Vec<WorktreeState>, StoreError>;

    /// List all non-expired worktrees across all repositories.
    async fn list_all_worktrees(&self) -> Result<Vec<WorktreeState>, StoreError>;

    /// Evict expired leases and return `(repo_hash, worktree_id)` pairs that were removed.
    async fn evict_expired(&self) -> Result<Vec<(String, String)>, StoreError>;
}

#[derive(Debug, Clone)]
struct StoredWorktree {
    state: WorktreeState,
    expires_at: Instant,
}

/// Thread-safe in-memory [`StateStore`] with lease TTL expiration.
#[derive(Debug, Default)]
pub struct InMemoryStateStore {
    entries: RwLock<HashMap<(String, String), StoredWorktree>>,
    default_ttl: Option<Duration>,
}

impl InMemoryStateStore {
    /// Create a new empty in-memory store.
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            default_ttl: None,
        }
    }

    /// Create an in-memory store with a fallback TTL when `state.lease_ttl_secs == 0`.
    pub fn with_fallback_ttl(ttl: Duration) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            default_ttl: Some(ttl),
        }
    }

    /// Insert or update a worktree with an explicit sub-second/custom TTL duration
    /// (useful for deterministic unit tests and custom eviction policies).
    pub async fn upsert_worktree_with_ttl(&self, state: WorktreeState, ttl: Duration) {
        let key = (state.repo_hash.clone(), state.worktree_id.clone());
        let expires_at = Instant::now() + ttl;
        let mut guard = self.entries.write().await;
        guard.insert(key, StoredWorktree { state, expires_at });
    }

    fn effective_ttl(&self, lease_ttl_secs: u32) -> Duration {
        if lease_ttl_secs > 0 {
            Duration::from_secs(u64::from(lease_ttl_secs))
        } else {
            self.default_ttl.unwrap_or(Duration::from_secs(60))
        }
    }
}

#[async_trait]
impl StateStore for InMemoryStateStore {
    async fn upsert_worktree(&self, state: WorktreeState) -> Result<(), StoreError> {
        let ttl = self.effective_ttl(state.lease_ttl_secs);
        self.upsert_worktree_with_ttl(state, ttl).await;
        Ok(())
    }

    async fn renew_lease(
        &self,
        repo_hash: &str,
        worktree_id: &str,
        ttl_secs: u32,
    ) -> Result<u64, StoreError> {
        let ttl = self.effective_ttl(ttl_secs);
        let now = Instant::now();
        let mut guard = self.entries.write().await;
        let key = (repo_hash.to_string(), worktree_id.to_string());
        match guard.get_mut(&key) {
            Some(entry) if entry.expires_at > now => {
                entry.expires_at = now + ttl;
                entry.state.lease_ttl_secs = ttl_secs;
                Ok(now_unix_ms().saturating_add(ttl.as_millis() as u64))
            }
            _ => {
                guard.remove(&key);
                Err(StoreError::NotFound {
                    repo_hash: repo_hash.to_string(),
                    worktree_id: worktree_id.to_string(),
                })
            }
        }
    }

    async fn remove_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<bool, StoreError> {
        let mut guard = self.entries.write().await;
        Ok(guard
            .remove(&(repo_hash.to_string(), worktree_id.to_string()))
            .is_some())
    }

    async fn get_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<Option<WorktreeState>, StoreError> {
        let now = Instant::now();
        let guard = self.entries.read().await;
        let key = (repo_hash.to_string(), worktree_id.to_string());
        Ok(guard
            .get(&key)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| entry.state.clone()))
    }

    async fn list_worktrees(&self, repo_hash: &str) -> Result<Vec<WorktreeState>, StoreError> {
        let now = Instant::now();
        let guard = self.entries.read().await;
        Ok(guard
            .iter()
            .filter(|((r, _), entry)| r == repo_hash && entry.expires_at > now)
            .map(|(_, entry)| entry.state.clone())
            .collect())
    }

    async fn list_all_worktrees(&self) -> Result<Vec<WorktreeState>, StoreError> {
        let now = Instant::now();
        let guard = self.entries.read().await;
        Ok(guard
            .values()
            .filter(|entry| entry.expires_at > now)
            .map(|entry| entry.state.clone())
            .collect())
    }

    async fn evict_expired(&self) -> Result<Vec<(String, String)>, StoreError> {
        let now = Instant::now();
        let mut guard = self.entries.write().await;
        let expired: Vec<(String, String)> = guard
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &expired {
            guard.remove(key);
        }
        Ok(expired)
    }
}

// ---------------------------------------------------------------------------
// PubSubBus
// ---------------------------------------------------------------------------

/// Errors returned by [`PubSubBus`] implementations.
#[derive(Debug, Error)]
pub enum BusError {
    #[error("pub/sub error: {0}")]
    Transport(String),
}

/// Event message routed across a [`PubSubBus`] topic (typically keyed by `repo_hash`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BusMessage {
    Delta(SyncStateDelta),
    Collision(CollisionEvent),
    WorktreeExpired {
        repo_hash: String,
        worktree_id: String,
        expired_at_ms: u64,
    },
}

/// Asynchronous topic-based fan-out pub/sub bus (in-memory for single-node hub,
/// Redis Pub/Sub for multi-replica deployments).
#[async_trait]
pub trait PubSubBus: Send + Sync {
    /// Publish a message to `topic`, returning the number of active subscribers notified.
    async fn publish(&self, topic: &str, message: BusMessage) -> Result<usize, BusError>;

    /// Subscribe to a topic and receive future [`BusMessage`] items.
    async fn subscribe(&self, topic: &str) -> Result<broadcast::Receiver<BusMessage>, BusError>;
}

/// Tokio broadcast-channel backed [`PubSubBus`] implementation.
#[derive(Debug)]
pub struct InMemoryPubSub {
    capacity: usize,
    topics: RwLock<HashMap<String, broadcast::Sender<BusMessage>>>,
}

impl Default for InMemoryPubSub {
    fn default() -> Self {
        Self::new(256)
    }
}

impl InMemoryPubSub {
    /// Create a new in-memory bus with the given per-topic ring buffer capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            topics: RwLock::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl PubSubBus for InMemoryPubSub {
    async fn publish(&self, topic: &str, message: BusMessage) -> Result<usize, BusError> {
        let sender = {
            let guard = self.topics.read().await;
            guard.get(topic).cloned()
        };
        match sender {
            Some(tx) => Ok(tx.send(message).unwrap_or(0)),
            None => Ok(0),
        }
    }

    async fn subscribe(&self, topic: &str) -> Result<broadcast::Receiver<BusMessage>, BusError> {
        let mut guard = self.topics.write().await;
        let tx = guard
            .entry(topic.to_string())
            .or_insert_with(|| broadcast::channel(self.capacity).0);
        Ok(tx.subscribe())
    }
}

// ---------------------------------------------------------------------------
// FsWatcher
// ---------------------------------------------------------------------------

/// Errors returned by [`FsWatcher`] implementations.
#[derive(Debug, Error)]
pub enum WatchError {
    #[error("failed to watch path {path}: {reason}")]
    WatchFailed { path: PathBuf, reason: String },
    #[error("path is not currently watched: {0}")]
    NotWatched(PathBuf),
}

/// Kind of filesystem change emitted by an [`FsWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsEventKind {
    Created,
    Modified,
    Removed,
    Renamed,
    Rescan,
}

/// Normalized filesystem event consumed by the debouncer and scanner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEvent {
    pub path: PathBuf,
    pub kind: FsEventKind,
    pub timestamp_ms: u64,
}

/// Abstraction over OS filesystem watchers (`notify`) for clean unit testing.
pub trait FsWatcher: Send {
    fn watch(&mut self, path: &Path) -> Result<(), WatchError>;
    fn unwatch(&mut self, path: &Path) -> Result<(), WatchError>;
    fn next_event(&mut self) -> Option<FsEvent>;
    fn watched_paths(&self) -> Vec<PathBuf>;
}

/// Deterministic in-memory mock [`FsWatcher`] for testing the core engine without OS I/O.
#[derive(Debug, Default)]
pub struct MockFsWatcher {
    watched: HashSet<PathBuf>,
    events: VecDeque<FsEvent>,
}

impl MockFsWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a synthetic filesystem event to be returned by `next_event()`.
    pub fn push_event(&mut self, event: FsEvent) {
        self.events.push_back(event);
    }

    /// Number of queued events remaining.
    pub fn pending_events(&self) -> usize {
        self.events.len()
    }
}

impl FsWatcher for MockFsWatcher {
    fn watch(&mut self, path: &Path) -> Result<(), WatchError> {
        self.watched.insert(path.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> Result<(), WatchError> {
        if self.watched.remove(path) {
            Ok(())
        } else {
            Err(WatchError::NotWatched(path.to_path_buf()))
        }
    }

    fn next_event(&mut self) -> Option<FsEvent> {
        self.events.pop_front()
    }

    fn watched_paths(&self) -> Vec<PathBuf> {
        self.watched.iter().cloned().collect()
    }
}

// ---------------------------------------------------------------------------
// CollisionDetector
// ---------------------------------------------------------------------------

/// Core four-tier collision detection contract implemented by `wt-radar-core`.
pub trait CollisionDetector: Send + Sync {
    /// Compare `local` worktree changes against `peers` under `policy` and return
    /// all detected collisions ordered by severity/tier.
    fn detect(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_worktree(repo_hash: &str, worktree_id: &str, ttl_secs: u32) -> WorktreeState {
        WorktreeState {
            worktree_id: worktree_id.into(),
            repo_hash: repo_hash.into(),
            branch_hash: "branch-h".into(),
            local_branch: Some("main".into()),
            local_root: None,
            developer_id: "dev-1".into(),
            agent_id: None,
            base_commit_hash: "abc123".into(),
            changes: vec![],
            updated_at_ms: now_unix_ms(),
            lease_ttl_secs: ttl_secs,
        }
    }

    #[tokio::test]
    async fn in_memory_state_store_expires_leases_and_supports_renewal() {
        let store = InMemoryStateStore::new();
        let wt_short = sample_worktree("repo-1", "wt-short", 1);
        let wt_long = sample_worktree("repo-1", "wt-long", 60);

        store
            .upsert_worktree_with_ttl(wt_short, Duration::from_millis(30))
            .await;
        store.upsert_worktree(wt_long).await.unwrap();

        assert_eq!(store.list_worktrees("repo-1").await.unwrap().len(), 2);

        // Renew wt-long lease and confirm returned expiry is in the future.
        let renewed_ms = store.renew_lease("repo-1", "wt-long", 120).await.unwrap();
        assert!(renewed_ms > now_unix_ms());

        // Wait past wt-short's 30ms TTL.
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Read paths automatically hide expired entries.
        assert!(store
            .get_worktree("repo-1", "wt-short")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_worktree("repo-1", "wt-long")
            .await
            .unwrap()
            .is_some());
        assert_eq!(store.list_worktrees("repo-1").await.unwrap().len(), 1);

        // Eviction reports the expired worktree and cleans up internal map state.
        let evicted = store.evict_expired().await.unwrap();
        assert_eq!(
            evicted,
            vec![("repo-1".to_string(), "wt-short".to_string())]
        );
        assert!(store.evict_expired().await.unwrap().is_empty());

        // Renewing an evicted worktree fails with NotFound.
        let err = store
            .renew_lease("repo-1", "wt-short", 60)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::NotFound { .. }));

        // list_all_worktrees and remove_worktree behave consistently.
        assert_eq!(store.list_all_worktrees().await.unwrap().len(), 1);
        assert!(store.remove_worktree("repo-1", "wt-long").await.unwrap());
        assert!(!store.remove_worktree("repo-1", "wt-long").await.unwrap());
        assert!(store.list_all_worktrees().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn in_memory_pubsub_broadcasts_to_topic_subscribers() {
        let bus = InMemoryPubSub::new(16);
        let mut rx1 = bus.subscribe("repo-a").await.unwrap();
        let mut rx2 = bus.subscribe("repo-a").await.unwrap();

        let msg = BusMessage::WorktreeExpired {
            repo_hash: "repo-a".into(),
            worktree_id: "wt-9".into(),
            expired_at_ms: 1_700_000_000_000,
        };
        let delivered = bus.publish("repo-a", msg.clone()).await.unwrap();
        assert_eq!(delivered, 2);

        assert_eq!(rx1.recv().await.unwrap(), msg);
        assert_eq!(rx2.recv().await.unwrap(), msg);

        // Unsubscribed topic delivers to 0 receivers without error.
        assert_eq!(bus.publish("repo-empty", msg).await.unwrap(), 0);
    }

    #[test]
    fn mock_fs_watcher_tracks_paths_and_fifo_events() {
        let mut watcher = MockFsWatcher::new();
        let root = PathBuf::from("/tmp/wt-1");
        watcher.watch(&root).unwrap();
        assert_eq!(watcher.watched_paths(), vec![root.clone()]);

        let ev = FsEvent {
            path: root.join("src/lib.rs"),
            kind: FsEventKind::Modified,
            timestamp_ms: 1234,
        };
        watcher.push_event(ev.clone());
        assert_eq!(watcher.pending_events(), 1);
        assert_eq!(watcher.next_event(), Some(ev));
        assert_eq!(watcher.next_event(), None);

        watcher.unwatch(&root).unwrap();
        assert!(watcher.unwatch(&root).is_err());
    }
}
