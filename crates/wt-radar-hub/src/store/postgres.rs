//! PostgreSQL-backed [`StateStore`] and [`HubAuditStore`] for Fleet Mode.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_postgres::{Client, NoTls};
use wt_radar_proto::{now_unix_ms, CollisionEvent, StateStore, StoreError, WorktreeState};

use crate::matcher::sanitize_worktree_state;
use crate::store::{AuditRecord, HubAuditStore, StoreHealthCheck};

/// Idempotent SQL migration schema for Fleet Mode PostgreSQL deployments.
pub const POSTGRES_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS worktree_leases (
    repo_hash     TEXT NOT NULL,
    worktree_id   TEXT NOT NULL,
    state_json    JSONB NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL,
    PRIMARY KEY (repo_hash, worktree_id)
);

CREATE INDEX IF NOT EXISTS idx_worktree_leases_expires
    ON worktree_leases (expires_at_ms);

CREATE TABLE IF NOT EXISTS recent_collisions (
    event_id       TEXT PRIMARY KEY,
    repo_hash      TEXT NOT NULL,
    path_hash      TEXT NOT NULL,
    tier           TEXT NOT NULL,
    severity       TEXT NOT NULL,
    payload_json   JSONB NOT NULL,
    detected_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_recent_collisions_repo_time
    ON recent_collisions (repo_hash, detected_at_ms DESC);

CREATE TABLE IF NOT EXISTS audit_events (
    id            BIGSERIAL PRIMARY KEY,
    event_type    TEXT NOT NULL,
    repo_hash     TEXT NOT NULL,
    worktree_id   TEXT,
    actor_id      TEXT,
    detail_json   JSONB NOT NULL,
    created_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_audit_events_time
    ON audit_events (created_at_ms DESC);

CREATE TABLE IF NOT EXISTS hub_policies (
    repo_hash     TEXT PRIMARY KEY,
    policy_toml   TEXT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);
"#;

/// PostgreSQL-backed Fleet Mode store for worktree leases, collision history, and audit trails.
pub struct PostgresStateStore {
    client: Arc<Client>,
    default_ttl_secs: u32,
}

impl PostgresStateStore {
    /// Connect to PostgreSQL, spawn its network driver task, and run idempotent schema migrations.
    pub async fn connect(database_url: &str, default_ttl_secs: u32) -> Result<Self, StoreError> {
        let (client, connection) = tokio_postgres::connect(database_url, NoTls)
            .await
            .map_err(|e| StoreError::Backend(format!("postgres connect failed: {e}")))?;

        tokio::spawn(async move {
            if let Err(err) = connection.await {
                tracing::error!(error = %err, "postgres connection loop terminated with error");
            }
        });

        let store = Self {
            client: Arc::new(client),
            default_ttl_secs: default_ttl_secs.max(1),
        };
        store.migrate().await?;
        Ok(store)
    }

    /// Run idempotent SQL migrations to ensure all hub tables and indexes exist.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        self.client
            .batch_execute(POSTGRES_SCHEMA_SQL)
            .await
            .map_err(|e| StoreError::Backend(format!("postgres migration failed: {e}")))
    }

    fn effective_ttl_ms(&self, ttl_secs: u32) -> u64 {
        let secs = if ttl_secs > 0 {
            ttl_secs
        } else {
            self.default_ttl_secs
        };
        u64::from(secs).saturating_mul(1_000)
    }
}

#[async_trait]
impl StateStore for PostgresStateStore {
    async fn upsert_worktree(&self, mut state: WorktreeState) -> Result<(), StoreError> {
        sanitize_worktree_state(&mut state);
        let ttl_ms = self.effective_ttl_ms(state.lease_ttl_secs);
        let now_ms = now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(ttl_ms) as i64;
        let updated_at_ms = state.updated_at_ms as i64;
        let state_json = serde_json::to_string(&state)
            .map_err(|e| StoreError::Backend(format!("serialize worktree: {e}")))?;

        self.client
            .execute(
                "INSERT INTO worktree_leases (repo_hash, worktree_id, state_json, updated_at_ms, expires_at_ms)
                 VALUES ($1, $2, $3::jsonb, $4, $5)
                 ON CONFLICT (repo_hash, worktree_id) DO UPDATE SET
                    state_json = EXCLUDED.state_json,
                    updated_at_ms = EXCLUDED.updated_at_ms,
                    expires_at_ms = EXCLUDED.expires_at_ms",
                &[
                    &state.repo_hash,
                    &state.worktree_id,
                    &state_json,
                    &updated_at_ms,
                    &expires_at_ms,
                ],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres upsert failed: {e}")))?;

        Ok(())
    }

    async fn renew_lease(
        &self,
        repo_hash: &str,
        worktree_id: &str,
        ttl_secs: u32,
    ) -> Result<u64, StoreError> {
        let ttl_ms = self.effective_ttl_ms(ttl_secs);
        let now_ms = now_unix_ms();
        let new_expires_ms = now_ms.saturating_add(ttl_ms);

        let updated = self
            .client
            .execute(
                "UPDATE worktree_leases
                 SET expires_at_ms = $1
                 WHERE repo_hash = $2 AND worktree_id = $3 AND expires_at_ms > $4",
                &[
                    &(new_expires_ms as i64),
                    &repo_hash,
                    &worktree_id,
                    &(now_ms as i64),
                ],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres renew_lease failed: {e}")))?;

        if updated == 0 {
            return Err(StoreError::NotFound {
                repo_hash: repo_hash.to_string(),
                worktree_id: worktree_id.to_string(),
            });
        }
        Ok(new_expires_ms)
    }

    async fn remove_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<bool, StoreError> {
        let deleted = self
            .client
            .execute(
                "DELETE FROM worktree_leases WHERE repo_hash = $1 AND worktree_id = $2",
                &[&repo_hash, &worktree_id],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres remove_worktree failed: {e}")))?;
        Ok(deleted > 0)
    }

    async fn get_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<Option<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let row = self
            .client
            .query_opt(
                "SELECT state_json::text FROM worktree_leases
                 WHERE repo_hash = $1 AND worktree_id = $2 AND expires_at_ms > $3",
                &[&repo_hash, &worktree_id, &now_ms],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres get_worktree failed: {e}")))?;

        match row {
            Some(r) => {
                let raw: String = r.get(0);
                let state: WorktreeState = serde_json::from_str(&raw)
                    .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
                Ok(Some(state))
            }
            None => Ok(None),
        }
    }

    async fn list_worktrees(&self, repo_hash: &str) -> Result<Vec<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let rows = self
            .client
            .query(
                "SELECT state_json::text FROM worktree_leases
                 WHERE repo_hash = $1 AND expires_at_ms > $2",
                &[&repo_hash, &now_ms],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres list_worktrees failed: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let raw: String = row.get(0);
            let state: WorktreeState = serde_json::from_str(&raw)
                .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
            out.push(state);
        }
        Ok(out)
    }

    async fn list_all_worktrees(&self) -> Result<Vec<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let rows = self
            .client
            .query(
                "SELECT state_json::text FROM worktree_leases WHERE expires_at_ms > $1",
                &[&now_ms],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres list_all_worktrees failed: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let raw: String = row.get(0);
            let state: WorktreeState = serde_json::from_str(&raw)
                .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
            out.push(state);
        }
        Ok(out)
    }

    async fn evict_expired(&self) -> Result<Vec<(String, String)>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let rows = self
            .client
            .query(
                "DELETE FROM worktree_leases
                 WHERE expires_at_ms <= $1
                 RETURNING repo_hash, worktree_id",
                &[&now_ms],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres evict_expired failed: {e}")))?;

        Ok(rows
            .into_iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
            .collect())
    }
}

#[async_trait]
impl HubAuditStore for PostgresStateStore {
    async fn record_collision(&self, event: &CollisionEvent) -> Result<(), StoreError> {
        let mut sanitized = event.clone();
        sanitized.local_path = None;
        let payload_json = serde_json::to_string(&sanitized)
            .map_err(|e| StoreError::Backend(format!("serialize collision: {e}")))?;
        let tier = sanitized.tier.to_string();
        let severity = sanitized.severity.to_string();
        let detected_at = sanitized.detected_at_ms as i64;

        self.client
            .execute(
                "INSERT INTO recent_collisions
                    (event_id, repo_hash, path_hash, tier, severity, payload_json, detected_at_ms)
                 VALUES ($1, $2, $3, $4, $5, $6::jsonb, $7)
                 ON CONFLICT (event_id) DO NOTHING",
                &[
                    &sanitized.event_id,
                    &sanitized.repo_hash,
                    &sanitized.path_hash,
                    &tier,
                    &severity,
                    &payload_json,
                    &detected_at,
                ],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres record_collision failed: {e}")))?;
        Ok(())
    }

    async fn recent_collision_count(&self) -> Result<usize, StoreError> {
        let row = self
            .client
            .query_one("SELECT COUNT(*) FROM recent_collisions", &[])
            .await
            .map_err(|e| StoreError::Backend(format!("postgres collision count failed: {e}")))?;
        let count: i64 = row.get(0);
        Ok(count.max(0) as usize)
    }

    async fn record_audit(&self, record: &AuditRecord) -> Result<(), StoreError> {
        let created_at = record.created_at_ms as i64;
        self.client
            .execute(
                "INSERT INTO audit_events
                    (event_type, repo_hash, worktree_id, actor_id, detail_json, created_at_ms)
                 VALUES ($1, $2, $3, $4, $5::jsonb, $6)",
                &[
                    &record.event_type,
                    &record.repo_hash,
                    &record.worktree_id,
                    &record.actor_id,
                    &record.detail_json,
                    &created_at,
                ],
            )
            .await
            .map_err(|e| StoreError::Backend(format!("postgres record_audit failed: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl StoreHealthCheck for PostgresStateStore {
    async fn check_ready(&self) -> Result<(), StoreError> {
        self.client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| StoreError::Backend(format!("postgres readiness check failed: {e}")))?;
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "postgres"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_migration_schema_contains_all_required_tables() {
        assert!(POSTGRES_SCHEMA_SQL.contains("CREATE TABLE IF NOT EXISTS worktree_leases"));
        assert!(POSTGRES_SCHEMA_SQL.contains("CREATE TABLE IF NOT EXISTS recent_collisions"));
        assert!(POSTGRES_SCHEMA_SQL.contains("CREATE TABLE IF NOT EXISTS audit_events"));
        assert!(POSTGRES_SCHEMA_SQL.contains("CREATE TABLE IF NOT EXISTS hub_policies"));
    }
}
