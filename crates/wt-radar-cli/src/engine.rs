//! Engine abstraction matching `wt-radar-core::RadarEngine`'s contract, plus a
//! self-contained `LocalFallbackEngine` for standalone compilation and testing.
//!
//! During Step 2 integration, `open_default_engine` can be switched directly to
//! `CoreEngineAdapter(wt_radar_core::RadarEngine::discover(path)?)` without
//! changing any CLI, IPC, TUI, Hub, or MCP callers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wt_radar_proto::domain::normalize_rel_path;
use wt_radar_proto::{
    now_unix_ms, CollisionEvent, CollisionTier, FileChange, LineRange, PolicyConfig, SaltedHasher,
    Severity, WorktreeState,
};

/// Point-in-time snapshot produced by a radar scan.
///
/// Mirrors `wt_radar_core::ScanReport` field-for-field so integration is a direct conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanSnapshot {
    pub repo_hash: String,
    pub worktrees: Vec<WorktreeState>,
    pub collisions: Vec<CollisionEvent>,
    pub degraded_ast: bool,
    pub scan_duration_ms: u64,
    pub rss_bytes: u64,
}

impl ScanSnapshot {
    /// Highest collision severity currently present in this snapshot.
    pub fn highest_severity(&self) -> Option<Severity> {
        self.collisions.iter().map(|c| c.severity).max()
    }

    /// Filter collisions to those meeting or exceeding `min_severity`.
    pub fn filtered_collisions(&self, min_severity: Option<Severity>) -> Vec<&CollisionEvent> {
        match min_severity {
            Some(min) => self
                .collisions
                .iter()
                .filter(|c| c.severity >= min)
                .collect(),
            None => self.collisions.iter().collect(),
        }
    }
}

/// Core engine contract consumed by CLI, daemon IPC, TUI, Hub sync, and MCP server.
pub trait EngineBackend: Send + Sync {
    /// Run a local scan across discovered worktrees.
    fn scan_once(&self) -> Result<ScanSnapshot>;

    /// Run a scan combining local worktrees with synced remote peer worktrees.
    fn scan_with_remote(&self, remote_peers: &[WorktreeState]) -> Result<ScanSnapshot>;

    /// Check a specific file path for collisions across local and remote worktrees.
    fn check_file(
        &self,
        file_path: &Path,
        remote_peers: &[WorktreeState],
    ) -> Result<Vec<CollisionEvent>>;

    /// Active `.wtradar.toml` policy configuration.
    fn policy(&self) -> &PolicyConfig;

    /// Canonical repository root path.
    fn repo_root(&self) -> &Path;

    /// Salted BLAKE3 hash of the repository identifier.
    fn repo_hash(&self) -> &str;

    /// Salted BLAKE3 hasher configured for this repository.
    fn hasher(&self) -> &SaltedHasher;
}

/// Version of the linked `wt-radar-core` crate.
pub fn core_crate_version() -> &'static str {
    wt_radar_core::crate_version()
}

impl From<wt_radar_core::ScanReport> for ScanSnapshot {
    fn from(report: wt_radar_core::ScanReport) -> Self {
        Self {
            repo_hash: report.repo_hash,
            worktrees: report.worktrees,
            collisions: report.collisions,
            degraded_ast: report.degraded_ast,
            scan_duration_ms: report.scan_duration_ms,
            rss_bytes: report.rss_bytes,
        }
    }
}

/// Production [`EngineBackend`] adapter backed by `wt_radar_core::RadarEngine`
/// (pure-Rust `gix` worktree discovery, 4-tier Tree-sitter AST collision engine,
/// and RSS resource guard).
pub struct CoreEngineAdapter {
    inner: wt_radar_core::RadarEngine,
}

impl CoreEngineAdapter {
    /// Wrap a discovered [`wt_radar_core::RadarEngine`].
    pub fn new(inner: wt_radar_core::RadarEngine) -> Self {
        Self { inner }
    }

    /// Discover the Git repository enclosing `path` and construct a [`CoreEngineAdapter`].
    pub fn discover(path: &Path) -> Result<Self> {
        let engine = wt_radar_core::RadarEngine::discover(path).with_context(|| {
            format!(
                "failed to initialize wt-radar-core engine at {}",
                path.display()
            )
        })?;
        Ok(Self::new(engine))
    }

    /// Access the underlying [`wt_radar_core::RadarEngine`].
    pub fn inner(&self) -> &wt_radar_core::RadarEngine {
        &self.inner
    }
}

impl EngineBackend for CoreEngineAdapter {
    fn scan_once(&self) -> Result<ScanSnapshot> {
        self.inner
            .scan_once()
            .map(ScanSnapshot::from)
            .map_err(anyhow::Error::from)
    }

    fn scan_with_remote(&self, remote_peers: &[WorktreeState]) -> Result<ScanSnapshot> {
        let report = self.inner.scan_with_remote(remote_peers)?;
        let mut snapshot = ScanSnapshot::from(report);
        let mut seen: HashSet<String> = snapshot
            .worktrees
            .iter()
            .map(|w| w.worktree_id.clone())
            .collect();
        for peer in remote_peers {
            if peer.repo_hash == snapshot.repo_hash && seen.insert(peer.worktree_id.clone()) {
                snapshot.worktrees.push(peer.clone());
            }
        }
        Ok(snapshot)
    }

    fn check_file(
        &self,
        file_path: &Path,
        remote_peers: &[WorktreeState],
    ) -> Result<Vec<CollisionEvent>> {
        self.inner
            .check_file(file_path, remote_peers)
            .map_err(anyhow::Error::from)
    }

    fn policy(&self) -> &PolicyConfig {
        self.inner.policy()
    }

    fn repo_root(&self) -> &Path {
        self.inner.repo_root()
    }

    fn repo_hash(&self) -> &str {
        self.inner.repo_hash()
    }

    fn hasher(&self) -> &SaltedHasher {
        self.inner.hasher()
    }
}

/// Open the default production engine backend (`wt_radar_core::RadarEngine`) for `path`.
pub fn open_default_engine(path: &Path) -> Result<Arc<dyn EngineBackend>> {
    Ok(Arc::new(CoreEngineAdapter::discover(path)?))
}

/// Read current process resident set size (RSS) in bytes.
pub fn current_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = fs::read_to_string("/proc/self/statm") {
            if let Some(rss_pages) = statm.split_whitespace().nth(1) {
                if let Ok(pages) = rss_pages.parse::<u64>() {
                    // SAFETY: sysconf(_SC_PAGESIZE) is a standard POSIX query with no preconditions.
                    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
                    if page_size > 0 {
                        return pages.saturating_mul(page_size as u64);
                    }
                }
            }
        }
        0
    }

    #[cfg(target_os = "macos")]
    {
        // SAFETY: zeroed rusage struct passed to POSIX getrusage(RUSAGE_SELF).
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc == 0 && usage.ru_maxrss > 0 {
            // On macOS, ru_maxrss is reported in bytes.
            usage.ru_maxrss as u64
        } else {
            0
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// Load `.wtradar.toml` from `repo_root` if present, otherwise return `PolicyConfig::default()`.
pub fn load_policy_from_dir(repo_root: &Path) -> Result<PolicyConfig> {
    let config_path = repo_root.join(".wtradar.toml");
    if !config_path.exists() {
        return Ok(PolicyConfig::default());
    }
    let raw = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    PolicyConfig::parse_toml(&raw)
        .with_context(|| format!("failed to parse {}", config_path.display()))
}

/// Lightweight, self-contained fallback engine used while `wt-radar-core` is built in parallel
/// and for deterministic testing of CLI, IPC, TUI, Hub client, and MCP server.
pub struct LocalFallbackEngine {
    repo_root: PathBuf,
    repo_hash: String,
    policy: PolicyConfig,
    hasher: SaltedHasher,
    developer_id: String,
    /// Optional injected local worktrees (useful in unit/integration tests and dry runs).
    injected_worktrees: RwLock<Option<Vec<WorktreeState>>>,
}

impl LocalFallbackEngine {
    /// Discover repository root, load `.wtradar.toml`, and derive the salted BLAKE3 hasher.
    pub fn discover(path: &Path) -> Result<Self> {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let repo_root = find_git_root(&canonical).unwrap_or(canonical);
        let policy = load_policy_from_dir(&repo_root)?;
        Self::with_policy(repo_root, policy)
    }

    /// Construct with an explicit repository root and `PolicyConfig`.
    pub fn with_policy(repo_root: PathBuf, policy: PolicyConfig) -> Result<Self> {
        let salt = std::env::var(&policy.hub.salt_env_var)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "wt-radar-local-default-salt".to_string());
        let hasher = SaltedHasher::from_salt(&salt);
        let repo_identifier = repo_root.to_string_lossy().to_string();
        let repo_hash = hasher.hash_repo(&repo_identifier);
        let developer_id = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "local-dev".to_string());

        Ok(Self {
            repo_root,
            repo_hash,
            policy,
            hasher,
            developer_id,
            injected_worktrees: RwLock::new(None),
        })
    }

    /// Inject explicit worktree states (primarily for deterministic testing).
    pub fn with_worktrees(self, worktrees: Vec<WorktreeState>) -> Self {
        if let Ok(mut guard) = self.injected_worktrees.write() {
            *guard = Some(worktrees);
        }
        self
    }

    /// Replace injected worktree states at runtime (useful for testing live updates).
    pub fn set_worktrees(&self, worktrees: Vec<WorktreeState>) {
        if let Ok(mut guard) = self.injected_worktrees.write() {
            *guard = Some(worktrees);
        }
    }

    fn collect_local_worktrees(&self) -> Vec<WorktreeState> {
        if let Ok(guard) = self.injected_worktrees.read() {
            if let Some(ref wts) = *guard {
                return wts.clone();
            }
        }
        discover_worktree_metadata(
            &self.repo_root,
            &self.repo_hash,
            &self.hasher,
            &self.developer_id,
            self.policy.hub.lease_ttl_secs,
        )
    }

    /// Normalize a user-supplied file path relative to `repo_root`.
    pub fn normalize_file_path(&self, file_path: &Path) -> String {
        let rel = if file_path.is_absolute() {
            file_path
                .strip_prefix(&self.repo_root)
                .unwrap_or(file_path)
                .to_string_lossy()
                .to_string()
        } else {
            file_path.to_string_lossy().to_string()
        };
        normalize_rel_path(&rel)
    }
}

impl EngineBackend for LocalFallbackEngine {
    fn scan_once(&self) -> Result<ScanSnapshot> {
        self.scan_with_remote(&[])
    }

    fn scan_with_remote(&self, remote_peers: &[WorktreeState]) -> Result<ScanSnapshot> {
        let start = Instant::now();
        let local_wts = self.collect_local_worktrees();

        let mut all_worktrees = local_wts.clone();
        let mut seen_ids: HashSet<String> = all_worktrees
            .iter()
            .map(|w| w.worktree_id.clone())
            .collect();
        for peer in remote_peers {
            if seen_ids.insert(peer.worktree_id.clone()) {
                all_worktrees.push(peer.clone());
            }
        }

        let collisions = detect_collisions_across_worktrees(&all_worktrees, &self.policy);
        let scan_duration_ms = start.elapsed().as_millis() as u64;
        let rss_bytes = current_rss_bytes();
        let degraded_ast =
            rss_bytes > u64::from(self.policy.resources.max_rss_mb).saturating_mul(1024 * 1024);

        Ok(ScanSnapshot {
            repo_hash: self.repo_hash.clone(),
            worktrees: all_worktrees,
            collisions,
            degraded_ast,
            scan_duration_ms,
            rss_bytes,
        })
    }

    fn check_file(
        &self,
        file_path: &Path,
        remote_peers: &[WorktreeState],
    ) -> Result<Vec<CollisionEvent>> {
        let normalized = self.normalize_file_path(file_path);
        let target_hash = self.hasher.hash_path(&normalized);
        let snapshot = self.scan_with_remote(remote_peers)?;

        let mut matched: Vec<CollisionEvent> = snapshot
            .collisions
            .into_iter()
            .filter(|c| {
                c.path_hash == target_hash
                    || c.local_path
                        .as_deref()
                        .map(normalize_rel_path)
                        .is_some_and(|p| p == normalized)
            })
            .collect();

        // Also detect if any single peer worktree has modified this file while the caller
        // is about to edit it (proactive check before saving edits).
        if matched.is_empty() {
            let local_wt_id = snapshot
                .worktrees
                .first()
                .map(|w| w.worktree_id.clone())
                .unwrap_or_else(|| "local".to_string());

            for wt in &snapshot.worktrees {
                if snapshot.worktrees.len() > 1 && wt.worktree_id == local_wt_id {
                    continue;
                }
                for change in &wt.changes {
                    let path_matches = change.path_hash == target_hash
                        || change
                            .local_path
                            .as_deref()
                            .map(normalize_rel_path)
                            .is_some_and(|p| p == normalized);
                    if !path_matches {
                        continue;
                    }
                    let critical_rule = self.policy.matches_critical_asset(&normalized);
                    let (tier, severity, rule_id) = if let Some(ref rule) = critical_rule {
                        (
                            CollisionTier::Tier4CriticalAsset,
                            rule.severity,
                            Some(rule.id.clone()),
                        )
                    } else if change.is_critical_asset {
                        (
                            CollisionTier::Tier4CriticalAsset,
                            self.policy
                                .severity_for_tier(CollisionTier::Tier4CriticalAsset),
                            change.critical_rule_id.clone(),
                        )
                    } else {
                        (
                            CollisionTier::Tier1Path,
                            self.policy.severity_for_tier(CollisionTier::Tier1Path),
                            None,
                        )
                    };

                    matched.push(CollisionEvent {
                        event_id: Uuid::new_v4().to_string(),
                        repo_hash: self.repo_hash.clone(),
                        path_hash: change.path_hash.clone(),
                        local_path: Some(normalized.clone()),
                        tier,
                        severity,
                        local_worktree_id: local_wt_id.clone(),
                        remote_worktree_id: wt.worktree_id.clone(),
                        remote_developer_id: wt.developer_id.clone(),
                        remote_agent_id: wt.agent_id.clone(),
                        overlapping_ranges: change.hunks.clone(),
                        overlapping_symbol_hashes: change
                            .symbols
                            .iter()
                            .map(|s| s.symbol_hash.clone())
                            .collect(),
                        rule_id,
                        summary: format!(
                            "Active modification in worktree '{}' on {}",
                            wt.worktree_id, normalized
                        ),
                        detected_at_ms: now_unix_ms(),
                    });
                }
            }
        }

        matched.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| b.tier.cmp(&a.tier))
        });
        Ok(matched)
    }

    fn policy(&self) -> &PolicyConfig {
        &self.policy
    }

    fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    fn repo_hash(&self) -> &str {
        &self.repo_hash
    }

    fn hasher(&self) -> &SaltedHasher {
        &self.hasher
    }
}

/// Pairwise four-tier collision detection across worktree states.
pub fn detect_collisions_across_worktrees(
    worktrees: &[WorktreeState],
    policy: &PolicyConfig,
) -> Vec<CollisionEvent> {
    let mut events = Vec::new();
    let mut seen_pairs: HashSet<(String, String, String)> = HashSet::new();

    for i in 0..worktrees.len() {
        for j in (i + 1)..worktrees.len() {
            let wt_a = &worktrees[i];
            let wt_b = &worktrees[j];
            if wt_a.worktree_id == wt_b.worktree_id {
                continue;
            }

            let b_by_hash: HashMap<&str, &FileChange> = wt_b
                .changes
                .iter()
                .map(|c| (c.path_hash.as_str(), c))
                .collect();

            for ch_a in &wt_a.changes {
                let Some(ch_b) = b_by_hash.get(ch_a.path_hash.as_str()) else {
                    continue;
                };
                let key = (
                    wt_a.worktree_id.clone(),
                    wt_b.worktree_id.clone(),
                    ch_a.path_hash.clone(),
                );
                if !seen_pairs.insert(key) {
                    continue;
                }

                let local_path = ch_a.local_path.clone().or_else(|| ch_b.local_path.clone());
                let overlapping_ranges = compute_overlapping_ranges(
                    &ch_a.hunks,
                    &ch_b.hunks,
                    policy.severity.hunk_proximity_lines,
                );
                let overlapping_symbols = compute_overlapping_symbols(ch_a, ch_b);

                let critical_rule = local_path
                    .as_deref()
                    .and_then(|p| policy.matches_critical_asset(p));
                let is_critical =
                    critical_rule.is_some() || ch_a.is_critical_asset || ch_b.is_critical_asset;

                let (tier, severity, rule_id) = if is_critical {
                    let sev = critical_rule
                        .as_ref()
                        .map(|r| r.severity)
                        .unwrap_or_else(|| {
                            policy.severity_for_tier(CollisionTier::Tier4CriticalAsset)
                        });
                    let rid = critical_rule
                        .as_ref()
                        .map(|r| r.id.clone())
                        .or_else(|| ch_a.critical_rule_id.clone())
                        .or_else(|| ch_b.critical_rule_id.clone());
                    (CollisionTier::Tier4CriticalAsset, sev, rid)
                } else if !overlapping_symbols.is_empty() {
                    (
                        CollisionTier::Tier3AstSemantic,
                        policy.severity_for_tier(CollisionTier::Tier3AstSemantic),
                        None,
                    )
                } else if !overlapping_ranges.is_empty() {
                    (
                        CollisionTier::Tier2Hunk,
                        policy.severity_for_tier(CollisionTier::Tier2Hunk),
                        None,
                    )
                } else {
                    (
                        CollisionTier::Tier1Path,
                        policy.severity_for_tier(CollisionTier::Tier1Path),
                        None,
                    )
                };

                let display_path = local_path
                    .as_deref()
                    .unwrap_or(&ch_a.path_hash[..ch_a.path_hash.len().min(12)]);
                let summary = format!(
                    "{} collision on {} between '{}' and '{}'",
                    tier, display_path, wt_a.worktree_id, wt_b.worktree_id
                );

                events.push(CollisionEvent {
                    event_id: Uuid::new_v4().to_string(),
                    repo_hash: wt_a.repo_hash.clone(),
                    path_hash: ch_a.path_hash.clone(),
                    local_path,
                    tier,
                    severity,
                    local_worktree_id: wt_a.worktree_id.clone(),
                    remote_worktree_id: wt_b.worktree_id.clone(),
                    remote_developer_id: wt_b.developer_id.clone(),
                    remote_agent_id: wt_b.agent_id.clone(),
                    overlapping_ranges,
                    overlapping_symbol_hashes: overlapping_symbols,
                    rule_id,
                    summary,
                    detected_at_ms: now_unix_ms(),
                });
            }
        }
    }

    events.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.tier.cmp(&a.tier))
    });
    events
}

fn compute_overlapping_ranges(
    a: &[LineRange],
    b: &[LineRange],
    proximity_lines: u32,
) -> Vec<LineRange> {
    let mut overlaps = Vec::new();
    for ra in a {
        for rb in b {
            if let Some(inter) = ra.intersection(rb) {
                overlaps.push(inter);
            } else if ra.overlaps_with_proximity(rb, proximity_lines) {
                overlaps.push(LineRange::new(
                    ra.start_line.min(rb.start_line),
                    ra.end_line.max(rb.end_line),
                ));
            }
        }
    }
    overlaps
}

fn compute_overlapping_symbols(a: &FileChange, b: &FileChange) -> Vec<String> {
    let b_syms: HashSet<&str> = b.symbols.iter().map(|s| s.symbol_hash.as_str()).collect();
    a.symbols
        .iter()
        .filter(|s| b_syms.contains(s.symbol_hash.as_str()))
        .map(|s| s.symbol_hash.clone())
        .collect()
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn read_head_branch(git_dir: &Path) -> (String, String) {
    let head_path = git_dir.join("HEAD");
    if let Ok(content) = fs::read_to_string(&head_path) {
        let trimmed = content.trim();
        if let Some(ref_path) = trimmed.strip_prefix("ref:") {
            let ref_path = ref_path.trim();
            let branch = ref_path
                .strip_prefix("refs/heads/")
                .unwrap_or(ref_path)
                .to_string();
            let commit = fs::read_to_string(git_dir.join(ref_path))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "0000000".to_string());
            return (branch, commit);
        }
        if !trimmed.is_empty() {
            return ("HEAD".to_string(), trimmed.to_string());
        }
    }
    ("main".to_string(), "0000000".to_string())
}

fn resolve_git_dir(worktree_root: &Path) -> Option<PathBuf> {
    let dot_git = worktree_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        if let Ok(text) = fs::read_to_string(&dot_git) {
            if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                let path = PathBuf::from(rest.trim());
                return Some(if path.is_absolute() {
                    path
                } else {
                    worktree_root.join(path)
                });
            }
        }
    }
    None
}

fn discover_worktree_metadata(
    repo_root: &Path,
    repo_hash: &str,
    hasher: &SaltedHasher,
    developer_id: &str,
    lease_ttl_secs: u32,
) -> Vec<WorktreeState> {
    let mut results = Vec::new();
    let now = now_unix_ms();

    let git_dir = resolve_git_dir(repo_root);
    let common_git_dir = git_dir.as_ref().and_then(|gd| {
        let commondir_file = gd.join("commondir");
        if commondir_file.is_file() {
            fs::read_to_string(&commondir_file)
                .ok()
                .map(|rel| gd.join(rel.trim()))
        } else {
            Some(gd.clone())
        }
    });

    let (main_branch, main_commit) = git_dir
        .as_deref()
        .map(read_head_branch)
        .unwrap_or_else(|| ("main".to_string(), "0000000".to_string()));

    let main_id = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "main".to_string());

    results.push(WorktreeState {
        worktree_id: main_id,
        repo_hash: repo_hash.to_string(),
        branch_hash: hasher.hash_branch(&main_branch),
        local_branch: Some(main_branch),
        local_root: Some(repo_root.to_string_lossy().to_string()),
        developer_id: developer_id.to_string(),
        agent_id: None,
        base_commit_hash: main_commit,
        changes: Vec::new(),
        updated_at_ms: now,
        lease_ttl_secs,
    });

    // Discover linked worktrees under `<common_git_dir>/worktrees/*`.
    if let Some(common_dir) = common_git_dir {
        let worktrees_dir = common_dir.join("worktrees");
        if let Ok(entries) = fs::read_dir(&worktrees_dir) {
            for entry in entries.flatten() {
                let wt_meta_dir = entry.path();
                if !wt_meta_dir.is_dir() {
                    continue;
                }
                let wt_name = entry.file_name().to_string_lossy().to_string();
                let wt_root = fs::read_to_string(wt_meta_dir.join("gitdir"))
                    .ok()
                    .map(|p| {
                        let p = PathBuf::from(p.trim());
                        p.parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| p.clone())
                    });
                if wt_root.as_deref() == Some(repo_root) {
                    continue;
                }
                let (branch, commit) = read_head_branch(&wt_meta_dir);
                results.push(WorktreeState {
                    worktree_id: wt_name,
                    repo_hash: repo_hash.to_string(),
                    branch_hash: hasher.hash_branch(&branch),
                    local_branch: Some(branch),
                    local_root: wt_root.map(|p| p.to_string_lossy().to_string()),
                    developer_id: developer_id.to_string(),
                    agent_id: None,
                    base_commit_hash: commit,
                    changes: Vec::new(),
                    updated_at_ms: now,
                    lease_ttl_secs,
                });
            }
        }
    }

    results
}
