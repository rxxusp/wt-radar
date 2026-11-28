//! Local Daemon <-> IDE / client IPC protocol over Unix domain sockets and Windows named pipes.
//!
//! Transport framing uses newline-delimited JSON (NDJSON): one UTF-8 JSON object per line
//! terminated by `\n`. This keeps VS Code and JetBrains extensions thin with zero gRPC dependencies.

use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::{CollisionEvent, Severity, WorktreeState};

/// Frozen IPC protocol version negotiated via `Ping`/`Pong`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable overriding the default local IPC socket/pipe path.
pub const SOCKET_PATH_ENV: &str = "WT_RADAR_SOCKET";

/// Default Windows named pipe path.
pub const WINDOWS_PIPE_NAME: &str = r"\\.\pipe\wt-radar";

/// Returns the default Windows named pipe identifier.
pub fn default_pipe_name() -> &'static str {
    WINDOWS_PIPE_NAME
}

/// Returns the platform-appropriate local IPC endpoint path.
///
/// - Respects `WT_RADAR_SOCKET` when set and non-empty.
/// - On Unix, uses `$XDG_RUNTIME_DIR/wt-radar.sock` when available, otherwise
///   `$TMPDIR/wt-radar-<user>.sock`.
/// - On Windows, returns `\\.\pipe\wt-radar`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(override_path) = std::env::var(SOCKET_PATH_ENV) {
        if !override_path.trim().is_empty() {
            return PathBuf::from(override_path);
        }
    }

    #[cfg(windows)]
    {
        PathBuf::from(WINDOWS_PIPE_NAME)
    }

    #[cfg(not(windows))]
    {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !runtime_dir.trim().is_empty() {
                return PathBuf::from(runtime_dir).join("wt-radar.sock");
            }
        }
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "default".into());
        let sanitized: String = user
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let suffix = if sanitized.is_empty() {
            "default".to_string()
        } else {
            sanitized
        };
        std::env::temp_dir().join(format!("wt-radar-{suffix}.sock"))
    }
}

/// Errors encountered while framing or decoding NDJSON IPC messages.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC JSON serialization/deserialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("empty IPC message line")]
    EmptyLine,
}

/// Client-to-daemon IPC request messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    /// Liveness and protocol version handshake.
    Ping {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Fetch current worktrees and active collisions (optionally scoped to one repository).
    GetStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo_hash: Option<String>,
    },
    /// Check a specific file path for active collisions across peer worktrees.
    CheckFile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_id: Option<String>,
    },
    /// Subscribe this connection to streaming `IpcEvent` notifications.
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_severity: Option<Severity>,
    },
    /// Cancel an active event subscription on this connection.
    Unsubscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
}

/// Daemon-to-client synchronous response messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        protocol_version: u32,
        daemon_version: String,
        uptime_secs: u64,
    },
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        active_worktrees: Vec<WorktreeState>,
        active_collisions: Vec<CollisionEvent>,
        hub_connected: bool,
        rss_bytes: u64,
    },
    FileCheckResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        path_hash: String,
        collisions: Vec<CollisionEvent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        highest_severity: Option<Severity>,
        is_critical_asset: bool,
    },
    Subscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        subscription_id: String,
    },
    Unsubscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        code: String,
        message: String,
    },
}

/// Daemon-to-client asynchronous push events for subscribed clients (e.g., IDE extensions).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcEvent {
    StatusUpdate {
        active_worktrees: usize,
        collision_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        highest_severity: Option<Severity>,
        hub_connected: bool,
        timestamp_ms: u64,
    },
    CollisionNotification {
        collision: CollisionEvent,
        timestamp_ms: u64,
    },
    CollisionResolved {
        event_id: String,
        path_hash: String,
        timestamp_ms: u64,
    },
}

/// Encode any IPC message as a single newline-terminated JSON line (NDJSON).
pub fn encode_ndjson<T: Serialize>(msg: &T) -> Result<String, IpcError> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    Ok(line)
}

/// Decode a single NDJSON line into the requested IPC message type.
pub fn decode_ndjson<T: DeserializeOwned>(line: &str) -> Result<T, IpcError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(IpcError::EmptyLine);
    }
    Ok(serde_json::from_str(trimmed)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CollisionTier, LineRange};

    #[test]
    fn ipc_request_response_event_ndjson_roundtrips() {
        let requests = vec![
            IpcRequest::Ping {
                request_id: Some("r1".into()),
            },
            IpcRequest::GetStatus {
                request_id: Some("r2".into()),
                repo_hash: Some("abc".into()),
            },
            IpcRequest::CheckFile {
                request_id: Some("r3".into()),
                path: "src/lib.rs".into(),
                repo_root: Some("/repo".into()),
                worktree_id: Some("wt-1".into()),
            },
            IpcRequest::Subscribe {
                request_id: Some("r4".into()),
                repo_hash: None,
                min_severity: Some(Severity::Warn),
            },
            IpcRequest::Unsubscribe { request_id: None },
        ];

        for req in requests {
            let wire = encode_ndjson(&req).expect("encode request");
            assert!(wire.ends_with('\n'));
            assert_eq!(wire.matches('\n').count(), 1);
            let decoded: IpcRequest = decode_ndjson(&wire).expect("decode request");
            assert_eq!(decoded, req);
        }

        let collision = CollisionEvent {
            event_id: "c1".into(),
            repo_hash: "repo".into(),
            path_hash: "path".into(),
            local_path: Some("src/lib.rs".into()),
            tier: CollisionTier::Tier2Hunk,
            severity: Severity::Warn,
            local_worktree_id: "wt-local".into(),
            remote_worktree_id: "wt-peer".into(),
            remote_developer_id: "alice".into(),
            remote_agent_id: Some("claude".into()),
            overlapping_ranges: vec![LineRange::new(10, 20)],
            overlapping_symbol_hashes: vec![],
            rule_id: None,
            summary: "Overlapping hunk in src/lib.rs".into(),
            detected_at_ms: 1_700_000_000_000,
        };

        let resp = IpcResponse::FileCheckResult {
            request_id: Some("r3".into()),
            path: "src/lib.rs".into(),
            path_hash: "path".into(),
            collisions: vec![collision.clone()],
            highest_severity: Some(Severity::Warn),
            is_critical_asset: false,
        };
        let resp_wire = encode_ndjson(&resp).unwrap();
        let resp_decoded: IpcResponse = decode_ndjson(&resp_wire).unwrap();
        assert_eq!(resp_decoded, resp);

        let evt = IpcEvent::CollisionNotification {
            collision,
            timestamp_ms: 1_700_000_000_500,
        };
        let evt_wire = encode_ndjson(&evt).unwrap();
        let evt_decoded: IpcEvent = decode_ndjson(&evt_wire).unwrap();
        assert_eq!(evt_decoded, evt);

        let status_evt = IpcEvent::StatusUpdate {
            active_worktrees: 3,
            collision_count: 1,
            highest_severity: Some(Severity::Warn),
            hub_connected: true,
            timestamp_ms: 1_700_000_001_000,
        };
        let status_wire = encode_ndjson(&status_evt).unwrap();
        let status_decoded: IpcEvent = decode_ndjson(&status_wire).unwrap();
        assert_eq!(status_decoded, status_evt);
    }

    #[test]
    fn empty_ndjson_line_is_rejected() {
        let err = decode_ndjson::<IpcRequest>("   \n").unwrap_err();
        assert!(matches!(err, IpcError::EmptyLine));
    }

    #[test]
    fn default_socket_and_pipe_paths_are_non_empty() {
        let sock = default_socket_path();
        assert!(!sock.as_os_str().is_empty());
        assert_eq!(default_pipe_name(), r"\\.\pipe\wt-radar");
    }
}
