//! Core domain types, salted BLAKE3 zero-code hashing, and protobuf conversions.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::pb;

/// Current UTC timestamp in milliseconds since the Unix epoch.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Errors returned when converting protobuf wire messages into validated domain types.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoConversionError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("invalid enum value {value} for {field}")]
    InvalidEnum { field: &'static str, value: i32 },
}

/// Keyed/salted BLAKE3 hasher implementing zero-code privacy-by-architecture.
///
/// All repository identifiers, relative paths, branch names, and AST symbol
/// identities are hashed locally using an organization/project salt before
/// leaving the developer's machine.
#[derive(Clone)]
pub struct SaltedHasher {
    key: [u8; 32],
}

impl fmt::Debug for SaltedHasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaltedHasher")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl SaltedHasher {
    const KDF_CONTEXT: &'static str = "wt-radar v1 salted-hash key derivation";

    /// Derive a 256-bit BLAKE3 key from an arbitrary string salt.
    pub fn from_salt(salt: &str) -> Self {
        let key = blake3::derive_key(Self::KDF_CONTEXT, salt.as_bytes());
        Self { key }
    }

    /// Construct directly from a pre-derived 32-byte key.
    pub fn from_key(key: [u8; 32]) -> Self {
        Self { key }
    }

    /// Compute a domain-separated, keyed BLAKE3 lowercase hex digest (64 chars).
    pub fn hash_bytes(&self, domain_sep: &str, data: &[u8]) -> String {
        let mut hasher = blake3::Hasher::new_keyed(&self.key);
        hasher.update(domain_sep.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(data);
        hasher.finalize().to_hex().to_string()
    }

    /// Hash a canonical repository identifier (e.g., normalized remote URL).
    pub fn hash_repo(&self, repo_identifier: &str) -> String {
        let normalized = repo_identifier.trim().trim_end_matches('/');
        self.hash_bytes("repo", normalized.as_bytes())
    }

    /// Hash a repository-relative file path after normalizing path separators.
    pub fn hash_path(&self, rel_path: &str) -> String {
        let normalized = normalize_rel_path(rel_path);
        self.hash_bytes("path", normalized.as_bytes())
    }

    /// Hash a branch name or ref.
    pub fn hash_branch(&self, branch: &str) -> String {
        self.hash_bytes("branch", branch.trim().as_bytes())
    }

    /// Hash a semantic AST symbol identity scoped to its file path and kind.
    pub fn hash_symbol(&self, rel_path: &str, kind: SymbolKind, qualified_name: &str) -> String {
        let normalized = normalize_rel_path(rel_path);
        let payload = format!("{normalized}\0{kind}\0{}", qualified_name.trim());
        self.hash_bytes("symbol", payload.as_bytes())
    }

    /// Hash a normalized symbol signature (parameters/return type/fields).
    pub fn hash_signature(&self, signature: &str) -> String {
        let collapsed: String = signature.split_whitespace().collect::<Vec<_>>().join(" ");
        self.hash_bytes("signature", collapsed.as_bytes())
    }
}

/// Normalize a repository-relative path to POSIX `/` separators without leading `./` or `/`.
pub fn normalize_rel_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped;
    }
    s.trim_start_matches('/').to_string()
}

/// 1-indexed inclusive line range within a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineRange {
    pub start_line: u32,
    pub end_line: u32,
}

impl LineRange {
    /// Construct a normalized inclusive line range (`start_line <= end_line`).
    pub fn new(start_line: u32, end_line: u32) -> Self {
        if start_line <= end_line {
            Self {
                start_line,
                end_line,
            }
        } else {
            Self {
                start_line: end_line,
                end_line: start_line,
            }
        }
    }

    /// Returns `true` if two inclusive line ranges share at least one line.
    pub fn overlaps(&self, other: &LineRange) -> bool {
        self.start_line <= other.end_line && other.start_line <= self.end_line
    }

    /// Returns `true` if two line ranges overlap or lie within `proximity_lines` of each other.
    pub fn overlaps_with_proximity(&self, other: &LineRange, proximity_lines: u32) -> bool {
        let expanded_start = self.start_line.saturating_sub(proximity_lines);
        let expanded_end = self.end_line.saturating_add(proximity_lines);
        expanded_start <= other.end_line && other.start_line <= expanded_end
    }

    /// Returns the intersecting range if the two ranges overlap.
    pub fn intersection(&self, other: &LineRange) -> Option<LineRange> {
        if !self.overlaps(other) {
            return None;
        }
        Some(LineRange {
            start_line: self.start_line.max(other.start_line),
            end_line: self.end_line.min(other.end_line),
        })
    }

    /// Number of lines covered by this inclusive range.
    pub fn len(&self) -> u32 {
        self.end_line
            .saturating_sub(self.start_line)
            .saturating_add(1)
    }

    /// Always false for valid 1-indexed inclusive ranges, provided for Clippy completeness.
    pub fn is_empty(&self) -> bool {
        false
    }
}

/// Kind of modification observed on a file in a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

impl fmt::Display for ChangeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added => f.write_str("added"),
            Self::Modified => f.write_str("modified"),
            Self::Deleted => f.write_str("deleted"),
            Self::Renamed => f.write_str("renamed"),
        }
    }
}

/// AST symbol category used for Tier 3 semantic collision detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Class,
    Interface,
    Trait,
    Enum,
    TypeAlias,
    Constant,
    Module,
    Import,
    Other,
}

impl fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Function => f.write_str("function"),
            Self::Method => f.write_str("method"),
            Self::Struct => f.write_str("struct"),
            Self::Class => f.write_str("class"),
            Self::Interface => f.write_str("interface"),
            Self::Trait => f.write_str("trait"),
            Self::Enum => f.write_str("enum"),
            Self::TypeAlias => f.write_str("type_alias"),
            Self::Constant => f.write_str("constant"),
            Self::Module => f.write_str("module"),
            Self::Import => f.write_str("import"),
            Self::Other => f.write_str("other"),
        }
    }
}

/// A hashed AST symbol extracted from a modified file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashedSymbol {
    pub symbol_hash: String,
    pub kind: SymbolKind,
    pub range: LineRange,
    pub signature_hash: String,
    /// Local-only display name; stripped before transmitting over protobuf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_name: Option<String>,
}

/// A single modified file within a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path_hash: String,
    /// Local-only relative path; stripped before transmitting over protobuf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub kind: ChangeKind,
    #[serde(default)]
    pub hunks: Vec<LineRange>,
    #[serde(default)]
    pub symbols: Vec<HashedSymbol>,
    #[serde(default)]
    pub is_critical_asset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_rule_id: Option<String>,
    pub modified_at_ms: u64,
}

/// Snapshot of a single Git worktree's active uncommitted/in-flight state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeState {
    pub worktree_id: String,
    pub repo_hash: String,
    pub branch_hash: String,
    /// Local-only branch name; stripped before transmitting over protobuf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_branch: Option<String>,
    /// Local-only filesystem root; stripped before transmitting over protobuf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_root: Option<String>,
    pub developer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub base_commit_hash: String,
    #[serde(default)]
    pub changes: Vec<FileChange>,
    pub updated_at_ms: u64,
    pub lease_ttl_secs: u32,
}

/// Four-tier collision hierarchy ordered from lowest to highest precision/impact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionTier {
    /// Same file path touched in multiple worktrees.
    Tier1Path,
    /// Overlapping or nearby diff line hunks within the same file.
    Tier2Hunk,
    /// Overlapping AST semantic symbols (same function/struct/interface/signature).
    Tier3AstSemantic,
    /// Concurrent edits to a protected/critical asset (lockfile, migration, IaC, proto).
    Tier4CriticalAsset,
}

impl fmt::Display for CollisionTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tier1Path => f.write_str("tier1_path"),
            Self::Tier2Hunk => f.write_str("tier2_hunk"),
            Self::Tier3AstSemantic => f.write_str("tier3_ast_semantic"),
            Self::Tier4CriticalAsset => f.write_str("tier4_critical_asset"),
        }
    }
}

/// Policy enforcement severity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    Block,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Info => f.write_str("info"),
            Self::Warn => f.write_str("warn"),
            Self::Block => f.write_str("block"),
        }
    }
}

/// A collision detected between a local worktree and a peer worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollisionEvent {
    pub event_id: String,
    pub repo_hash: String,
    pub path_hash: String,
    /// Local-only relative path resolved on the local machine; stripped on wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub tier: CollisionTier,
    pub severity: Severity,
    pub local_worktree_id: String,
    pub remote_worktree_id: String,
    pub remote_developer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_agent_id: Option<String>,
    #[serde(default)]
    pub overlapping_ranges: Vec<LineRange>,
    #[serde(default)]
    pub overlapping_symbol_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub summary: String,
    pub detected_at_ms: u64,
}

/// Incremental or full worktree state delta exchanged with the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStateDelta {
    pub repo_hash: String,
    pub worktree_id: String,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<WorktreeState>,
    pub is_full_snapshot: bool,
    pub remove_worktree: bool,
    pub sent_at_ms: u64,
}

// ---------------------------------------------------------------------------
// Protobuf <-> Domain Conversions (stripping all local-only plaintext fields)
// ---------------------------------------------------------------------------

impl From<LineRange> for pb::LineRange {
    fn from(r: LineRange) -> Self {
        Self {
            start_line: r.start_line,
            end_line: r.end_line,
        }
    }
}

impl From<pb::LineRange> for LineRange {
    fn from(r: pb::LineRange) -> Self {
        LineRange::new(r.start_line, r.end_line)
    }
}

impl From<ChangeKind> for pb::ChangeKind {
    fn from(k: ChangeKind) -> Self {
        match k {
            ChangeKind::Added => pb::ChangeKind::Added,
            ChangeKind::Modified => pb::ChangeKind::Modified,
            ChangeKind::Deleted => pb::ChangeKind::Deleted,
            ChangeKind::Renamed => pb::ChangeKind::Renamed,
        }
    }
}

impl TryFrom<i32> for ChangeKind {
    type Error = ProtoConversionError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match pb::ChangeKind::try_from(value) {
            Ok(pb::ChangeKind::Added) => Ok(ChangeKind::Added),
            Ok(pb::ChangeKind::Modified) => Ok(ChangeKind::Modified),
            Ok(pb::ChangeKind::Deleted) => Ok(ChangeKind::Deleted),
            Ok(pb::ChangeKind::Renamed) => Ok(ChangeKind::Renamed),
            _ => Err(ProtoConversionError::InvalidEnum {
                field: "change_kind",
                value,
            }),
        }
    }
}

impl From<SymbolKind> for pb::SymbolKind {
    fn from(k: SymbolKind) -> Self {
        match k {
            SymbolKind::Function => pb::SymbolKind::Function,
            SymbolKind::Method => pb::SymbolKind::Method,
            SymbolKind::Struct => pb::SymbolKind::Struct,
            SymbolKind::Class => pb::SymbolKind::Class,
            SymbolKind::Interface => pb::SymbolKind::Interface,
            SymbolKind::Trait => pb::SymbolKind::Trait,
            SymbolKind::Enum => pb::SymbolKind::Enum,
            SymbolKind::TypeAlias => pb::SymbolKind::TypeAlias,
            SymbolKind::Constant => pb::SymbolKind::Constant,
            SymbolKind::Module => pb::SymbolKind::Module,
            SymbolKind::Import => pb::SymbolKind::Import,
            SymbolKind::Other => pb::SymbolKind::Other,
        }
    }
}

impl TryFrom<i32> for SymbolKind {
    type Error = ProtoConversionError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match pb::SymbolKind::try_from(value) {
            Ok(pb::SymbolKind::Function) => Ok(SymbolKind::Function),
            Ok(pb::SymbolKind::Method) => Ok(SymbolKind::Method),
            Ok(pb::SymbolKind::Struct) => Ok(SymbolKind::Struct),
            Ok(pb::SymbolKind::Class) => Ok(SymbolKind::Class),
            Ok(pb::SymbolKind::Interface) => Ok(SymbolKind::Interface),
            Ok(pb::SymbolKind::Trait) => Ok(SymbolKind::Trait),
            Ok(pb::SymbolKind::Enum) => Ok(SymbolKind::Enum),
            Ok(pb::SymbolKind::TypeAlias) => Ok(SymbolKind::TypeAlias),
            Ok(pb::SymbolKind::Constant) => Ok(SymbolKind::Constant),
            Ok(pb::SymbolKind::Module) => Ok(SymbolKind::Module),
            Ok(pb::SymbolKind::Import) => Ok(SymbolKind::Import),
            Ok(pb::SymbolKind::Other) => Ok(SymbolKind::Other),
            _ => Err(ProtoConversionError::InvalidEnum {
                field: "symbol_kind",
                value,
            }),
        }
    }
}

impl From<CollisionTier> for pb::CollisionTier {
    fn from(t: CollisionTier) -> Self {
        match t {
            CollisionTier::Tier1Path => pb::CollisionTier::Tier1Path,
            CollisionTier::Tier2Hunk => pb::CollisionTier::Tier2Hunk,
            CollisionTier::Tier3AstSemantic => pb::CollisionTier::Tier3AstSemantic,
            CollisionTier::Tier4CriticalAsset => pb::CollisionTier::Tier4CriticalAsset,
        }
    }
}

impl TryFrom<i32> for CollisionTier {
    type Error = ProtoConversionError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match pb::CollisionTier::try_from(value) {
            Ok(pb::CollisionTier::Tier1Path) => Ok(CollisionTier::Tier1Path),
            Ok(pb::CollisionTier::Tier2Hunk) => Ok(CollisionTier::Tier2Hunk),
            Ok(pb::CollisionTier::Tier3AstSemantic) => Ok(CollisionTier::Tier3AstSemantic),
            Ok(pb::CollisionTier::Tier4CriticalAsset) => Ok(CollisionTier::Tier4CriticalAsset),
            _ => Err(ProtoConversionError::InvalidEnum {
                field: "collision_tier",
                value,
            }),
        }
    }
}

impl From<Severity> for pb::Severity {
    fn from(s: Severity) -> Self {
        match s {
            Severity::Info => pb::Severity::Info,
            Severity::Warn => pb::Severity::Warn,
            Severity::Block => pb::Severity::Block,
        }
    }
}

impl TryFrom<i32> for Severity {
    type Error = ProtoConversionError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match pb::Severity::try_from(value) {
            Ok(pb::Severity::Info) => Ok(Severity::Info),
            Ok(pb::Severity::Warn) => Ok(Severity::Warn),
            Ok(pb::Severity::Block) => Ok(Severity::Block),
            _ => Err(ProtoConversionError::InvalidEnum {
                field: "severity",
                value,
            }),
        }
    }
}

impl From<HashedSymbol> for pb::HashedSymbol {
    fn from(s: HashedSymbol) -> Self {
        // Privacy guarantee: `s.local_name` is intentionally discarded.
        Self {
            symbol_hash: s.symbol_hash,
            kind: pb::SymbolKind::from(s.kind) as i32,
            range: Some(s.range.into()),
            signature_hash: s.signature_hash,
        }
    }
}

impl TryFrom<pb::HashedSymbol> for HashedSymbol {
    type Error = ProtoConversionError;

    fn try_from(s: pb::HashedSymbol) -> Result<Self, Self::Error> {
        Ok(Self {
            symbol_hash: s.symbol_hash,
            kind: SymbolKind::try_from(s.kind)?,
            range: s
                .range
                .ok_or(ProtoConversionError::MissingField("range"))?
                .into(),
            signature_hash: s.signature_hash,
            local_name: None,
        })
    }
}

impl From<FileChange> for pb::FileChange {
    fn from(c: FileChange) -> Self {
        // Privacy guarantee: `c.local_path` is intentionally discarded.
        Self {
            path_hash: c.path_hash,
            kind: pb::ChangeKind::from(c.kind) as i32,
            hunks: c.hunks.into_iter().map(Into::into).collect(),
            symbols: c.symbols.into_iter().map(Into::into).collect(),
            is_critical_asset: c.is_critical_asset,
            critical_rule_id: c.critical_rule_id.unwrap_or_default(),
            modified_at_ms: c.modified_at_ms,
        }
    }
}

impl TryFrom<pb::FileChange> for FileChange {
    type Error = ProtoConversionError;

    fn try_from(c: pb::FileChange) -> Result<Self, Self::Error> {
        let symbols = c
            .symbols
            .into_iter()
            .map(HashedSymbol::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            path_hash: c.path_hash,
            local_path: None,
            kind: ChangeKind::try_from(c.kind)?,
            hunks: c.hunks.into_iter().map(Into::into).collect(),
            symbols,
            is_critical_asset: c.is_critical_asset,
            critical_rule_id: (!c.critical_rule_id.is_empty()).then_some(c.critical_rule_id),
            modified_at_ms: c.modified_at_ms,
        })
    }
}

impl From<WorktreeState> for pb::WorktreeState {
    fn from(w: WorktreeState) -> Self {
        // Privacy guarantee: `w.local_branch` and `w.local_root` are intentionally discarded.
        Self {
            worktree_id: w.worktree_id,
            repo_hash: w.repo_hash,
            branch_hash: w.branch_hash,
            developer_id: w.developer_id,
            agent_id: w.agent_id.unwrap_or_default(),
            base_commit_hash: w.base_commit_hash,
            changes: w.changes.into_iter().map(Into::into).collect(),
            updated_at_ms: w.updated_at_ms,
            lease_ttl_secs: w.lease_ttl_secs,
        }
    }
}

impl TryFrom<pb::WorktreeState> for WorktreeState {
    type Error = ProtoConversionError;

    fn try_from(w: pb::WorktreeState) -> Result<Self, Self::Error> {
        let changes = w
            .changes
            .into_iter()
            .map(FileChange::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            worktree_id: w.worktree_id,
            repo_hash: w.repo_hash,
            branch_hash: w.branch_hash,
            local_branch: None,
            local_root: None,
            developer_id: w.developer_id,
            agent_id: (!w.agent_id.is_empty()).then_some(w.agent_id),
            base_commit_hash: w.base_commit_hash,
            changes,
            updated_at_ms: w.updated_at_ms,
            lease_ttl_secs: w.lease_ttl_secs,
        })
    }
}

impl From<CollisionEvent> for pb::CollisionEvent {
    fn from(e: CollisionEvent) -> Self {
        // Privacy guarantee: `e.local_path` is intentionally discarded.
        Self {
            event_id: e.event_id,
            repo_hash: e.repo_hash,
            path_hash: e.path_hash,
            tier: pb::CollisionTier::from(e.tier) as i32,
            severity: pb::Severity::from(e.severity) as i32,
            local_worktree_id: e.local_worktree_id,
            remote_worktree_id: e.remote_worktree_id,
            remote_developer_id: e.remote_developer_id,
            remote_agent_id: e.remote_agent_id.unwrap_or_default(),
            overlapping_ranges: e.overlapping_ranges.into_iter().map(Into::into).collect(),
            overlapping_symbol_hashes: e.overlapping_symbol_hashes,
            rule_id: e.rule_id.unwrap_or_default(),
            summary: e.summary,
            detected_at_ms: e.detected_at_ms,
        }
    }
}

impl TryFrom<pb::CollisionEvent> for CollisionEvent {
    type Error = ProtoConversionError;

    fn try_from(e: pb::CollisionEvent) -> Result<Self, Self::Error> {
        Ok(Self {
            event_id: e.event_id,
            repo_hash: e.repo_hash,
            path_hash: e.path_hash,
            local_path: None,
            tier: CollisionTier::try_from(e.tier)?,
            severity: Severity::try_from(e.severity)?,
            local_worktree_id: e.local_worktree_id,
            remote_worktree_id: e.remote_worktree_id,
            remote_developer_id: e.remote_developer_id,
            remote_agent_id: (!e.remote_agent_id.is_empty()).then_some(e.remote_agent_id),
            overlapping_ranges: e.overlapping_ranges.into_iter().map(Into::into).collect(),
            overlapping_symbol_hashes: e.overlapping_symbol_hashes,
            rule_id: (!e.rule_id.is_empty()).then_some(e.rule_id),
            summary: e.summary,
            detected_at_ms: e.detected_at_ms,
        })
    }
}

impl From<SyncStateDelta> for pb::SyncDelta {
    fn from(d: SyncStateDelta) -> Self {
        Self {
            repo_hash: d.repo_hash,
            worktree_id: d.worktree_id,
            sequence: d.sequence,
            state: d.state.map(Into::into),
            is_full_snapshot: d.is_full_snapshot,
            remove_worktree: d.remove_worktree,
            sent_at_ms: d.sent_at_ms,
        }
    }
}

impl TryFrom<pb::SyncDelta> for SyncStateDelta {
    type Error = ProtoConversionError;

    fn try_from(d: pb::SyncDelta) -> Result<Self, Self::Error> {
        let state = match d.state {
            Some(s) => Some(WorktreeState::try_from(s)?),
            None => None,
        };
        Ok(Self {
            repo_hash: d.repo_hash,
            worktree_id: d.worktree_id,
            sequence: d.sequence,
            state,
            is_full_snapshot: d.is_full_snapshot,
            remove_worktree: d.remove_worktree,
            sent_at_ms: d.sent_at_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn salted_hasher_is_deterministic_and_salt_sensitive() {
        let h1 = SaltedHasher::from_salt("org-secret-salt-a");
        let h2 = SaltedHasher::from_salt("org-secret-salt-a");
        let h3 = SaltedHasher::from_salt("org-secret-salt-b");

        assert_eq!(h1.hash_path("src/main.rs"), h2.hash_path("./src\\main.rs"));
        assert_eq!(h1.hash_path("src/main.rs").len(), 64);
        assert_ne!(h1.hash_path("src/main.rs"), h3.hash_path("src/main.rs"));

        // Domain separation prevents cross-kind hash collisions for identical strings.
        assert_ne!(h1.hash_repo("main"), h1.hash_branch("main"));
        assert_ne!(h1.hash_path("main"), h1.hash_branch("main"));

        // Symbol hashing includes path, kind, and qualified name.
        let fn_hash = h1.hash_symbol("src/lib.rs", SymbolKind::Function, "foo::bar");
        let struct_hash = h1.hash_symbol("src/lib.rs", SymbolKind::Struct, "foo::bar");
        assert_ne!(fn_hash, struct_hash);

        // Signature normalization collapses extraneous whitespace.
        assert_eq!(
            h1.hash_signature("fn   foo(a:  u32) -> bool"),
            h1.hash_signature("fn foo(a: u32) -> bool")
        );
    }

    #[test]
    fn line_range_overlap_proximity_and_intersection() {
        let a = LineRange::new(10, 20);
        let b = LineRange::new(20, 30);
        let c = LineRange::new(25, 35);
        let reversed = LineRange::new(30, 15);

        assert_eq!(
            reversed,
            LineRange {
                start_line: 15,
                end_line: 30
            }
        );
        assert!(a.overlaps(&b));
        assert_eq!(a.intersection(&b), Some(LineRange::new(20, 20)));
        assert!(!a.overlaps(&c));
        assert!(a.overlaps_with_proximity(&c, 5));
        assert!(!a.overlaps_with_proximity(&c, 4));
        assert_eq!(a.intersection(&c), None);
        assert_eq!(a.len(), 11);

        // Saturating arithmetic near line 0 / u32::MAX must not panic.
        let near_zero = LineRange::new(1, 2);
        assert!(near_zero.overlaps_with_proximity(&LineRange::new(5, 6), 10));
        let near_max = LineRange::new(u32::MAX - 2, u32::MAX);
        assert!(near_max.overlaps_with_proximity(&LineRange::new(u32::MAX - 5, u32::MAX - 4), 5));
    }

    #[test]
    fn proto_roundtrip_strips_all_plaintext_fields() {
        let hasher = SaltedHasher::from_salt("test-salt");
        let secret_path = "src/super_secret_billing_engine.rs";
        let secret_branch = "feat/confidential-project-x";
        let secret_root = "/Users/alice/private/repo";
        let secret_symbol = "calculate_secret_pricing";

        let state = WorktreeState {
            worktree_id: "wt-1".into(),
            repo_hash: hasher.hash_repo("git@github.com:acme/billing.git"),
            branch_hash: hasher.hash_branch(secret_branch),
            local_branch: Some(secret_branch.into()),
            local_root: Some(secret_root.into()),
            developer_id: "dev-alice".into(),
            agent_id: Some("agent-coder".into()),
            base_commit_hash: "deadbeef".into(),
            changes: vec![FileChange {
                path_hash: hasher.hash_path(secret_path),
                local_path: Some(secret_path.into()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(10, 42)],
                symbols: vec![HashedSymbol {
                    symbol_hash: hasher.hash_symbol(
                        secret_path,
                        SymbolKind::Function,
                        secret_symbol,
                    ),
                    kind: SymbolKind::Function,
                    range: LineRange::new(12, 40),
                    signature_hash: hasher.hash_signature("fn calculate_secret_pricing()"),
                    local_name: Some(secret_symbol.into()),
                }],
                is_critical_asset: true,
                critical_rule_id: Some("billing-core".into()),
                modified_at_ms: 1_700_000_000_000,
            }],
            updated_at_ms: 1_700_000_000_123,
            lease_ttl_secs: 60,
        };

        let delta = SyncStateDelta {
            repo_hash: state.repo_hash.clone(),
            worktree_id: state.worktree_id.clone(),
            sequence: 7,
            state: Some(state),
            is_full_snapshot: true,
            remove_worktree: false,
            sent_at_ms: 1_700_000_000_200,
        };

        let wire: pb::SyncDelta = delta.clone().into();
        let encoded = wire.encode_to_vec();
        let encoded_lossy = String::from_utf8_lossy(&encoded);

        assert!(!encoded_lossy.contains(secret_path));
        assert!(!encoded_lossy.contains(secret_branch));
        assert!(!encoded_lossy.contains(secret_root));
        assert!(!encoded_lossy.contains(secret_symbol));

        let decoded_wire = pb::SyncDelta::decode(encoded.as_slice()).unwrap();
        let decoded = SyncStateDelta::try_from(decoded_wire).unwrap();
        let decoded_state = decoded.state.unwrap();

        assert_eq!(decoded.sequence, 7);
        assert_eq!(decoded_state.local_branch, None);
        assert_eq!(decoded_state.local_root, None);
        assert_eq!(decoded_state.changes[0].local_path, None);
        assert_eq!(decoded_state.changes[0].symbols[0].local_name, None);
        assert_eq!(
            decoded_state.changes[0].path_hash,
            hasher.hash_path(secret_path)
        );
    }

    #[test]
    fn collision_event_proto_roundtrip() {
        let ev = CollisionEvent {
            event_id: "evt-1".into(),
            repo_hash: "repo-h".into(),
            path_hash: "path-h".into(),
            local_path: Some("Cargo.lock".into()),
            tier: CollisionTier::Tier4CriticalAsset,
            severity: Severity::Block,
            local_worktree_id: "wt-a".into(),
            remote_worktree_id: "wt-b".into(),
            remote_developer_id: "dev-bob".into(),
            remote_agent_id: None,
            overlapping_ranges: vec![LineRange::new(1, 50)],
            overlapping_symbol_hashes: vec!["sym-h".into()],
            rule_id: Some("builtin:lockfile".into()),
            summary: "Critical asset conflict".into(),
            detected_at_ms: 1_700_000_001_000,
        };

        let pb_ev: pb::CollisionEvent = ev.clone().into();
        let roundtrip = CollisionEvent::try_from(pb_ev).unwrap();
        assert_eq!(roundtrip.tier, CollisionTier::Tier4CriticalAsset);
        assert_eq!(roundtrip.severity, Severity::Block);
        assert_eq!(roundtrip.local_path, None);
        assert_eq!(roundtrip.rule_id.as_deref(), Some("builtin:lockfile"));
    }

    #[test]
    fn proto_conversion_rejects_unspecified_enums_and_missing_range() {
        assert_eq!(
            ChangeKind::try_from(0),
            Err(ProtoConversionError::InvalidEnum {
                field: "change_kind",
                value: 0,
            })
        );
        assert_eq!(
            CollisionTier::try_from(99),
            Err(ProtoConversionError::InvalidEnum {
                field: "collision_tier",
                value: 99,
            })
        );
        let bad_sym = pb::HashedSymbol {
            symbol_hash: "h".into(),
            kind: pb::SymbolKind::Function as i32,
            range: None,
            signature_hash: "s".into(),
        };
        assert_eq!(
            HashedSymbol::try_from(bad_sym),
            Err(ProtoConversionError::MissingField("range"))
        );
    }
}
