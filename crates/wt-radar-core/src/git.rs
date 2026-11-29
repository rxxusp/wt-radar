//! Pure-Rust Git worktree discovery, `.gitignore`-aware status scanning, merge-base
//! resolution, and `similar` line-range hunk diffing backed by `gix` (gitoxide).
//!
//! Zero `git` CLI subprocesses and zero `libgit2`/`git2` C dependencies.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice;
use similar::{DiffOp, TextDiff};
use tracing::debug;
use wt_radar_proto::domain::normalize_rel_path;
use wt_radar_proto::{
    now_unix_ms, ChangeKind, FileChange, LineRange, PolicyConfig, SaltedHasher, WorktreeState,
};

use crate::ast::AstAnalyzer;
use crate::error::{CoreError, Result};

/// Discovered repository roots and stable canonical repository identifier.
#[derive(Debug, Clone)]
pub struct RepoContext {
    /// Root directory of the main worktree (or common dir parent for bare repos).
    pub main_root: PathBuf,
    /// Root directory of the specific worktree from which discovery started, if any.
    pub active_worktree_root: Option<PathBuf>,
    /// Canonical repository identifier hashed via [`SaltedHasher::hash_repo`].
    pub repo_identifier: String,
}

/// Discover the Git repository enclosing `path` using pure-Rust `gix::discover`.
pub fn discover_repo_context(path: &Path) -> Result<RepoContext> {
    let repo = gix::discover(path).map_err(|err| CoreError::Git(err.to_string()))?;

    let active_worktree_root = repo
        .workdir()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

    let main_repo = repo
        .main_repo()
        .map_err(|err| CoreError::Git(err.to_string()))?;

    let main_root_raw = main_repo
        .workdir()
        .map(Path::to_path_buf)
        .or_else(|| main_repo.common_dir().parent().map(Path::to_path_buf))
        .ok_or_else(|| CoreError::NotInWorktree(path.to_path_buf()))?;

    let main_root = std::fs::canonicalize(&main_root_raw).unwrap_or(main_root_raw);
    let repo_identifier = resolve_repo_identifier(&main_repo, &main_root);

    Ok(RepoContext {
        main_root,
        active_worktree_root,
        repo_identifier,
    })
}

/// Resolved Git hooks directory for a repository (shared across all linked worktrees).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HooksDirLocation {
    /// Absolute hooks directory where `pre-commit` and friends live.
    pub hooks_dir: PathBuf,
    /// `true` when the directory came from Git config `core.hooksPath`.
    pub from_core_hooks_path: bool,
    /// Root directory of the main worktree (or common dir for bare repositories).
    pub main_root: PathBuf,
}

/// Resolve the Git hooks directory for the repository enclosing `path` in pure Rust (`gix`).
///
/// Honors `core.hooksPath` when configured (relative values are resolved against the main
/// worktree root), otherwise falls back to `<common-dir>/hooks` so that invoking this from any
/// linked worktree targets the single shared hooks directory used by Git.
pub fn resolve_hooks_dir(path: &Path) -> Result<HooksDirLocation> {
    let repo = gix::discover(path).map_err(|err| CoreError::Git(err.to_string()))?;
    let main_repo = repo
        .main_repo()
        .map_err(|err| CoreError::Git(err.to_string()))?;

    let common_dir = main_repo.common_dir().to_path_buf();
    let common_dir = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
    let main_root_raw = main_repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| common_dir.clone());
    let main_root = std::fs::canonicalize(&main_root_raw).unwrap_or(main_root_raw);

    // Read from the discovered repo so worktree-scoped config (`config.worktree`) is honored too.
    let configured = repo
        .config_snapshot()
        .trusted_path("core.hooksPath")
        .map_err(|err| CoreError::Git(format!("invalid core.hooksPath: {err}")))?
        .filter(|p| !p.as_os_str().is_empty());

    let (hooks_dir, from_core_hooks_path) = match configured {
        Some(p) if p.is_absolute() => (p, true),
        Some(p) => (main_root.join(p), true),
        None => (common_dir.join("hooks"), false),
    };

    Ok(HooksDirLocation {
        hooks_dir,
        from_core_hooks_path,
        main_root,
    })
}

/// Determine a canonical repository identifier: prefer the `origin` remote URL so
/// clones across developer machines share the same `repo_hash` when paired with a
/// shared salt, falling back to the canonical common `.git` path for local-only repos.
fn resolve_repo_identifier(repo: &gix::Repository, fallback_root: &Path) -> String {
    if let Ok(remote) = repo.find_remote("origin") {
        if let Some(url) = remote.url(gix::remote::Direction::Fetch) {
            let s = url.to_bstring().to_str_lossy().trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    let common =
        std::fs::canonicalize(repo.common_dir()).unwrap_or_else(|_| fallback_root.to_path_buf());
    common.to_string_lossy().into_owned()
}

/// Scan the main worktree and all linked Git worktrees (`repo.worktrees()`) in pure Rust,
/// computing diff hunks via `similar`, Tier 4 critical asset tags, and optional Tier 3
/// AST symbols.
pub fn scan_all_worktrees(
    main_root: &Path,
    _active_worktree_root: Option<&Path>,
    repo_hash: &str,
    policy: &PolicyConfig,
    hasher: &SaltedHasher,
    ast: &AstAnalyzer,
    enable_ast: bool,
) -> Result<Vec<WorktreeState>> {
    let discovered = gix::discover(main_root).map_err(|err| CoreError::Git(err.to_string()))?;
    let main_repo = discovered
        .main_repo()
        .map_err(|err| CoreError::Git(err.to_string()))?;

    let main_head_id = main_repo.head_id().ok().map(|id| id.detach());
    let developer_id = resolve_developer_id(&main_repo);
    let agent_id = resolve_agent_id();

    let mut visited_roots: HashSet<PathBuf> = HashSet::new();
    let mut states = Vec::new();

    // 1. Main worktree (skip if bare repository).
    if let Some(workdir) = main_repo.workdir() {
        let canonical = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        if visited_roots.insert(canonical.clone()) {
            let wt_state = scan_single_worktree(
                &main_repo,
                "main",
                &canonical,
                main_head_id,
                repo_hash,
                &developer_id,
                agent_id.as_deref(),
                policy,
                hasher,
                ast,
                enable_ast,
            )?;
            states.push(wt_state);
        }
    }

    // 2. All linked worktrees via `repo.worktrees()`.
    let proxies = main_repo
        .worktrees()
        .map_err(|err| CoreError::Git(format!("failed to enumerate linked worktrees: {err}")))?;

    for proxy in proxies {
        let Ok(wt_id_bstr) = proxy.id() else {
            debug!("skipping linked worktree with invalid id");
            continue;
        };
        let wt_id = wt_id_bstr.to_str_lossy().into_owned();
        let wt_repo = match proxy.into_repo() {
            Ok(r) => r,
            Err(err) => {
                debug!(worktree = %wt_id, error = %err, "skipping inaccessible linked worktree");
                continue;
            }
        };
        let Some(workdir) = wt_repo.workdir() else {
            continue;
        };
        let canonical = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        if !visited_roots.insert(canonical.clone()) {
            continue;
        }

        let wt_state = scan_single_worktree(
            &wt_repo,
            &wt_id,
            &canonical,
            main_head_id,
            repo_hash,
            &developer_id,
            agent_id.as_deref(),
            policy,
            hasher,
            ast,
            enable_ast,
        )?;
        states.push(wt_state);
    }

    Ok(states)
}

#[allow(clippy::too_many_arguments)]
fn scan_single_worktree(
    repo: &gix::Repository,
    worktree_id: &str,
    worktree_root: &Path,
    main_head_id: Option<gix::ObjectId>,
    repo_hash: &str,
    developer_id: &str,
    agent_id: Option<&str>,
    policy: &PolicyConfig,
    hasher: &SaltedHasher,
    ast: &AstAnalyzer,
    enable_ast: bool,
) -> Result<WorktreeState> {
    let updated_at_ms = now_unix_ms();

    let head_id = repo.head_id().ok().map(|id| id.detach());
    let local_branch = repo
        .head_name()
        .ok()
        .flatten()
        .map(|name| name.shorten().to_str_lossy().into_owned())
        .or_else(|| {
            head_id.map(|id| {
                let s = id.to_string();
                format!("detached@{}", &s[..s.len().min(8)])
            })
        })
        .unwrap_or_else(|| "unborn".to_string());

    // Compute comparison base: merge-base with main HEAD when on a diverged branch,
    // otherwise this worktree's own HEAD.
    let base_commit_id = match (head_id, main_head_id) {
        (Some(wt_head), Some(main_head)) if wt_head != main_head => repo
            .merge_base(wt_head, main_head)
            .ok()
            .flatten()
            .map(|id| id.detach())
            .or(Some(wt_head)),
        (Some(wt_head), _) => Some(wt_head),
        (None, _) => None,
    };

    let base_commit_hash = base_commit_id.map(|id| id.to_string()).unwrap_or_default();

    let base_tree = base_commit_id
        .and_then(|id| repo.find_commit(id).ok())
        .and_then(|commit| commit.tree().ok());

    let candidate_changes = collect_status_candidates(repo, base_tree.as_ref().map(|t| t.id))?;

    let mut changes = Vec::new();
    let max_tracked = policy.resources.max_tracked_files;
    let max_size = policy.resources.max_file_size_bytes;

    for (rel_path, raw_kind) in candidate_changes {
        if changes.len() >= max_tracked {
            debug!(
                worktree = %worktree_id,
                max_tracked,
                "reached max_tracked_files budget; truncating remaining files"
            );
            break;
        }

        if policy.is_ignored(&rel_path) {
            continue;
        }

        let disk_path = worktree_root.join(&rel_path);
        let base_bytes = base_tree
            .as_ref()
            .and_then(|tree| read_blob_from_tree(tree, &rel_path));
        let disk_bytes = read_disk_file_bounded(&disk_path, max_size);
        let exists_on_disk = disk_path.is_file();

        // Reconcile effective change kind against (base_tree, disk).
        let effective_kind = match (base_bytes.is_some(), exists_on_disk) {
            (false, false) => {
                // Only keep if explicitly flagged as rename source; otherwise transient/reverted.
                if raw_kind == ChangeKind::Renamed {
                    ChangeKind::Renamed
                } else {
                    continue;
                }
            }
            (false, true) => {
                if raw_kind == ChangeKind::Renamed {
                    ChangeKind::Renamed
                } else {
                    ChangeKind::Added
                }
            }
            (true, false) => {
                if raw_kind == ChangeKind::Renamed {
                    ChangeKind::Renamed
                } else {
                    ChangeKind::Deleted
                }
            }
            (true, true) => {
                // If content matches base blob identically, no effective change against base.
                if let (Some(base_b), Some(disk_b)) = (base_bytes.as_deref(), disk_bytes.as_deref())
                {
                    if base_b == disk_b && raw_kind != ChangeKind::Renamed {
                        continue;
                    }
                }
                if raw_kind == ChangeKind::Renamed {
                    ChangeKind::Renamed
                } else {
                    ChangeKind::Modified
                }
            }
        };

        let base_text = base_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok());
        let current_text = disk_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok());

        let hunks = match (effective_kind, base_text, current_text) {
            (ChangeKind::Added, _, Some(curr)) => {
                let lines = count_lines(curr).max(1);
                vec![LineRange::new(1, lines)]
            }
            (ChangeKind::Deleted, Some(base), _) => {
                let lines = count_lines(base).max(1);
                vec![LineRange::new(1, lines)]
            }
            (_, Some(base), Some(curr)) => compute_line_hunks(base, curr),
            (_, None, Some(curr)) => {
                let lines = count_lines(curr).max(1);
                vec![LineRange::new(1, lines)]
            }
            (_, Some(base), None) => {
                let lines = count_lines(base).max(1);
                vec![LineRange::new(1, lines)]
            }
            _ => Vec::new(),
        };

        // Compute current-file hunks for AST symbol range intersection when current text exists.
        let ast_hunks = match (effective_kind, base_text, current_text) {
            (ChangeKind::Modified | ChangeKind::Renamed, Some(base), Some(curr)) => {
                compute_new_file_hunks(base, curr)
            }
            _ => hunks.clone(),
        };

        let symbols = if enable_ast {
            match (effective_kind, base_text, current_text) {
                (ChangeKind::Deleted, Some(base), _) => {
                    // Deleted file: extract all definitions from base so callers in peer worktrees collide!
                    ast.extract_symbols(&rel_path, base, None, &[], &policy.ast, hasher)
                }
                (_, base_opt, Some(curr)) => {
                    ast.extract_symbols(&rel_path, curr, base_opt, &ast_hunks, &policy.ast, hasher)
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let critical_rule = policy.matches_critical_asset(&rel_path);
        let path_hash = hasher.hash_path(&rel_path);

        changes.push(FileChange {
            path_hash,
            local_path: Some(rel_path),
            kind: effective_kind,
            hunks,
            symbols,
            is_critical_asset: critical_rule.is_some(),
            critical_rule_id: critical_rule.map(|r| r.id),
            modified_at_ms: updated_at_ms,
        });
    }

    Ok(WorktreeState {
        worktree_id: worktree_id.to_string(),
        repo_hash: repo_hash.to_string(),
        branch_hash: hasher.hash_branch(&local_branch),
        local_branch: Some(local_branch),
        local_root: Some(worktree_root.to_string_lossy().into_owned()),
        developer_id: developer_id.to_string(),
        agent_id: agent_id.map(str::to_string),
        base_commit_hash,
        changes,
        updated_at_ms,
        lease_ttl_secs: policy.hub.lease_ttl_secs,
    })
}

/// Collect modified, added, deleted, renamed, and untracked (`.gitignore`-filtered)
/// candidate paths using pure-Rust `gix::Repository::status()`.
fn collect_status_candidates(
    repo: &gix::Repository,
    base_tree_id: Option<gix::ObjectId>,
) -> Result<BTreeMap<String, ChangeKind>> {
    let mut platform = repo
        .status(gix::progress::Discard)
        .map_err(|err| CoreError::Git(format!("failed to initialize gix status: {err}")))?
        .untracked_files(gix::status::UntrackedFiles::Files);

    if let Some(tree_id) = base_tree_id {
        platform = platform.head_tree(tree_id);
    }

    let iter = platform
        .into_iter(Vec::<gix::bstr::BString>::new())
        .map_err(|err| CoreError::Git(format!("failed to run gix status iterator: {err}")))?;

    let mut out: BTreeMap<String, ChangeKind> = BTreeMap::new();

    for item in iter {
        let item = match item {
            Ok(i) => i,
            Err(err) => {
                debug!(error = %err, "ignoring transient gix status entry error");
                continue;
            }
        };

        match item {
            gix::status::Item::IndexWorktree(iw) => match iw {
                gix::status::index_worktree::Item::Modification {
                    rela_path, status, ..
                } => {
                    let path = normalize_rel_path(&rela_path.to_str_lossy());
                    let kind = match status {
                        gix::status::plumbing::index_as_worktree::EntryStatus::Change(
                            gix::status::plumbing::index_as_worktree::Change::Removed,
                        ) => ChangeKind::Deleted,
                        _ => ChangeKind::Modified,
                    };
                    merge_candidate(&mut out, path, kind);
                }
                gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                    if matches!(entry.status, gix::dir::entry::Status::Untracked)
                        && !matches!(entry.disk_kind, Some(gix::dir::entry::Kind::Directory))
                    {
                        let path = normalize_rel_path(&entry.rela_path.to_str_lossy());
                        merge_candidate(&mut out, path, ChangeKind::Added);
                    }
                }
                gix::status::index_worktree::Item::Rewrite {
                    source,
                    dirwalk_entry,
                    ..
                } => {
                    let src_path = normalize_rel_path(&source.rela_path().to_str_lossy());
                    let dst_path = normalize_rel_path(&dirwalk_entry.rela_path.to_str_lossy());
                    merge_candidate(&mut out, src_path, ChangeKind::Renamed);
                    merge_candidate(&mut out, dst_path, ChangeKind::Renamed);
                }
            },
            gix::status::Item::TreeIndex(change) => match change {
                gix::diff::index::Change::Addition { location, .. } => {
                    let path = normalize_rel_path(&location.to_str_lossy());
                    merge_candidate(&mut out, path, ChangeKind::Added);
                }
                gix::diff::index::Change::Deletion { location, .. } => {
                    let path = normalize_rel_path(&location.to_str_lossy());
                    merge_candidate(&mut out, path, ChangeKind::Deleted);
                }
                gix::diff::index::Change::Modification { location, .. } => {
                    let path = normalize_rel_path(&location.to_str_lossy());
                    merge_candidate(&mut out, path, ChangeKind::Modified);
                }
                gix::diff::index::Change::Rewrite {
                    source_location,
                    location,
                    ..
                } => {
                    let src_path = normalize_rel_path(&source_location.to_str_lossy());
                    let dst_path = normalize_rel_path(&location.to_str_lossy());
                    merge_candidate(&mut out, src_path, ChangeKind::Renamed);
                    merge_candidate(&mut out, dst_path, ChangeKind::Renamed);
                }
            },
        }
    }

    Ok(out)
}

fn merge_candidate(map: &mut BTreeMap<String, ChangeKind>, path: String, kind: ChangeKind) {
    if path.is_empty() {
        return;
    }
    map.entry(path)
        .and_modify(|existing| {
            if kind == ChangeKind::Renamed {
                *existing = ChangeKind::Renamed;
            }
        })
        .or_insert(kind);
}

fn read_blob_from_tree(tree: &gix::Tree<'_>, rel_path: &str) -> Option<Vec<u8>> {
    let entry = tree.lookup_entry_by_path(rel_path).ok()??;
    let obj = entry.object().ok()?;
    if obj.kind == gix::object::Kind::Blob {
        Some(obj.into_blob().detach().data)
    } else {
        None
    }
}

fn read_disk_file_bounded(path: &Path, max_size: u64) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_size {
        return None;
    }
    std::fs::read(path).ok()
}

fn normalize_line_endings(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Compute 1-indexed line-range hunks in **base-file coordinates** using `similar`,
/// so two worktrees editing the same region of a common merge-base overlap accurately
/// even when earlier lines were inserted or deleted.
pub fn compute_line_hunks(base: &str, current: &str) -> Vec<LineRange> {
    let base_norm = normalize_line_endings(base);
    let current_norm = normalize_line_endings(current);
    let diff = TextDiff::from_lines(base_norm.as_ref(), current_norm.as_ref());
    let base_line_count = count_lines(base_norm.as_ref()).max(1);
    let mut ranges = Vec::new();

    for group in diff.grouped_ops(0) {
        let mut min_line: Option<u32> = None;
        let mut max_line: Option<u32> = None;

        for op in group {
            let (start, end) = match op {
                DiffOp::Equal { .. } => continue,
                DiffOp::Delete {
                    old_index, old_len, ..
                }
                | DiffOp::Replace {
                    old_index, old_len, ..
                } => {
                    let s = (old_index as u32) + 1;
                    let e = (old_index + old_len).max(old_index + 1) as u32;
                    (s, e)
                }
                DiffOp::Insert { old_index, .. } => {
                    let anchor = ((old_index as u32) + 1).min(base_line_count);
                    (anchor, anchor)
                }
            };
            min_line = Some(min_line.map_or(start, |m| m.min(start)));
            max_line = Some(max_line.map_or(end, |m| m.max(end)));
        }

        if let (Some(s), Some(e)) = (min_line, max_line) {
            let range = LineRange::new(s, e);
            if !ranges.contains(&range) {
                ranges.push(range);
            }
        }
    }

    ranges
}

/// Compute 1-indexed line-range hunks in **current-file coordinates** so Tree-sitter
/// AST node line ranges (parsed from `current`) match modified regions accurately.
fn compute_new_file_hunks(base: &str, current: &str) -> Vec<LineRange> {
    let base_norm = normalize_line_endings(base);
    let current_norm = normalize_line_endings(current);
    let diff = TextDiff::from_lines(base_norm.as_ref(), current_norm.as_ref());
    let curr_line_count = count_lines(current_norm.as_ref()).max(1);
    let mut ranges = Vec::new();

    for group in diff.grouped_ops(0) {
        let mut min_line: Option<u32> = None;
        let mut max_line: Option<u32> = None;

        for op in group {
            let (start, end) = match op {
                DiffOp::Equal { .. } => continue,
                DiffOp::Insert {
                    new_index, new_len, ..
                }
                | DiffOp::Replace {
                    new_index, new_len, ..
                } => {
                    let s = (new_index as u32) + 1;
                    let e = (new_index + new_len).max(new_index + 1) as u32;
                    (s, e)
                }
                DiffOp::Delete { new_index, .. } => {
                    let anchor = ((new_index as u32) + 1).min(curr_line_count);
                    (anchor, anchor)
                }
            };
            min_line = Some(min_line.map_or(start, |m| m.min(start)));
            max_line = Some(max_line.map_or(end, |m| m.max(end)));
        }

        if let (Some(s), Some(e)) = (min_line, max_line) {
            let range = LineRange::new(s, e);
            if !ranges.contains(&range) {
                ranges.push(range);
            }
        }
    }

    ranges
}

fn count_lines(text: &str) -> u32 {
    text.lines().count() as u32
}

fn resolve_developer_id(repo: &gix::Repository) -> String {
    if let Ok(env_dev) = std::env::var("WT_RADAR_DEVELOPER_ID") {
        let trimmed = env_dev.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(Ok(committer)) = repo.committer() {
        let email = committer.email.to_str_lossy().trim().to_string();
        if !email.is_empty() {
            return email;
        }
        let name = committer.name.to_str_lossy().trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "local-dev".to_string())
}

fn resolve_agent_id() -> Option<String> {
    std::env::var("WT_RADAR_AGENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_line_hunks_aligns_edits_in_base_coordinates() {
        let base = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";
        let wt_a = "l1\nextra_a\nextra_b\nl2\nl3\nl4\nl5\nl6\nl7_edited\nl8\nl9\nl10\n";
        let wt_b = "l1\nl2\nl3\nl4\nl5\nl6\nl7_also_edited\nl8\nl9\nl10\n";

        let hunks_a = compute_line_hunks(base, wt_a);
        let hunks_b = compute_line_hunks(base, wt_b);

        // Even though wt_a inserted 2 lines at the top, its edit to original line 7
        // still maps to base line 7 and intersects wt_b's hunk!
        assert!(hunks_a
            .iter()
            .any(|a| hunks_b.iter().any(|b| a.overlaps(b))));
    }

    #[test]
    fn compute_line_hunks_ignores_crlf_vs_lf_differences() {
        let base_lf = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";
        let wt_a_crlf = "l1\r\nl2_edited\r\nl3\r\nl4\r\nl5\r\nl6\r\nl7\r\nl8\r\nl9\r\nl10\r\n";
        let wt_b_crlf = "l1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\nl7\r\nl8\r\nl9_edited\r\nl10\r\n";

        let hunks_a = compute_line_hunks(base_lf, wt_a_crlf);
        let hunks_b = compute_line_hunks(base_lf, wt_b_crlf);

        assert_eq!(hunks_a, vec![LineRange::new(2, 2)]);
        assert_eq!(hunks_b, vec![LineRange::new(9, 9)]);
        assert!(!hunks_a
            .iter()
            .any(|a| hunks_b.iter().any(|b| a.overlaps(b))));
    }
}
