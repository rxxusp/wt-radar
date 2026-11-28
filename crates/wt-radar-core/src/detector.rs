//! Four-tier collision detection engine implementing [`wt_radar_proto::CollisionDetector`].
//!
//! - **Tier 1 (Path Collision)**: Same file (`path_hash`) mutated/added/deleted/renamed in two worktrees.
//! - **Tier 2 (Hunk Overlap)**: Exact or proximity-based line-range overlap against merge-base.
//! - **Tier 3 (AST Semantic Collision)**:
//!   - Same-file overlapping symbol definitions or signature edits (`symbol_hash` match or range overlap).
//!   - Cross-file semantic collisions where one worktree modifies a definition/export/signature
//!     and another worktree actively calls, references, or imports that symbol.
//! - **Tier 4 (Critical Asset Guard)**: Built-in and custom protected globs (lockfiles,
//!   database migrations, IaC manifests, wire schemas) escalating severity to `Block`.

use std::collections::{BTreeSet, HashMap, HashSet};

use wt_radar_proto::{
    now_unix_ms, CollisionDetector, CollisionEvent, CollisionTier, FileChange, HashedSymbol,
    LineRange, PolicyConfig, SymbolKind, WorktreeState,
};

/// 4-Level Collision Engine implementing [`CollisionDetector`].
#[derive(Debug, Default, Clone)]
pub struct FourTierDetector;

impl FourTierDetector {
    pub fn new() -> Self {
        Self
    }
}

impl CollisionDetector for FourTierDetector {
    fn detect(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent> {
        let detected_at_ms = now_unix_ms();
        let mut events = Vec::new();

        for peer in peers {
            if peer.worktree_id == local.worktree_id || peer.repo_hash != local.repo_hash {
                continue;
            }

            let peer_by_path: HashMap<&str, &FileChange> = peer
                .changes
                .iter()
                .map(|c| (c.path_hash.as_str(), c))
                .collect();

            // 1. Same-file evaluation (Tier 1, Tier 2, Tier 3 same-file, Tier 4 critical asset).
            for local_change in &local.changes {
                if let Some(peer_change) = peer_by_path.get(local_change.path_hash.as_str()) {
                    events.push(evaluate_same_file(
                        local,
                        peer,
                        local_change,
                        peer_change,
                        policy,
                        detected_at_ms,
                    ));
                }
            }

            // 2. Cross-file Tier 3 AST Semantic evaluation (definition modified in one file <->
            //    call/reference/import in a different file).
            if policy.ast.enabled {
                detect_cross_file_ast(local, peer, policy, detected_at_ms, &mut events);
            }
        }

        // Order deterministically: highest severity first, then highest tier, then path/worktree.
        events.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| b.tier.cmp(&a.tier))
                .then_with(|| a.path_hash.cmp(&b.path_hash))
                .then_with(|| a.remote_worktree_id.cmp(&b.remote_worktree_id))
                .then_with(|| a.event_id.cmp(&b.event_id))
        });

        events
    }
}

fn evaluate_same_file(
    local: &WorktreeState,
    peer: &WorktreeState,
    local_change: &FileChange,
    peer_change: &FileChange,
    policy: &PolicyConfig,
    detected_at_ms: u64,
) -> CollisionEvent {
    let local_path = local_change
        .local_path
        .clone()
        .or_else(|| peer_change.local_path.clone());
    let display_path = local_path
        .as_deref()
        .unwrap_or(&local_change.path_hash[..local_change.path_hash.len().min(12)]);

    // Tier 2: Check hunk overlap & proximity.
    let overlapping_ranges = collect_overlapping_ranges(
        &local_change.hunks,
        &peer_change.hunks,
        policy.severity.hunk_proximity_lines,
    );

    // Tier 3 (same-file): Check overlapping non-Import symbols or hunks touching peer definitions.
    let (overlapping_symbol_hashes, symbol_names) = if policy.ast.enabled {
        collect_same_file_symbol_overlaps(local_change, peer_change)
    } else {
        (Vec::new(), Vec::new())
    };

    // Tier 4: Check critical asset rules (from pre-tagged FileChange or live policy glob match).
    let matched_rule = local_path
        .as_deref()
        .and_then(|p| policy.matches_critical_asset(p));
    let is_critical =
        local_change.is_critical_asset || peer_change.is_critical_asset || matched_rule.is_some();
    let rule_id = matched_rule
        .as_ref()
        .map(|r| r.id.clone())
        .or_else(|| local_change.critical_rule_id.clone())
        .or_else(|| peer_change.critical_rule_id.clone());

    let (tier, severity, summary) = if is_critical {
        let sev = matched_rule
            .as_ref()
            .map(|r| r.severity)
            .unwrap_or_else(|| policy.severity_for_tier(CollisionTier::Tier4CriticalAsset));
        let rule_desc = rule_id.as_deref().unwrap_or("critical-asset");
        (
            CollisionTier::Tier4CriticalAsset,
            sev,
            format!(
                "Critical asset collision ({rule_desc}) on {display_path} between '{}' and '{}'",
                local.worktree_id, peer.worktree_id
            ),
        )
    } else if !overlapping_symbol_hashes.is_empty() {
        let sev = policy.severity_for_tier(CollisionTier::Tier3AstSemantic);
        let sym_desc = if symbol_names.is_empty() {
            format!("{} symbol(s)", overlapping_symbol_hashes.len())
        } else {
            symbol_names.join(", ")
        };
        (
            CollisionTier::Tier3AstSemantic,
            sev,
            format!(
                "AST semantic collision on {display_path} ({sym_desc}) between '{}' and '{}'",
                local.worktree_id, peer.worktree_id
            ),
        )
    } else if !overlapping_ranges.is_empty() {
        let sev = policy.severity_for_tier(CollisionTier::Tier2Hunk);
        let range_desc = format_ranges(&overlapping_ranges);
        (
            CollisionTier::Tier2Hunk,
            sev,
            format!(
                "Overlapping line hunks on {display_path} ({range_desc}) between '{}' and '{}'",
                local.worktree_id, peer.worktree_id
            ),
        )
    } else {
        let sev = policy.severity_for_tier(CollisionTier::Tier1Path);
        (
            CollisionTier::Tier1Path,
            sev,
            format!(
                "Concurrent edits to {display_path} ({} vs {}) between '{}' and '{}'",
                local_change.kind, peer_change.kind, local.worktree_id, peer.worktree_id
            ),
        )
    };

    let event_id = compute_event_id(
        &local.repo_hash,
        &local.worktree_id,
        &peer.worktree_id,
        &local_change.path_hash,
        tier,
    );

    CollisionEvent {
        event_id,
        repo_hash: local.repo_hash.clone(),
        path_hash: local_change.path_hash.clone(),
        local_path,
        tier,
        severity,
        local_worktree_id: local.worktree_id.clone(),
        remote_worktree_id: peer.worktree_id.clone(),
        remote_developer_id: peer.developer_id.clone(),
        remote_agent_id: peer.agent_id.clone(),
        overlapping_ranges,
        overlapping_symbol_hashes,
        rule_id,
        summary,
        detected_at_ms,
    }
}

fn collect_overlapping_ranges(
    local_hunks: &[LineRange],
    peer_hunks: &[LineRange],
    proximity_lines: u32,
) -> Vec<LineRange> {
    let mut ranges = Vec::new();
    for a in local_hunks {
        for b in peer_hunks {
            if let Some(inter) = a.intersection(b) {
                if !ranges.contains(&inter) {
                    ranges.push(inter);
                }
            } else if a.overlaps_with_proximity(b, proximity_lines) {
                let merged =
                    LineRange::new(a.start_line.min(b.start_line), a.end_line.max(b.end_line));
                if !ranges.contains(&merged) {
                    ranges.push(merged);
                }
            }
        }
    }
    ranges
}

fn is_definition_symbol(sym: &HashedSymbol) -> bool {
    sym.kind != SymbolKind::Import
}

fn collect_same_file_symbol_overlaps(
    local_change: &FileChange,
    peer_change: &FileChange,
) -> (Vec<String>, Vec<String>) {
    let mut hashes = BTreeSet::new();
    let mut names = BTreeSet::new();

    let peer_defs: HashMap<&str, &HashedSymbol> = peer_change
        .symbols
        .iter()
        .filter(|s| is_definition_symbol(s))
        .map(|s| (s.symbol_hash.as_str(), s))
        .collect();

    for lsym in local_change
        .symbols
        .iter()
        .filter(|s| is_definition_symbol(s))
    {
        if let Some(psym) = peer_defs.get(lsym.symbol_hash.as_str()) {
            hashes.insert(lsym.symbol_hash.clone());
            if let Some(name) = lsym.local_name.as_deref().or(psym.local_name.as_deref()) {
                names.insert(strip_symbol_prefix(name).to_string());
            }
        }
    }

    // Also detect when one worktree's edited hunk falls inside a definition symbol modified by the other.
    for psym in peer_change
        .symbols
        .iter()
        .filter(|s| is_definition_symbol(s))
    {
        if local_change.hunks.iter().any(|h| h.overlaps(&psym.range)) {
            hashes.insert(psym.symbol_hash.clone());
            if let Some(name) = psym.local_name.as_deref() {
                names.insert(strip_symbol_prefix(name).to_string());
            }
        }
    }
    for lsym in local_change
        .symbols
        .iter()
        .filter(|s| is_definition_symbol(s))
    {
        if peer_change.hunks.iter().any(|h| h.overlaps(&lsym.range)) {
            hashes.insert(lsym.symbol_hash.clone());
            if let Some(name) = lsym.local_name.as_deref() {
                names.insert(strip_symbol_prefix(name).to_string());
            }
        }
    }

    (hashes.into_iter().collect(), names.into_iter().collect())
}

#[derive(Default)]
struct CrossFileMatch<'a> {
    peer_local_path: Option<&'a str>,
    symbol_hashes: BTreeSet<String>,
    symbol_names: BTreeSet<String>,
    ranges: Vec<LineRange>,
}

fn detect_cross_file_ast(
    local: &WorktreeState,
    peer: &WorktreeState,
    policy: &PolicyConfig,
    detected_at_ms: u64,
    events: &mut Vec<CollisionEvent>,
) {
    // Map symbol_hash -> peer files defining it, and symbol_hash -> peer files referencing it.
    let mut peer_defs: HashMap<&str, Vec<(&FileChange, &HashedSymbol)>> = HashMap::new();
    let mut peer_refs: HashMap<&str, Vec<(&FileChange, &HashedSymbol)>> = HashMap::new();

    for pchange in &peer.changes {
        for psym in &pchange.symbols {
            if is_definition_symbol(psym) {
                peer_defs
                    .entry(psym.symbol_hash.as_str())
                    .or_default()
                    .push((pchange, psym));
            } else {
                peer_refs
                    .entry(psym.symbol_hash.as_str())
                    .or_default()
                    .push((pchange, psym));
            }
        }
    }

    let severity = policy.severity_for_tier(CollisionTier::Tier3AstSemantic);
    let mut emitted_pairs: HashSet<(String, String)> = HashSet::new();

    for lchange in &local.changes {
        // Group matched symbols per distinct peer file path_hash.
        let mut matches_by_peer_file: HashMap<&str, CrossFileMatch<'_>> = HashMap::new();

        for lsym in &lchange.symbols {
            if is_definition_symbol(lsym) {
                // Case A: local modifies definition -> peer references/calls/imports it in another file.
                if let Some(targets) = peer_refs.get(lsym.symbol_hash.as_str()) {
                    for &(pchange, psym) in targets {
                        if pchange.path_hash == lchange.path_hash {
                            continue;
                        }
                        let entry = matches_by_peer_file
                            .entry(pchange.path_hash.as_str())
                            .or_insert_with(|| CrossFileMatch {
                                peer_local_path: pchange.local_path.as_deref(),
                                ..CrossFileMatch::default()
                            });
                        entry.symbol_hashes.insert(lsym.symbol_hash.clone());
                        if let Some(name) =
                            lsym.local_name.as_deref().or(psym.local_name.as_deref())
                        {
                            entry
                                .symbol_names
                                .insert(strip_symbol_prefix(name).to_string());
                        }
                        if !entry.ranges.contains(&lsym.range) {
                            entry.ranges.push(lsym.range);
                        }
                    }
                }
            } else {
                // Case B: local references/calls/imports symbol -> peer modifies its definition in another file.
                if let Some(targets) = peer_defs.get(lsym.symbol_hash.as_str()) {
                    for &(pchange, psym) in targets {
                        if pchange.path_hash == lchange.path_hash {
                            continue;
                        }
                        let entry = matches_by_peer_file
                            .entry(pchange.path_hash.as_str())
                            .or_insert_with(|| CrossFileMatch {
                                peer_local_path: pchange.local_path.as_deref(),
                                ..CrossFileMatch::default()
                            });
                        entry.symbol_hashes.insert(lsym.symbol_hash.clone());
                        if let Some(name) =
                            psym.local_name.as_deref().or(lsym.local_name.as_deref())
                        {
                            entry
                                .symbol_names
                                .insert(strip_symbol_prefix(name).to_string());
                        }
                        if !entry.ranges.contains(&lsym.range) {
                            entry.ranges.push(lsym.range);
                        }
                    }
                }
            }
        }

        for (peer_path_hash, matched) in matches_by_peer_file {
            let pair_key = (lchange.path_hash.clone(), peer_path_hash.to_string());
            if !emitted_pairs.insert(pair_key) {
                continue;
            }

            let local_disp = lchange
                .local_path
                .as_deref()
                .unwrap_or(&lchange.path_hash[..lchange.path_hash.len().min(12)]);
            let peer_disp = matched
                .peer_local_path
                .unwrap_or(&peer_path_hash[..peer_path_hash.len().min(12)]);
            let sym_desc = if matched.symbol_names.is_empty() {
                format!("{} symbol(s)", matched.symbol_hashes.len())
            } else {
                matched
                    .symbol_names
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let composite_key = format!("{}:{}", lchange.path_hash, peer_path_hash);
            let event_id = compute_event_id(
                &local.repo_hash,
                &local.worktree_id,
                &peer.worktree_id,
                &composite_key,
                CollisionTier::Tier3AstSemantic,
            );

            events.push(CollisionEvent {
                event_id,
                repo_hash: local.repo_hash.clone(),
                path_hash: lchange.path_hash.clone(),
                local_path: lchange.local_path.clone(),
                tier: CollisionTier::Tier3AstSemantic,
                severity,
                local_worktree_id: local.worktree_id.clone(),
                remote_worktree_id: peer.worktree_id.clone(),
                remote_developer_id: peer.developer_id.clone(),
                remote_agent_id: peer.agent_id.clone(),
                overlapping_ranges: matched.ranges,
                overlapping_symbol_hashes: matched.symbol_hashes.into_iter().collect(),
                rule_id: None,
                summary: format!(
                    "Cross-file AST collision on symbol(s) [{sym_desc}] between {local_disp} ('{}') and {peer_disp} ('{}')",
                    local.worktree_id, peer.worktree_id
                ),
                detected_at_ms,
            });
        }
    }
}

fn strip_symbol_prefix(name: &str) -> &str {
    name.strip_prefix("def:")
        .or_else(|| name.strip_prefix("ref:"))
        .unwrap_or(name)
}

fn format_ranges(ranges: &[LineRange]) -> String {
    ranges
        .iter()
        .map(|r| {
            if r.start_line == r.end_line {
                format!("L{}", r.start_line)
            } else {
                format!("L{}-L{}", r.start_line, r.end_line)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn compute_event_id(
    repo_hash: &str,
    local_wt: &str,
    peer_wt: &str,
    path_key: &str,
    tier: CollisionTier,
) -> String {
    let mut h = blake3::Hasher::new();
    h.update(repo_hash.as_bytes());
    h.update(b"\0");
    h.update(local_wt.as_bytes());
    h.update(b"\0");
    h.update(peer_wt.as_bytes());
    h.update(b"\0");
    h.update(path_key.as_bytes());
    h.update(b"\0");
    h.update(tier.to_string().as_bytes());
    let hex = h.finalize().to_hex();
    hex[..24].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::AstAnalyzer;
    use wt_radar_proto::{ChangeKind, SaltedHasher, Severity};

    fn mk_wt(id: &str, repo_hash: &str, changes: Vec<FileChange>) -> WorktreeState {
        WorktreeState {
            worktree_id: id.into(),
            repo_hash: repo_hash.into(),
            branch_hash: "bh".into(),
            local_branch: Some(id.into()),
            local_root: None,
            developer_id: "dev".into(),
            agent_id: None,
            base_commit_hash: "base".into(),
            changes,
            updated_at_ms: 1_000,
            lease_ttl_secs: 60,
        }
    }

    #[test]
    fn detects_tier1_tier2_tier3_and_tier4_with_exact_severity() {
        let detector = FourTierDetector::new();
        let policy = PolicyConfig::default();
        let hasher = SaltedHasher::from_salt("detector-test");
        let analyzer = AstAnalyzer::new();
        let repo_hash = hasher.hash_repo("repo-1");

        // Tier 1 only: non-overlapping lines in README.md
        let t1_local = FileChange {
            path_hash: hasher.hash_path("README.md"),
            local_path: Some("README.md".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 3)],
            symbols: vec![],
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };
        let t1_peer = FileChange {
            hunks: vec![LineRange::new(100, 105)],
            ..t1_local.clone()
        };

        // Tier 2: overlapping lines in notes.txt
        let t2_local = FileChange {
            path_hash: hasher.hash_path("notes.txt"),
            local_path: Some("notes.txt".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(10, 20)],
            symbols: vec![],
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };
        let t2_peer = FileChange {
            hunks: vec![LineRange::new(18, 25)],
            ..t2_local.clone()
        };

        // Tier 3 cross-file: local edits definition `calculate_fee` in src/billing.rs,
        // peer edits callsite in src/checkout.rs.
        let billing_src = "pub fn calculate_fee(cents: u64, currency: &str) -> u64 { cents }";
        let checkout_src = "pub fn run_checkout() -> u64 { calculate_fee(100) }";
        let t3_local = FileChange {
            path_hash: hasher.hash_path("src/billing.rs"),
            local_path: Some("src/billing.rs".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 1)],
            symbols: analyzer.extract_symbols(
                "src/billing.rs",
                billing_src,
                None,
                &[LineRange::new(1, 1)],
                &policy.ast,
                &hasher,
            ),
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };
        let t3_peer = FileChange {
            path_hash: hasher.hash_path("src/checkout.rs"),
            local_path: Some("src/checkout.rs".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 1)],
            symbols: analyzer.extract_symbols(
                "src/checkout.rs",
                checkout_src,
                None,
                &[LineRange::new(1, 1)],
                &policy.ast,
                &hasher,
            ),
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };

        // Tier 4: critical asset Cargo.lock
        let t4_local = FileChange {
            path_hash: hasher.hash_path("Cargo.lock"),
            local_path: Some("Cargo.lock".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 5)],
            symbols: vec![],
            is_critical_asset: true,
            critical_rule_id: Some("builtin:lockfile:cargo".into()),
            modified_at_ms: 1_000,
        };

        let local = mk_wt(
            "wt-a",
            &repo_hash,
            vec![t1_local, t2_local, t3_local, t4_local.clone()],
        );
        let peer = mk_wt(
            "wt-b",
            &repo_hash,
            vec![t1_peer, t2_peer, t3_peer, t4_local],
        );

        let events = detector.detect(&local, &[peer], &policy);
        assert_eq!(events.len(), 4);

        // Highest severity/tier sorted first: Tier4 Block -> Tier3 Warn -> Tier2 Warn -> Tier1 Info.
        assert_eq!(events[0].tier, CollisionTier::Tier4CriticalAsset);
        assert_eq!(events[0].severity, Severity::Block);
        assert_eq!(events[0].rule_id.as_deref(), Some("builtin:lockfile:cargo"));

        assert!(events
            .iter()
            .any(|e| e.tier == CollisionTier::Tier3AstSemantic && e.severity == Severity::Warn));
        assert!(events.iter().any(|e| e.tier == CollisionTier::Tier2Hunk
            && e.severity == Severity::Warn
            && e.overlapping_ranges == vec![LineRange::new(18, 20)]));
        assert_eq!(events[3].tier, CollisionTier::Tier1Path);
        assert_eq!(events[3].severity, Severity::Info);
    }

    #[test]
    fn two_callers_of_same_function_do_not_false_positive() {
        let detector = FourTierDetector::new();
        let policy = PolicyConfig::default();
        let hasher = SaltedHasher::from_salt("no-fp");
        let analyzer = AstAnalyzer::new();
        let repo_hash = hasher.hash_repo("repo-1");

        let src_a = "pub fn alpha() { shared_helper(); }";
        let src_b = "pub fn beta() { shared_helper(); }";

        let c_a = FileChange {
            path_hash: hasher.hash_path("src/a.rs"),
            local_path: Some("src/a.rs".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 1)],
            symbols: analyzer.extract_symbols(
                "src/a.rs",
                src_a,
                None,
                &[LineRange::new(1, 1)],
                &policy.ast,
                &hasher,
            ),
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };
        let c_b = FileChange {
            path_hash: hasher.hash_path("src/b.rs"),
            local_path: Some("src/b.rs".into()),
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(1, 1)],
            symbols: analyzer.extract_symbols(
                "src/b.rs",
                src_b,
                None,
                &[LineRange::new(1, 1)],
                &policy.ast,
                &hasher,
            ),
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_000,
        };

        let events = detector.detect(
            &mk_wt("wt-a", &repo_hash, vec![c_a]),
            &[mk_wt("wt-b", &repo_hash, vec![c_b])],
            &policy,
        );
        assert!(
            events.is_empty(),
            "two callers must not trigger a semantic collision: {events:?}"
        );
    }
}
