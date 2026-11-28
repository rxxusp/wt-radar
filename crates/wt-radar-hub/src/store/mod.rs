//! Pluggable state storage and pub/sub backends for Team Mode and Fleet Mode.

pub mod nats;
pub mod postgres;
pub mod redis;
pub mod sqlite;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use wt_radar_proto::{
    CollisionEvent, InMemoryPubSub, InMemoryStateStore, PubSubBus, StateStore, StoreError,
};

use crate::config::{HubConfig, PubSubBackend, StorageBackend};

pub use nats::NatsPubSub;
pub use postgres::PostgresStateStore;
pub use redis::{RedisPubSub, RedisStateStore};
pub use sqlite::SqliteStateStore;

/// Structured privacy-preserving audit event recorded by the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub event_type: String,
    pub repo_hash: String,
    pub worktree_id: Option<String>,
    pub actor_id: Option<String>,
    pub detail_json: String,
    pub created_at_ms: u64,
}

/// Optional persistence sink for recent collisions and audit records.
#[async_trait]
pub trait HubAuditStore: Send + Sync {
    async fn record_collision(&self, event: &CollisionEvent) -> Result<(), StoreError>;
    async fn recent_collision_count(&self) -> Result<usize, StoreError>;
    async fn record_audit(&self, record: &AuditRecord) -> Result<(), StoreError>;
}

/// Backend readiness/connectivity probe used by `/readyz` and gRPC `CheckHealth`.
#[async_trait]
pub trait StoreHealthCheck: Send + Sync {
    async fn check_ready(&self) -> Result<(), StoreError>;
    fn backend_name(&self) -> &'static str;
}

/// Bounded in-memory audit & recent-collision store used with memory/redis backends.
#[derive(Debug)]
pub struct InMemoryAuditStore {
    max_entries: usize,
    collisions: RwLock<VecDeque<CollisionEvent>>,
    audits: RwLock<VecDeque<AuditRecord>>,
}

impl Default for InMemoryAuditStore {
    fn default() -> Self {
        Self::new(500)
    }
}

impl InMemoryAuditStore {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            collisions: RwLock::new(VecDeque::new()),
            audits: RwLock::new(VecDeque::new()),
        }
    }
}

#[async_trait]
impl HubAuditStore for InMemoryAuditStore {
    async fn record_collision(&self, event: &CollisionEvent) -> Result<(), StoreError> {
        let mut guard = self.collisions.write().await;
        if guard.len() >= self.max_entries {
            guard.pop_front();
        }
        guard.push_back(event.clone());
        Ok(())
    }

    async fn recent_collision_count(&self) -> Result<usize, StoreError> {
        Ok(self.collisions.read().await.len())
    }

    async fn record_audit(&self, record: &AuditRecord) -> Result<(), StoreError> {
        let mut guard = self.audits.write().await;
        if guard.len() >= self.max_entries {
            guard.pop_front();
        }
        guard.push_back(record.clone());
        Ok(())
    }
}

/// Health checker backed by `InMemoryStateStore` (always ready).
#[derive(Debug, Default)]
pub struct MemoryHealthCheck;

#[async_trait]
impl StoreHealthCheck for MemoryHealthCheck {
    async fn check_ready(&self) -> Result<(), StoreError> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory"
    }
}

/// Bundle of wired storage, pub/sub, audit, and readiness dependencies.
pub struct HubStores {
    pub state_store: Arc<dyn StateStore>,
    pub pubsub: Arc<dyn PubSubBus>,
    pub audit_store: Arc<dyn HubAuditStore>,
    pub health_check: Arc<dyn StoreHealthCheck>,
}

/// Wire state storage and pub/sub backends cleanly from [`HubConfig`].
pub async fn build_stores(config: &HubConfig) -> anyhow::Result<HubStores> {
    let default_ttl = Duration::from_secs(u64::from(config.lease_ttl_secs));

    let (state_store, audit_store, health_check): (
        Arc<dyn StateStore>,
        Arc<dyn HubAuditStore>,
        Arc<dyn StoreHealthCheck>,
    ) = match config.storage {
        StorageBackend::Memory => {
            let store = Arc::new(InMemoryStateStore::with_fallback_ttl(default_ttl));
            let audit = Arc::new(InMemoryAuditStore::default());
            let health = Arc::new(MemoryHealthCheck);
            (store, audit, health)
        }
        StorageBackend::Sqlite => {
            let store = Arc::new(SqliteStateStore::open(
                &config.sqlite_path,
                config.lease_ttl_secs,
            )?);
            (store.clone(), store.clone(), store)
        }
        StorageBackend::Postgres => {
            let url = config
                .database_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--database-url is required for postgres storage"))?;
            let store = Arc::new(PostgresStateStore::connect(url, config.lease_ttl_secs).await?);
            (store.clone(), store.clone(), store)
        }
        StorageBackend::Redis => {
            let url = config
                .redis_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--redis-url is required for redis storage"))?;
            let store = Arc::new(RedisStateStore::connect(url, config.lease_ttl_secs).await?);
            let audit = Arc::new(InMemoryAuditStore::default());
            (store.clone(), audit, store)
        }
    };

    let pubsub: Arc<dyn PubSubBus> = match config.pubsub {
        PubSubBackend::Memory => Arc::new(InMemoryPubSub::new(512)),
        PubSubBackend::Redis => {
            let url = config
                .redis_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--redis-url is required for redis pubsub"))?;
            Arc::new(RedisPubSub::connect(url, 512).await?)
        }
        PubSubBackend::Nats => {
            let url = config
                .nats_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--nats-url is required for nats pubsub"))?;
            Arc::new(NatsPubSub::connect(url, 512).await?)
        }
    };

    Ok(HubStores {
        state_store,
        pubsub,
        audit_store,
        health_check,
    })
}
