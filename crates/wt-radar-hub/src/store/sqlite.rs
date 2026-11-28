//! SQLite-backed [`StateStore`] and [`HubAuditStore`] for Team Mode.
//!
//! Uses `rusqlite` with the `bundled` feature (zero external system dependencies)
//! and configures WAL journaling for concurrent readers + low-latency writes.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
use wt_radar_proto::{now_unix_ms, CollisionEvent, StateStore, StoreError, WorktreeState};

use crate::matcher::sanitize_worktree_state;
use crate::store::{AuditRecord, HubAuditStore, StoreHealthCheck};

const SQLITE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS worktree_leases (
    repo_hash     TEXT NOT NULL,
    worktree_id   TEXT NOT NULL,
    state_json    TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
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
    payload_json   TEXT NOT NULL,
    detected_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_recent_collisions_repo_time
    ON recent_collisions (repo_hash, detected_at_ms DESC);

CREATE TABLE IF NOT EXISTS audit_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type    TEXT NOT NULL,
    repo_hash     TEXT NOT NULL,
    worktree_id   TEXT,
    actor_id      TEXT,
    detail_json   TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_audit_events_time
    ON audit_events (created_at_ms DESC);
"#;

/// Zero-dependency WAL-mode SQLite [`StateStore`] for single-node Team Box deployments.
pub struct SqliteStateStore {
    conn: Arc<Mutex<Connection>>,
    default_ttl_secs: u32,
}

impl SqliteStateStore {
    /// Open or create a persistent SQLite hub database in WAL mode.
    pub fn open(path: &Path, default_ttl_secs: u32) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| StoreError::Backend(format!("create sqlite dir: {e}")))?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| StoreError::Backend(format!("open sqlite {}: {e}", path.display())))?;
        Self::init_connection(conn, default_ttl_secs)
    }

    /// Open an in-memory SQLite database (useful for tests).
    pub fn open_in_memory(default_ttl_secs: u32) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| StoreError::Backend(format!("open in-memory sqlite: {e}")))?;
        Self::init_connection(conn, default_ttl_secs)
    }

    fn init_connection(conn: Connection, default_ttl_secs: u32) -> Result<Self, StoreError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| StoreError::Backend(format!("sqlite pragma setup failed: {e}")))?;

        conn.execute_batch(SQLITE_SCHEMA)
            .map_err(|e| StoreError::Backend(format!("sqlite schema migration failed: {e}")))?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            default_ttl_secs: default_ttl_secs.max(1),
        })
    }

    /// Query the active SQLite journal mode (e.g., `"wal"` for file-backed DBs).
    pub async fn journal_mode(&self) -> Result<String, StoreError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let mode: String = guard
                .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(mode)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    /// Upsert a worktree with an explicit millisecond TTL (helpful for deterministic TTL tests).
    pub async fn upsert_worktree_with_ttl_ms(
        &self,
        mut state: WorktreeState,
        ttl_ms: u64,
    ) -> Result<(), StoreError> {
        sanitize_worktree_state(&mut state);
        let now_ms = now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(ttl_ms) as i64;
        let updated_at_ms = state.updated_at_ms as i64;
        let state_json = serde_json::to_string(&state)
            .map_err(|e| StoreError::Backend(format!("serialize worktree: {e}")))?;
        let repo_hash = state.repo_hash.clone();
        let worktree_id = state.worktree_id.clone();

        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            guard
                .execute(
                    "INSERT INTO worktree_leases (repo_hash, worktree_id, state_json, updated_at_ms, expires_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(repo_hash, worktree_id) DO UPDATE SET
                        state_json = excluded.state_json,
                        updated_at_ms = excluded.updated_at_ms,
                        expires_at_ms = excluded.expires_at_ms",
                    params![repo_hash, worktree_id, state_json, updated_at_ms, expires_at_ms],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    /// Fetch the most recent persisted collision events for a repository.
    pub async fn list_recent_collisions(
        &self,
        repo_hash: &str,
        limit: usize,
    ) -> Result<Vec<CollisionEvent>, StoreError> {
        let conn = Arc::clone(&self.conn);
        let repo = repo_hash.to_string();
        let lim = limit as i64;
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let mut stmt = guard
                .prepare(
                    "SELECT payload_json FROM recent_collisions
                     WHERE repo_hash = ?1
                     ORDER BY detected_at_ms DESC
                     LIMIT ?2",
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let rows = stmt
                .query_map(params![repo, lim], |row| row.get::<_, String>(0))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let json = row.map_err(|e| StoreError::Backend(e.to_string()))?;
                let ev: CollisionEvent = serde_json::from_str(&json)
                    .map_err(|e| StoreError::Backend(format!("deserialize collision: {e}")))?;
                out.push(ev);
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    /// Fetch recent audit records.
    pub async fn list_audit_events(&self, limit: usize) -> Result<Vec<AuditRecord>, StoreError> {
        let conn = Arc::clone(&self.conn);
        let lim = limit as i64;
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let mut stmt = guard
                .prepare(
                    "SELECT event_type, repo_hash, worktree_id, actor_id, detail_json, created_at_ms
                     FROM audit_events
                     ORDER BY created_at_ms DESC
                     LIMIT ?1",
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let rows = stmt
                .query_map(params![lim], |row| {
                    Ok(AuditRecord {
                        event_type: row.get(0)?,
                        repo_hash: row.get(1)?,
                        worktree_id: row.get(2)?,
                        actor_id: row.get(3)?,
                        detail_json: row.get(4)?,
                        created_at_ms: row.get::<_, i64>(5)? as u64,
                    })
                })
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| StoreError::Backend(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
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
impl StateStore for SqliteStateStore {
    async fn upsert_worktree(&self, state: WorktreeState) -> Result<(), StoreError> {
        let ttl_ms = self.effective_ttl_ms(state.lease_ttl_secs);
        self.upsert_worktree_with_ttl_ms(state, ttl_ms).await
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
        let repo = repo_hash.to_string();
        let wt = worktree_id.to_string();
        let conn = Arc::clone(&self.conn);

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let updated = guard
                .execute(
                    "UPDATE worktree_leases
                     SET expires_at_ms = ?1
                     WHERE repo_hash = ?2 AND worktree_id = ?3 AND expires_at_ms > ?4",
                    params![new_expires_ms as i64, repo, wt, now_ms as i64],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    repo_hash: repo,
                    worktree_id: wt,
                });
            }
            Ok(new_expires_ms)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn remove_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<bool, StoreError> {
        let repo = repo_hash.to_string();
        let wt = worktree_id.to_string();
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let deleted = guard
                .execute(
                    "DELETE FROM worktree_leases WHERE repo_hash = ?1 AND worktree_id = ?2",
                    params![repo, wt],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(deleted > 0)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn get_worktree(
        &self,
        repo_hash: &str,
        worktree_id: &str,
    ) -> Result<Option<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let repo = repo_hash.to_string();
        let wt = worktree_id.to_string();
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let json: Option<String> = guard
                .query_row(
                    "SELECT state_json FROM worktree_leases
                     WHERE repo_hash = ?1 AND worktree_id = ?2 AND expires_at_ms > ?3",
                    params![repo, wt, now_ms],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            match json {
                Some(s) => {
                    let state: WorktreeState = serde_json::from_str(&s)
                        .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
                    Ok(Some(state))
                }
                None => Ok(None),
            }
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn list_worktrees(&self, repo_hash: &str) -> Result<Vec<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let repo = repo_hash.to_string();
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let mut stmt = guard
                .prepare(
                    "SELECT state_json FROM worktree_leases
                     WHERE repo_hash = ?1 AND expires_at_ms > ?2",
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let rows = stmt
                .query_map(params![repo, now_ms], |row| row.get::<_, String>(0))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let s = row.map_err(|e| StoreError::Backend(e.to_string()))?;
                let state: WorktreeState = serde_json::from_str(&s)
                    .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
                out.push(state);
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn list_all_worktrees(&self) -> Result<Vec<WorktreeState>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let mut stmt = guard
                .prepare("SELECT state_json FROM worktree_leases WHERE expires_at_ms > ?1")
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let rows = stmt
                .query_map(params![now_ms], |row| row.get::<_, String>(0))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let s = row.map_err(|e| StoreError::Backend(e.to_string()))?;
                let state: WorktreeState = serde_json::from_str(&s)
                    .map_err(|e| StoreError::Backend(format!("deserialize worktree: {e}")))?;
                out.push(state);
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn evict_expired(&self) -> Result<Vec<(String, String)>, StoreError> {
        let now_ms = now_unix_ms() as i64;
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let tx = guard
                .transaction()
                .map_err(|e| StoreError::Backend(e.to_string()))?;

            let expired: Vec<(String, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT repo_hash, worktree_id FROM worktree_leases WHERE expires_at_ms <= ?1",
                    )
                    .map_err(|e| StoreError::Backend(e.to_string()))?;
                let rows = stmt
                    .query_map(params![now_ms], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| StoreError::Backend(e.to_string()))?;
                let mut items = Vec::new();
                for r in rows {
                    items.push(r.map_err(|e| StoreError::Backend(e.to_string()))?);
                }
                items
            };

            if !expired.is_empty() {
                tx.execute(
                    "DELETE FROM worktree_leases WHERE expires_at_ms <= ?1",
                    params![now_ms],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            }

            tx.commit()
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(expired)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }
}

#[async_trait]
impl HubAuditStore for SqliteStateStore {
    async fn record_collision(&self, event: &CollisionEvent) -> Result<(), StoreError> {
        let mut sanitized = event.clone();
        sanitized.local_path = None;
        let payload_json = serde_json::to_string(&sanitized)
            .map_err(|e| StoreError::Backend(format!("serialize collision: {e}")))?;
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            guard
                .execute(
                    "INSERT OR REPLACE INTO recent_collisions
                        (event_id, repo_hash, path_hash, tier, severity, payload_json, detected_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        sanitized.event_id,
                        sanitized.repo_hash,
                        sanitized.path_hash,
                        sanitized.tier.to_string(),
                        sanitized.severity.to_string(),
                        payload_json,
                        sanitized.detected_at_ms as i64
                    ],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn recent_collision_count(&self) -> Result<usize, StoreError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let count: i64 = guard
                .query_row("SELECT COUNT(*) FROM recent_collisions", [], |row| {
                    row.get(0)
                })
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(count.max(0) as usize)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    async fn record_audit(&self, record: &AuditRecord) -> Result<(), StoreError> {
        let rec = record.clone();
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            guard
                .execute(
                    "INSERT INTO audit_events
                        (event_type, repo_hash, worktree_id, actor_id, detail_json, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        rec.event_type,
                        rec.repo_hash,
                        rec.worktree_id,
                        rec.actor_id,
                        rec.detail_json,
                        rec.created_at_ms as i64
                    ],
                )
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }
}

#[async_trait]
impl StoreHealthCheck for SqliteStateStore {
    async fn check_ready(&self) -> Result<(), StoreError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".into()))?;
            let one: i32 = guard
                .query_row("SELECT 1", [], |row| row.get(0))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            if one != 1 {
                return Err(StoreError::Backend(
                    "unexpected sqlite health result".into(),
                ));
            }
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite join error: {e}")))?
    }

    fn backend_name(&self) -> &'static str {
        "sqlite"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;
    use wt_radar_proto::{ChangeKind, CollisionTier, FileChange, LineRange, Severity};

    fn make_wt(repo: &str, wt: &str, ttl: u32) -> WorktreeState {
        WorktreeState {
            worktree_id: wt.into(),
            repo_hash: repo.into(),
            branch_hash: "branch-h".into(),
            local_branch: Some("secret-branch-must-be-stripped".into()),
            local_root: Some("/Users/dev/secret".into()),
            developer_id: "alice".into(),
            agent_id: None,
            base_commit_hash: "abc123".into(),
            changes: vec![FileChange {
                path_hash: "path-hash-1".into(),
                local_path: Some("src/secret.rs".into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(1, 10)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: now_unix_ms(),
            }],
            updated_at_ms: now_unix_ms(),
            lease_ttl_secs: ttl,
        }
    }

    #[tokio::test]
    async fn sqlite_store_crud_ttl_expiration_wal_and_persistence() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("hub.db");

        {
            let store = SqliteStateStore::open(&db_path, 60).unwrap();
            store.check_ready().await.unwrap();
            let mode = store.journal_mode().await.unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal");

            // Upsert long-lived and short-lived leases.
            store
                .upsert_worktree(make_wt("repo-1", "wt-long", 60))
                .await
                .unwrap();
            store
                .upsert_worktree_with_ttl_ms(make_wt("repo-1", "wt-short", 1), 40)
                .await
                .unwrap();

            // Verify plaintext local fields were stripped before persistence.
            let fetched = store
                .get_worktree("repo-1", "wt-long")
                .await
                .unwrap()
                .expect("wt-long exists");
            assert!(fetched.local_branch.is_none());
            assert!(fetched.local_root.is_none());
            assert!(fetched.changes[0].local_path.is_none());

            // Renew lease on wt-long.
            let new_exp = store.renew_lease("repo-1", "wt-long", 120).await.unwrap();
            assert!(new_exp > now_unix_ms());

            // Wait for wt-short to expire.
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(store
                .get_worktree("repo-1", "wt-short")
                .await
                .unwrap()
                .is_none());
            assert_eq!(store.list_worktrees("repo-1").await.unwrap().len(), 1);

            let evicted = store.evict_expired().await.unwrap();
            assert_eq!(
                evicted,
                vec![("repo-1".to_string(), "wt-short".to_string())]
            );
            assert!(store.evict_expired().await.unwrap().is_empty());

            // Record collision and audit event.
            let collision = CollisionEvent {
                event_id: "evt-sqlite-1".into(),
                repo_hash: "repo-1".into(),
                path_hash: "path-hash-1".into(),
                local_path: Some("must-strip.rs".into()),
                tier: CollisionTier::Tier2Hunk,
                severity: Severity::Warn,
                local_worktree_id: "wt-long".into(),
                remote_worktree_id: "wt-other".into(),
                remote_developer_id: "bob".into(),
                remote_agent_id: None,
                overlapping_ranges: vec![LineRange::new(1, 5)],
                overlapping_symbol_hashes: vec![],
                rule_id: None,
                summary: "hashed".into(),
                detected_at_ms: now_unix_ms(),
            };
            store.record_collision(&collision).await.unwrap();
            store
                .record_audit(&AuditRecord {
                    event_type: "collision_detected".into(),
                    repo_hash: "repo-1".into(),
                    worktree_id: Some("wt-long".into()),
                    actor_id: Some("alice".into()),
                    detail_json: r#"{"tier":"tier2_hunk"}"#.into(),
                    created_at_ms: now_unix_ms(),
                })
                .await
                .unwrap();
        }

        // Re-open the same database file to verify WAL persistence across restarts.
        let reopened = SqliteStateStore::open(&db_path, 60).unwrap();
        let all = reopened.list_all_worktrees().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].worktree_id, "wt-long");

        let collisions = reopened.list_recent_collisions("repo-1", 10).await.unwrap();
        assert_eq!(collisions.len(), 1);
        assert!(collisions[0].local_path.is_none());
        assert_eq!(reopened.recent_collision_count().await.unwrap(), 1);

        let audits = reopened.list_audit_events(10).await.unwrap();
        assert_eq!(audits.len(), 1);

        assert!(reopened.remove_worktree("repo-1", "wt-long").await.unwrap());
        assert!(!reopened.remove_worktree("repo-1", "wt-long").await.unwrap());
    }
}
