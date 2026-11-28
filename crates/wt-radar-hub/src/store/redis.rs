//! Valkey / Redis-backed [`StateStore`] (with native TTL keys) and [`PubSubBus`]
//! for multi-replica Fleet Mode deployments.

use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use futures::StreamExt;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use tokio::sync::broadcast;
use wt_radar_proto::{
    now_unix_ms, BusError, BusMessage, PubSubBus, StateStore, StoreError, WorktreeState,
};

use crate::matcher::sanitize_worktree_state;
use crate::store::StoreHealthCheck;

const REPOS_INDEX_KEY: &str = "wt_radar:repos";

fn lease_key(repo_hash: &str, worktree_id: &str) -> String {
    format!("wt_radar:lease:{repo_hash}:{worktree_id}")
}

fn repo_worktrees_key(repo_hash: &str) -> String {
    format!("wt_radar:repo:{repo_hash}:worktrees")
}

/// Format the Redis Pub/Sub channel name for a topic (`repo_hash`).
pub fn redis_channel_for_topic(topic: &str) -> String {
    format!("wt_radar:pubsub:{topic}")
}

/// Valkey / Redis [`StateStore`] storing serialized hashed worktree states with Redis key TTLs.
#[derive(Clone)]
pub struct RedisStateStore {
    conn: ConnectionManager,
    default_ttl_secs: u32,
}

impl RedisStateStore {
    /// Connect to a Redis or Valkey instance via a reusable [`ConnectionManager`].
    pub async fn connect(redis_url: &str, default_ttl_secs: u32) -> Result<Self, StoreError> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("invalid redis URL: {e}")))?;
        let conn = ConnectionManager::new(client)
            .await
            .map_err(|e| StoreError::Backend(format!("redis connect failed: {e}")))?;
        Ok(Self {
            conn,
            default_ttl_secs: default_ttl_secs.max(1),
        })
    }

    fn effective_ttl_secs(&self, ttl_secs: u32) -> u64 {
        u64::from(if ttl_secs > 0 {
            ttl_secs
        } else {
            self.default_ttl_secs
        })
    }
}

#[async_trait]
impl StateStore for RedisStateStore {
    async fn upsert_worktree(&self, mut state: WorktreeState) -> Result<(), StoreError> {
        sanitize_worktree_state(&mut state);
        let ttl_secs = self.effective_ttl_secs(state.lease_ttl_secs);
        let key = lease_key(&state.repo_hash, &state.worktree_id);
        let repo_set = repo_worktrees_key(&state.repo_hash);
        let json = serde_json::to_string(&state)
            .map_err(|e| StoreError::Backend(format!("serialize worktree: {e}")))?;

        let mut conn = self.conn.clone();
        conn.set_ex::<_, _, ()>(&key, json, ttl_secs)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SET EX failed: {e}")))?;
        conn.sadd::<_, _, ()>(&repo_set, &state.worktree_id)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SADD repo worktrees failed: {e}")))?;
        conn.sadd::<_, _, ()>(REPOS_INDEX_KEY, &state.repo_hash)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SADD repos failed: {e}")))?;
        Ok(())
    }

    async fn renew_lease(
        &self,
        repo_hash: &str,
        worktree_id: &str,
        ttl_secs: u32,
    ) -> Result<u64, StoreError> {
        let ttl = self.effective_ttl_secs(ttl_secs);
        let key = lease_key(repo_hash, worktree_id);
        let mut conn = self.conn.clone();

        let exists: bool = conn
            .exists(&key)
            .await
            .map_err(|e| StoreError::Backend(format!("redis EXISTS failed: {e}")))?;
        if !exists {
            return Err(StoreError::NotFound {
                repo_hash: repo_hash.to_string(),
                worktree_id: worktree_id.to_string(),
            });
        }

        let updated: bool = conn
            .expire(&key, ttl as i64)
            .await
            .map_err(|e| StoreError::Backend(format!("redis EXPIRE failed: {e}")))?;
        if !updated {
            return Err(StoreError::NotFound {
                repo_hash: repo_hash.to_string(),
                worktree_id: worktree_id.to_string(),
            });
        }

        Ok(now_unix_ms().saturating_add(ttl.saturating_mul(1_000)))
    }

    async fn remove_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<bool, StoreError> {
        let key = lease_key(repo_hash, worktree_id);
        let repo_set = repo_worktrees_key(repo_hash);
        let mut conn = self.conn.clone();

        let deleted: usize = conn
            .del(&key)
            .await
            .map_err(|e| StoreError::Backend(format!("redis DEL failed: {e}")))?;
        let _: usize = conn
            .srem(&repo_set, worktree_id)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SREM failed: {e}")))?;
        Ok(deleted > 0)
    }

    async fn get_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<Option<WorktreeState>, StoreError> {
        let key = lease_key(repo_hash, worktree_id);
        let mut conn = self.conn.clone();
        let raw: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| StoreError::Backend(format!("redis GET failed: {e}")))?;
        match raw {
            Some(s) => {
                let state: WorktreeState = serde_json::from_str(&s)
                    .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
                Ok(Some(state))
            }
            None => Ok(None),
        }
    }

    async fn list_worktrees(&self, repo_hash: &str) -> Result<Vec<WorktreeState>, StoreError> {
        let repo_set = repo_worktrees_key(repo_hash);
        let mut conn = self.conn.clone();
        let wt_ids: Vec<String> = conn
            .smembers(&repo_set)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SMEMBERS failed: {e}")))?;

        let mut out = Vec::new();
        for wt_id in wt_ids {
            if let Some(state) = self.get_worktree(repo_hash, &wt_id).await? {
                out.push(state);
            }
        }
        Ok(out)
    }

    async fn list_all_worktrees(&self) -> Result<Vec<WorktreeState>, StoreError> {
        let mut conn = self.conn.clone();
        let repos: Vec<String> = conn
            .smembers(REPOS_INDEX_KEY)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SMEMBERS repos failed: {e}")))?;

        let mut all = Vec::new();
        for repo in repos {
            all.extend(self.list_worktrees(&repo).await?);
        }
        Ok(all)
    }

    async fn evict_expired(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut conn = self.conn.clone();
        let repos: Vec<String> = conn
            .smembers(REPOS_INDEX_KEY)
            .await
            .map_err(|e| StoreError::Backend(format!("redis SMEMBERS repos failed: {e}")))?;

        let mut expired = Vec::new();
        for repo in repos {
            let repo_set = repo_worktrees_key(&repo);
            let wt_ids: Vec<String> = conn
                .smembers(&repo_set)
                .await
                .map_err(|e| StoreError::Backend(format!("redis SMEMBERS failed: {e}")))?;

            let mut alive_count = 0usize;
            for wt_id in wt_ids {
                let key = lease_key(&repo, &wt_id);
                let exists: bool = conn
                    .exists(&key)
                    .await
                    .map_err(|e| StoreError::Backend(format!("redis EXISTS failed: {e}")))?;
                if !exists {
                    let _: usize = conn
                        .srem(&repo_set, &wt_id)
                        .await
                        .map_err(|e| StoreError::Backend(format!("redis SREM failed: {e}")))?;
                    expired.push((repo.clone(), wt_id));
                } else {
                    alive_count += 1;
                }
            }

            if alive_count == 0 {
                let _: usize = conn
                    .srem(REPOS_INDEX_KEY, &repo)
                    .await
                    .map_err(|e| StoreError::Backend(format!("redis SREM repo failed: {e}")))?;
            }
        }

        Ok(expired)
    }
}

#[async_trait]
impl StoreHealthCheck for RedisStateStore {
    async fn check_ready(&self) -> Result<(), StoreError> {
        let mut conn = self.conn.clone();
        let pong: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|e| StoreError::Backend(format!("redis PING failed: {e}")))?;
        if pong.eq_ignore_ascii_case("PONG") {
            Ok(())
        } else {
            Err(StoreError::Backend(format!(
                "unexpected redis PING response: {pong}"
            )))
        }
    }

    fn backend_name(&self) -> &'static str {
        "redis"
    }
}

/// Valkey / Redis Pub/Sub [`PubSubBus`] for cross-replica hub event fan-out.
pub struct RedisPubSub {
    client: redis::Client,
    publish_conn: ConnectionManager,
    capacity: usize,
    topics: Arc<DashMap<String, broadcast::Sender<BusMessage>>>,
}

impl RedisPubSub {
    pub async fn connect(redis_url: &str, capacity: usize) -> Result<Self, BusError> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| BusError::Transport(format!("invalid redis URL: {e}")))?;
        let publish_conn = ConnectionManager::new(client.clone())
            .await
            .map_err(|e| BusError::Transport(format!("redis pubsub connect failed: {e}")))?;
        Ok(Self {
            client,
            publish_conn,
            capacity: capacity.max(16),
            topics: Arc::new(DashMap::new()),
        })
    }
}

#[async_trait]
impl PubSubBus for RedisPubSub {
    async fn publish(&self, topic: &str, message: BusMessage) -> Result<usize, BusError> {
        let channel = redis_channel_for_topic(topic);
        let payload = serde_json::to_string(&message)
            .map_err(|e| BusError::Transport(format!("serialize BusMessage: {e}")))?;
        let mut conn = self.publish_conn.clone();
        let receivers: usize = conn
            .publish(&channel, payload)
            .await
            .map_err(|e| BusError::Transport(format!("redis PUBLISH failed: {e}")))?;
        Ok(receivers)
    }

    async fn subscribe(&self, topic: &str) -> Result<broadcast::Receiver<BusMessage>, BusError> {
        if let Some(tx) = self.topics.get(topic) {
            return Ok(tx.subscribe());
        }

        let (tx, rx) = broadcast::channel(self.capacity);
        let mut pubsub = self
            .client
            .get_async_pubsub()
            .await
            .map_err(|e| BusError::Transport(format!("redis get_async_pubsub failed: {e}")))?;

        let channel = redis_channel_for_topic(topic);
        pubsub
            .subscribe(&channel)
            .await
            .map_err(|e| BusError::Transport(format!("redis SUBSCRIBE failed: {e}")))?;

        self.topics.insert(topic.to_string(), tx.clone());
        let topics_ref = Arc::clone(&self.topics);
        let topic_name = topic.to_string();

        tokio::spawn(async move {
            let mut stream = pubsub.into_on_message();
            while let Some(msg) = stream.next().await {
                if tx.receiver_count() == 0 {
                    topics_ref.remove(&topic_name);
                    break;
                }
                match msg.get_payload::<String>() {
                    Ok(raw) => match serde_json::from_str::<BusMessage>(&raw) {
                        Ok(bus_msg) => {
                            let _ = tx.send(bus_msg);
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to decode Redis BusMessage");
                        }
                    },
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to read Redis pubsub payload");
                    }
                }
            }
            topics_ref.remove(&topic_name);
        });

        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_key_and_channel_helpers_use_hashed_namespaces() {
        assert_eq!(lease_key("repo123", "wt-a"), "wt_radar:lease:repo123:wt-a");
        assert_eq!(
            repo_worktrees_key("repo123"),
            "wt_radar:repo:repo123:worktrees"
        );
        assert_eq!(
            redis_channel_for_topic("repo123"),
            "wt_radar:pubsub:repo123"
        );
    }
}
