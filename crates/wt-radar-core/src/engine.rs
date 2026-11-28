//! Public [`RadarEngine`] facade and [`ScanReport`] for local & remote collision detection.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use wt_radar_proto::{
    now_unix_ms, ChangeKind, CollisionDetector, CollisionEvent, FileChange, PolicyConfig,
    SaltedHasher, WorktreeState,
};

use crate::ast::AstAnalyzer;
use crate::detector::FourTierDetector;
use crate::error::{CoreError, Result};
use crate::git::{discover_repo_context, scan_all_worktrees, RepoContext};
use crate::policy::{build_hasher, load_policy};
use crate::resources::{current_rss_bytes, ResourceGuard};

/// Complete result of a repository-wide worktree scan and collision check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub repo_hash: String,
    pub worktrees: Vec<WorktreeState>,
    pub collisions: Vec<CollisionEvent>,
    pub degraded_ast: bool,
    pub scan_duration_ms: u64,
    pub rss_bytes: u64,
}

/// Primary local engine coordinating pure-Rust Git worktree discovery, policy loading,
/// resource ceiling guards, Tier 3 AST symbol analysis, and 4-tier collision detection.
#[derive(Debug, Clone)]
pub struct RadarEngine {
    repo_root: PathBuf,
    active_worktree_root: Option<PathBuf>,
    repo_hash: String,
    policy: PolicyConfig,
    hasher: SaltedHasher,
    detector: FourTierDetector,
    ast: AstAnalyzer,
    resources: ResourceGuard,
}

impl RadarEngine {
    /// Discover the Git repository enclosing `path`, load `.wtradar.toml` (falling back
    /// to [`PolicyConfig::default()`]), and initialize a [`RadarEngine`].
    pub fn discover(path: &Path) -> Result<Self> {
        let ctx = discover_repo_context(path)?;
        let policy = load_policy(&ctx.main_root)?;
        Self::from_context(ctx, policy)
    }

    /// Initialize a [`RadarEngine`] for `repo_root` with an explicit [`PolicyConfig`].
    pub fn with_policy(repo_root: PathBuf, policy: PolicyConfig) -> Result<Self> {
        policy.validate()?;
        let ctx = discover_repo_context(&repo_root)?;
        Self::from_context(ctx, policy)
    }

    fn from_context(ctx: RepoContext, policy: PolicyConfig) -> Result<Self> {
        let hasher = build_hasher(&policy, &ctx.repo_identifier);
        let repo_hash = hasher.hash_repo(&ctx.repo_identifier);
        let resources = ResourceGuard::new(&policy.resources);

        Ok(Self {
            repo_root: ctx.main_root,
            active_worktree_root: ctx.active_worktree_root,
            repo_hash,
            policy,
            hasher,
            detector: FourTierDetector::new(),
            ast: AstAnalyzer::new(),
            resources,
        })
    }

    /// Scan all local Git worktrees (main + linked) and detect collisions between them.
    pub fn scan_once(&self) -> Result<ScanReport> {
        self.scan_with_remote(&[])
    }

    /// Scan all local Git worktrees and evaluate collisions against both local sibling
    /// worktrees and `remote_peers` received from `wt-radar-hub`.
    pub fn scan_with_remote(&self, remote_peers: &[WorktreeState]) -> Result<ScanReport> {
        self.scan_internal(remote_peers, false)
    }

    /// Scan all local worktrees with an optional caller-requested AST degradation flag
    /// (e.g., when [`crate::watcher::AdaptiveDebouncer`] detects a filesystem burst).
    pub fn scan_with_remote_and_degradation(
        &self,
        remote_peers: &[WorktreeState],
        force_degrade_ast: bool,
    ) -> Result<ScanReport> {
        self.scan_internal(remote_peers, force_degrade_ast)
    }

    fn scan_internal(
        &self,
        remote_peers: &[WorktreeState],
        force_degrade_ast: bool,
    ) -> Result<ScanReport> {
        let started = Instant::now();
        let snapshot = self.resources.snapshot();
        let degraded_ast = force_degrade_ast || snapshot.degraded_ast;
        let enable_ast = self.policy.ast.enabled && !degraded_ast;

        let mut worktrees = scan_all_worktrees(
            &self.repo_root,
            self.active_worktree_root.as_deref(),
            &self.repo_hash,
            &self.policy,
            &self.hasher,
            &self.ast,
            enable_ast,
        )?;

        // Ensure the active worktree (if discovered from a specific worktree) appears first
        // so pair deduplication puts it in `local_worktree_id`.
        if let Some(active_root) = &self.active_worktree_root {
            let active_str = active_root.to_string_lossy();
            if let Some(idx) = worktrees
                .iter()
                .position(|wt| wt.local_root.as_deref() == Some(active_str.as_ref()))
            {
                if idx > 0 {
                    worktrees.swap(0, idx);
                }
            }
        }

        let local_ids: HashSet<&str> = worktrees
            .iter()
            .map(|wt| wt.worktree_id.as_str())
            .collect();
        let filtered_remote: Vec<WorktreeState> = remote_peers
            .iter()
            .filter(|peer| {
                peer.repo_hash == self.repo_hash && !local_ids.contains(peer.worktree_id.as_str())
            })
            .cloned()
            .collect();

        let mut collisions = Vec::new();
        for i in 0..worktrees.len() {
            let local = &worktrees[i];
            let mut peers: Vec<WorktreeState> = Vec::with_capacity(
                worktrees.len().saturating_sub(i + 1) + filtered_remote.len(),
            );
            peers.extend(worktrees[i + 1..].iter().cloned());
            peers.extend(filtered_remote.iter().cloned());

            if !peers.is_empty() {
                collisions.extend(self.detector.detect(local, &peers, &self.policy));
            }
        }

        // Deterministic top-level ordering.
        collisions.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| b.tier.cmp(&a.tier))
                .then_with(|| a.path_hash.cmp(&b.path_hash))
                .then_with(|| a.local_worktree_id.cmp(&b.local_worktree_id))
                .then_with(|| a.remote_worktree_id.cmp(&b.remote_worktree_id))
        });

        let scan_duration_ms = started.elapsed().as_millis() as u64;
        let rss_bytes = current_rss_bytes().max(snapshot.rss_bytes);

        Ok(ScanReport {
            repo_hash: self.repo_hash.clone(),
            worktrees,
            collisions,
            degraded_ast,
            scan_duration_ms,
            rss_bytes,
        })
    }

    /// Check a specific `file_path` (either repository-relative or absolute) for active
    /// or prospective collisions against all sibling local worktrees and `remote_peers`.
    ///
    /// If `file_path` has not yet been modified in the target worktree (e.g., an MCP
    /// agent performing a pre-edit safety check), a prospective change is synthesized
    /// so Tier 1, Tier 3 (AST), and Tier 4 (critical asset) collisions are caught
    /// before the edit is written.
    pub fn check_file(
        &self,
        file_path: &Path,
        remote_peers: &[WorktreeState],
    ) -> Result<Vec<CollisionEvent>> {
        let report = self.scan_with_remote(remote_peers)?;
        let (target_wt_idx, rel_path) = self.resolve_file_target(file_path, &report.worktrees)?;
        let path_hash = self.hasher.hash_path(&rel_path);

        let local_ids: HashSet<&str> = report
            .worktrees
            .iter()
            .map(|wt| wt.worktree_id.as_str())
            .collect();

        let mut target_wt = report.worktrees[target_wt_idx].clone();
        let already_dirty = target_wt.changes.iter().any(|c| c.path_hash == path_hash);

        if !already_dirty {
            // Synthesize a prospective edit so pre-edit checks detect active peer edits & critical assets.
            let critical_rule = self.policy.matches_critical_asset(&rel_path);
            let abs_path = target_wt
                .local_root
                .as_deref()
                .map(|r| Path::new(r).join(&rel_path))
                .unwrap_or_else(|| self.repo_root.join(&rel_path));
            let symbols = if self.policy.ast.enabled && !report.degraded_ast {
                std::fs::read_to_string(&abs_path)
                    .ok()
                    .filter(|s| s.len() as u64 <= self.policy.resources.max_file_size_bytes)
                    .map(|src| {
                        self.ast.extract_symbols(
                            &rel_path,
                            &src,
                            None,
                            &[],
                            &self.policy.ast,
                            &self.hasher,
                        )
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            target_wt.changes.push(FileChange {
                path_hash: path_hash.clone(),
                local_path: Some(rel_path),
                kind: ChangeKind::Modified,
                hunks: Vec::new(),
                symbols,
                is_critical_asset: critical_rule.is_some(),
                critical_rule_id: critical_rule.map(|r| r.id),
                modified_at_ms: now_unix_ms(),
            });
        }

        let mut peers: Vec<WorktreeState> = report
            .worktrees
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != target_wt_idx)
            .map(|(_, wt)| wt.clone())
            .collect();
        peers.extend(
            remote_peers
                .iter()
                .filter(|peer| {
                    peer.repo_hash == self.repo_hash
                        && !local_ids.contains(peer.worktree_id.as_str())
                })
                .cloned(),
        );

        let all_events = self.detector.detect(&target_wt, &peers, &self.policy);
        let matching = all_events
            .into_iter()
            .filter(|ev| ev.path_hash == path_hash)
            .collect();

        Ok(matching)
    }

    fn resolve_file_target(
        &self,
        file_path: &Path,
        worktrees: &[WorktreeState],
    ) -> Result<(usize, String)> {
        if worktrees.is_empty() {
            return Err(CoreError::NotInWorktree(self.repo_root.clone()));
        }

        if file_path.is_absolute() {
            let canonical_file = std::fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
            // Match longest worktree root prefix first so nested worktrees (e.g. `.worktrees/foo`) win over main root.
            let mut best: Option<(usize, usize, String)> = None;
            for (idx, wt) in worktrees.iter().enumerate() {
                if let Some(root_str) = wt.local_root.as_deref() {
                    let root_path = Path::new(root_str);
                    let canonical_root =
                        std::fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_path_buf());
                    if let Ok(rel) = canonical_file.strip_prefix(&canonical_root) {
                        let depth = canonical_root.as_os_str().len();
                        let rel_norm = wt_radar_proto::domain::normalize_rel_path(
                            &rel.to_string_lossy(),
                        );
                        if best.as_ref().map_or(true, |b| depth > b.1) {
                            best = Some((idx, depth, rel_norm));
                        }
                    }
                }
            }
            if let Some((idx, _, rel)) = best {
                return Ok((idx, rel));
            }
        }

        let rel = wt_radar_proto::domain::normalize_rel_path(&file_path.to_string_lossy());
        Ok((0, rel))
    }

    /// Reference to the active [`PolicyConfig`].
    pub fn policy(&self) -> &PolicyConfig {
        &self.policy
    }

    /// Canonical main repository root path.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Salted BLAKE3 repository identifier hash.
    pub fn repo_hash(&self) -> &str {
        &self.repo_hash
    }

    /// Reference to the configured [`SaltedHasher`].
    pub fn hasher(&self) -> &SaltedHasher {
        &self.hasher
    }

    /// Reference to the [`FourTierDetector`].
    pub fn detector(&self) -> &FourTierDetector {
        &self.detector
    }
}
