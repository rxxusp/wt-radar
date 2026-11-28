//! Automatic background worktree lease expiration reaper.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use wt_radar_proto::{now_unix_ms, BusMessage, PubSubBus, StateStore, StoreError};

use crate::matcher::short_hash;
use crate::metrics;

/// Periodically evicts expired worktree leases from [`StateStore`] and publishes
/// [`BusMessage::WorktreeExpired`] notifications to [`PubSubBus`].
pub struct LeaseReaper {
    store: Arc<dyn StateStore>,
    pubsub: Arc<dyn PubSubBus>,
    interval: Duration,
}

impl LeaseReaper {
    pub fn new(
        store: Arc<dyn StateStore>,
        pubsub: Arc<dyn PubSubBus>,
        interval: Duration,
    ) -> Self {
        Self {
            store,
            pubsub,
            interval: interval.max(Duration::from_millis(10)),
        }
    }

    /// Execute a single eviction sweep and broadcast expiration notifications.
    pub async fn reap_once(&self) -> Result<Vec<(String, String)>, StoreError> {
        let expired = self.store.evict_expired().await?;
        let now_ms = now_unix_ms();

        if !expired.is_empty() {
            metrics::inc_leases_expired(expired.len() as u64);
            for (repo_hash, worktree_id) in &expired {
                tracing::info!(
                    repo_hash = short_hash(repo_hash),
                    worktree_id = %worktree_id,
                    "evicted expired worktree lease"
                );
                let msg = BusMessage::WorktreeExpired {
                    repo_hash: repo_hash.clone(),
                    worktree_id: worktree_id.clone(),
                    expired_at_ms: now_ms,
                };
                if let Err(err) = self.pubsub.publish(repo_hash, msg).await {
                    tracing::warn!(
                        repo_hash = short_hash(repo_hash),
                        worktree_id = %worktree_id,
                        error = %err,
                        "failed to publish WorktreeExpired notification"
                    );
                }
            }
        }

        if let Ok(active) = self.store.list_all_worktrees().await {
            metrics::set_active_worktrees(active.len());
        }

        Ok(expired)
    }

    /// Run the periodic reaper loop until `shutdown` transitions to `true`.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        tracing::info!("lease expiration reaper shutting down");
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if let Err(err) = self.reap_once().await {
                        tracing::error!(error = %err, "lease reaper sweep failed");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_radar_proto::{InMemoryPubSub, InMemoryStateStore, WorktreeState};

    fn make_wt(repo: &str, wt: &str) -> WorktreeState {
        WorktreeState {
            worktree_id: wt.into(),
            repo_hash: repo.into(),
            branch_hash: "branch-h".into(),
            local_branch: None,
            local_root: None,
            developer_id: "dev-1".into(),
            agent_id: None,
            base_commit_hash: "base-h".into(),
            changes: vec![],
            updated_at_ms: now_unix_ms(),
            lease_ttl_secs: 1,
        }
    }

    #[tokio::test]
    async fn reaper_evicts_expired_leases_and_publishes_worktree_expired() {
        let store = Arc::new(InMemoryStateStore::new());
        let pubsub = Arc::new(InMemoryPubSub::new(32));

        let mut rx = pubsub.subscribe("repo-alpha").await.unwrap();

        store
            .upsert_worktree_with_ttl(make_wt("repo-alpha", "wt-expiring"), Duration::from_millis(25))
            .await;
        store
            .upsert_worktree_with_ttl(make_wt("repo-alpha", "wt-alive"), Duration::from_secs(60))
            .await;

        let reaper = LeaseReaper::new(
            store.clone(),
            pubsub.clone(),
            Duration::from_millis(20),
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(reaper.run(shutdown_rx));

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected WorktreeExpired broadcast")
            .expect("broadcast recv ok");

        match received {
            BusMessage::WorktreeExpired {
                repo_hash,
                worktree_id,
                expired_at_ms,
            } => {
                assert_eq!(repo_hash, "repo-alpha");
                assert_eq!(worktree_id, "wt-expiring");
                assert!(expired_at_ms > 0);
            }
            other => panic!("unexpected bus message: {other:?}"),
        }

        let remaining = store.list_worktrees("repo-alpha").await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].worktree_id, "wt-alive");

        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    }
}
