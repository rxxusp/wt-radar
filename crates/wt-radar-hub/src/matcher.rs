//! Hub-side zero-code cross-workstation collision matcher.
//!
//! Operates EXCLUSIVELY on salted BLAKE3 hashes (`repo_hash`, `path_hash`,
//! `symbol_hash`, `signature_hash`), numeric `LineRange`s, and critical asset
//! flags. Plaintext file paths, branch names, and source code are never read,
//! stored, or emitted.

use std::collections::{BTreeSet, HashMap};

use uuid::Uuid;
use wt_radar_proto::{
    now_unix_ms, CollisionEvent, CollisionTier, FileChange, HashedSymbol, LineRange, PolicyConfig,
    Severity, SymbolKind, WorktreeState,
};

/// Hub-side four-tier cross-workstation collision matcher.
#[derive(Debug, Clone)]
pub struct HubCollisionMatcher {
    pub hunk_proximity_lines: u32,
    pub tier1_severity: Severity,
    pub tier2_severity: Severity,
    pub tier3_severity: Severity,
    pub tier4_severity: Severity,
}

impl Default for HubCollisionMatcher {
    fn default() -> Self {
        let policy = PolicyConfig::default();
        Self {
            hunk_proximity_lines: policy.severity.hunk_proximity_lines,
            tier1_severity: policy.severity.tier1_path,
            tier2_severity: policy.severity.tier2_hunk,
            tier3_severity: policy.severity.tier3_ast_semantic,
            tier4_severity: policy.severity.tier4_critical_asset,
        }
    }
}

impl HubCollisionMatcher {
    /// Detect all collisions between `local` and active `peers` in the same repository.
    pub fn detect(&self, local: &WorktreeState, peers: &[WorktreeState]) -> Vec<CollisionEvent> {
        let mut events = Vec::new();
        let now = now_unix_ms();

        for peer in peers {
            if peer.worktree_id == local.worktree_id || peer.repo_hash != local.repo_hash {
                continue;
            }
            self.detect_pair(local, peer, now, &mut events);
        }

        sort_collisions(&mut events);
        events
    }

    /// Detect all active collisions across a cluster snapshot (each unordered pair evaluated once).
    pub fn detect_all(&self, worktrees: &[WorktreeState]) -> Vec<CollisionEvent> {
        let mut events = Vec::new();
        let now = now_unix_ms();

        for i in 0..worktrees.len() {
            for j in (i + 1)..worktrees.len() {
                if worktrees[i].repo_hash == worktrees[j].repo_hash
                    && worktrees[i].worktree_id != worktrees[j].worktree_id
                {
                    self.detect_pair(&worktrees[i], &worktrees[j], now, &mut events);
                }
            }
        }

        sort_collisions(&mut events);
        events
    }

    fn detect_pair(
        &self,
        local: &WorktreeState,
        peer: &WorktreeState,
        detected_at_ms: u64,
        out: &mut Vec<CollisionEvent>,
    ) {
        let peer_by_path: HashMap<&str, &FileChange> = peer
            .changes
            .iter()
            .map(|c| (c.path_hash.as_str(), c))
            .collect();

        // Index peer symbols across all files for cross-file Tier 3 semantic matching.
        // Only definition symbols (`kind != SymbolKind::Import`) are indexed by `signature_hash`,
        // because callers/references emit `SymbolKind::Import` with a shared `hash("ref")` signature.
        let mut peer_by_symbol_hash: HashMap<&str, Vec<(&FileChange, &HashedSymbol)>> =
            HashMap::new();
        let mut peer_by_sig_hash: HashMap<&str, Vec<(&FileChange, &HashedSymbol)>> = HashMap::new();
        for p_change in &peer.changes {
            for p_sym in &p_change.symbols {
                if !p_sym.symbol_hash.is_empty() {
                    peer_by_symbol_hash
                        .entry(p_sym.symbol_hash.as_str())
                        .or_default()
                        .push((p_change, p_sym));
                }
                if is_definition_symbol(p_sym) && !p_sym.signature_hash.is_empty() {
                    peer_by_sig_hash
                        .entry(p_sym.signature_hash.as_str())
                        .or_default()
                        .push((p_change, p_sym));
                }
            }
        }

        let mut matched_same_file_paths = BTreeSet::new();

        for l_change in &local.changes {
            if let Some(&p_change) = peer_by_path.get(l_change.path_hash.as_str()) {
                matched_same_file_paths.insert(l_change.path_hash.as_str());

                let overlapping_ranges = find_overlapping_ranges(
                    &l_change.hunks,
                    &p_change.hunks,
                    self.hunk_proximity_lines,
                );
                let overlapping_symbols =
                    find_overlapping_symbols(&l_change.symbols, &p_change.symbols);
                let is_critical = l_change.is_critical_asset || p_change.is_critical_asset;
                let rule_id = l_change
                    .critical_rule_id
                    .clone()
                    .or_else(|| p_change.critical_rule_id.clone());

                let tier = if is_critical {
                    CollisionTier::Tier4CriticalAsset
                } else if !overlapping_symbols.is_empty() {
                    CollisionTier::Tier3AstSemantic
                } else if !overlapping_ranges.is_empty() {
                    CollisionTier::Tier2Hunk
                } else {
                    CollisionTier::Tier1Path
                };

                let severity = self.severity_for_tier(tier);
                let summary = format_privacy_safe_summary(
                    tier,
                    &l_change.path_hash,
                    &local.worktree_id,
                    &peer.worktree_id,
                    overlapping_ranges.len(),
                    overlapping_symbols.len(),
                    rule_id.as_deref(),
                );

                out.push(CollisionEvent {
                    event_id: Uuid::new_v4().to_string(),
                    repo_hash: local.repo_hash.clone(),
                    path_hash: l_change.path_hash.clone(),
                    local_path: None,
                    tier,
                    severity,
                    local_worktree_id: local.worktree_id.clone(),
                    remote_worktree_id: peer.worktree_id.clone(),
                    remote_developer_id: peer.developer_id.clone(),
                    remote_agent_id: peer.agent_id.clone(),
                    overlapping_ranges,
                    overlapping_symbol_hashes: overlapping_symbols,
                    rule_id,
                    summary,
                    detected_at_ms,
                });
            }
        }

        // Cross-file Tier 3 AST symbol/signature collisions (e.g. interface/signature changed
        // in one file while another worktree references the same symbol/signature hash).
        for l_change in &local.changes {
            if matched_same_file_paths.contains(l_change.path_hash.as_str()) {
                continue;
            }
            let mut cross_file_symbols: BTreeSet<String> = BTreeSet::new();

            for l_sym in &l_change.symbols {
                if !l_sym.symbol_hash.is_empty() {
                    if let Some(matches) = peer_by_symbol_hash.get(l_sym.symbol_hash.as_str()) {
                        for (p_change, p_sym) in matches {
                            // Require at least one side to be a definition (def<->ref or def<->def);
                            // two worktrees merely calling/importing the same symbol is not a conflict.
                            if p_change.path_hash != l_change.path_hash
                                && (is_definition_symbol(l_sym) || is_definition_symbol(p_sym))
                            {
                                cross_file_symbols.insert(l_sym.symbol_hash.clone());
                            }
                        }
                    }
                }
                if is_definition_symbol(l_sym) && !l_sym.signature_hash.is_empty() {
                    if let Some(matches) = peer_by_sig_hash.get(l_sym.signature_hash.as_str()) {
                        for (p_change, p_sym) in matches {
                            if p_change.path_hash != l_change.path_hash
                                && is_definition_symbol(p_sym)
                                && p_sym.kind == l_sym.kind
                            {
                                cross_file_symbols.insert(l_sym.symbol_hash.clone());
                            }
                        }
                    }
                }
            }

            if !cross_file_symbols.is_empty() {
                let symbols_vec: Vec<String> = cross_file_symbols.into_iter().collect();
                let tier = CollisionTier::Tier3AstSemantic;
                let severity = self.severity_for_tier(tier);
                let summary = format_privacy_safe_summary(
                    tier,
                    &l_change.path_hash,
                    &local.worktree_id,
                    &peer.worktree_id,
                    0,
                    symbols_vec.len(),
                    None,
                );
                out.push(CollisionEvent {
                    event_id: Uuid::new_v4().to_string(),
                    repo_hash: local.repo_hash.clone(),
                    path_hash: l_change.path_hash.clone(),
                    local_path: None,
                    tier,
                    severity,
                    local_worktree_id: local.worktree_id.clone(),
                    remote_worktree_id: peer.worktree_id.clone(),
                    remote_developer_id: peer.developer_id.clone(),
                    remote_agent_id: peer.agent_id.clone(),
                    overlapping_ranges: Vec::new(),
                    overlapping_symbol_hashes: symbols_vec,
                    rule_id: None,
                    summary,
                    detected_at_ms,
                });
            }
        }
    }

    fn severity_for_tier(&self, tier: CollisionTier) -> Severity {
        match tier {
            CollisionTier::Tier1Path => self.tier1_severity,
            CollisionTier::Tier2Hunk => self.tier2_severity,
            CollisionTier::Tier3AstSemantic => self.tier3_severity,
            CollisionTier::Tier4CriticalAsset => self.tier4_severity,
        }
    }
}

/// Sanitize a [`WorktreeState`] to guarantee zero-code privacy before persisting or caching.
pub fn sanitize_worktree_state(state: &mut WorktreeState) {
    state.local_branch = None;
    state.local_root = None;
    for change in &mut state.changes {
        change.local_path = None;
        for sym in &mut change.symbols {
            sym.local_name = None;
        }
    }
}

/// Truncate a hex hash to a short privacy-safe prefix for logs/summaries.
pub fn short_hash(hash: &str) -> &str {
    const PREFIX_LEN: usize = 12;
    if hash.len() <= PREFIX_LEN {
        hash
    } else {
        &hash[..PREFIX_LEN]
    }
}

fn find_overlapping_ranges(
    local_hunks: &[LineRange],
    peer_hunks: &[LineRange],
    proximity_lines: u32,
) -> Vec<LineRange> {
    let mut ranges = Vec::new();
    for l in local_hunks {
        for p in peer_hunks {
            if let Some(inter) = l.intersection(p) {
                if !ranges.contains(&inter) {
                    ranges.push(inter);
                }
            } else if l.overlaps_with_proximity(p, proximity_lines) {
                let union_span =
                    LineRange::new(l.start_line.min(p.start_line), l.end_line.max(p.end_line));
                if !ranges.contains(&union_span) {
                    ranges.push(union_span);
                }
            }
        }
    }
    ranges.sort_by_key(|r| (r.start_line, r.end_line));
    ranges
}

fn is_definition_symbol(sym: &HashedSymbol) -> bool {
    sym.kind != SymbolKind::Import
}

fn find_overlapping_symbols(
    local_symbols: &[HashedSymbol],
    peer_symbols: &[HashedSymbol],
) -> Vec<String> {
    let mut matched = BTreeSet::new();
    for l in local_symbols {
        for p in peer_symbols {
            let l_is_def = is_definition_symbol(l);
            let p_is_def = is_definition_symbol(p);

            // Ignore reference-to-reference (`SymbolKind::Import` <-> `SymbolKind::Import`) pairs
            // so callers/imports sharing `signature_hash == hash("ref")` do not trigger false Tier 3 hits.
            if !l_is_def && !p_is_def {
                continue;
            }

            let same_symbol = !l.symbol_hash.is_empty() && l.symbol_hash == p.symbol_hash;
            let both_defs = l_is_def && p_is_def;
            let same_signature = both_defs
                && !l.signature_hash.is_empty()
                && l.signature_hash == p.signature_hash
                && l.kind == p.kind;
            let overlapping_span = both_defs && l.range.overlaps(&p.range) && l.kind == p.kind;

            if same_symbol || same_signature || overlapping_span {
                if !l.symbol_hash.is_empty() {
                    matched.insert(l.symbol_hash.clone());
                } else if !p.symbol_hash.is_empty() {
                    matched.insert(p.symbol_hash.clone());
                }
            }
        }
    }
    matched.into_iter().collect()
}

fn format_privacy_safe_summary(
    tier: CollisionTier,
    path_hash: &str,
    local_wt: &str,
    remote_wt: &str,
    hunk_count: usize,
    symbol_count: usize,
    rule_id: Option<&str>,
) -> String {
    let path_short = short_hash(path_hash);
    match tier {
        CollisionTier::Tier4CriticalAsset => format!(
            "Tier 4 critical asset collision on path#{path_short} between {local_wt} and {remote_wt} (rule={})",
            rule_id.unwrap_or("critical")
        ),
        CollisionTier::Tier3AstSemantic => format!(
            "Tier 3 AST symbol collision on path#{path_short} between {local_wt} and {remote_wt} ({symbol_count} overlapping symbols)"
        ),
        CollisionTier::Tier2Hunk => format!(
            "Tier 2 hunk overlap on path#{path_short} between {local_wt} and {remote_wt} ({hunk_count} overlapping ranges)"
        ),
        CollisionTier::Tier1Path => format!(
            "Tier 1 file collision on path#{path_short} between {local_wt} and {remote_wt}"
        ),
    }
}

fn sort_collisions(events: &mut [CollisionEvent]) {
    events.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.tier.cmp(&a.tier))
            .then_with(|| a.path_hash.cmp(&b.path_hash))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_radar_proto::{ChangeKind, SaltedHasher};

    fn make_worktree(
        repo_hash: &str,
        wt_id: &str,
        dev: &str,
        changes: Vec<FileChange>,
    ) -> WorktreeState {
        WorktreeState {
            worktree_id: wt_id.into(),
            repo_hash: repo_hash.into(),
            branch_hash: "branch-h".into(),
            local_branch: None,
            local_root: None,
            developer_id: dev.into(),
            agent_id: None,
            base_commit_hash: "base-h".into(),
            changes,
            updated_at_ms: now_unix_ms(),
            lease_ttl_secs: 60,
        }
    }

    #[test]
    fn detects_all_four_collision_tiers_without_plaintext() {
        let h = SaltedHasher::from_salt("team-salt");
        let repo = h.hash_repo("git@github.com:acme/app.git");
        let matcher = HubCollisionMatcher::default();

        // Tier 1: same file, non-overlapping far hunks
        let path1 = h.hash_path("src/tier1.rs");
        // Tier 2: overlapping line ranges
        let path2 = h.hash_path("src/tier2.rs");
        // Tier 3: matching AST symbol hash
        let path3 = h.hash_path("src/tier3.rs");
        let sym3 = h.hash_symbol("src/tier3.rs", SymbolKind::Function, "process_order");
        let sig3 = h.hash_signature("fn process_order(id: u64) -> Result<()>");
        // Tier 4: critical asset
        let path4 = h.hash_path("Cargo.lock");

        let wt_a = make_worktree(
            &repo,
            "wt-a",
            "alice",
            vec![
                FileChange {
                    path_hash: path1.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(1, 5)],
                    symbols: vec![],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 1,
                },
                FileChange {
                    path_hash: path2.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(10, 25)],
                    symbols: vec![],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 1,
                },
                FileChange {
                    path_hash: path3.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(100, 120)],
                    symbols: vec![HashedSymbol {
                        symbol_hash: sym3.clone(),
                        kind: SymbolKind::Function,
                        range: LineRange::new(100, 120),
                        signature_hash: sig3.clone(),
                        local_name: None,
                    }],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 1,
                },
                FileChange {
                    path_hash: path4.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(1, 10)],
                    symbols: vec![],
                    is_critical_asset: true,
                    critical_rule_id: Some("builtin:lockfile:cargo".into()),
                    modified_at_ms: 1,
                },
            ],
        );

        let wt_b = make_worktree(
            &repo,
            "wt-b",
            "bob",
            vec![
                FileChange {
                    path_hash: path1.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(50, 60)],
                    symbols: vec![],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 2,
                },
                FileChange {
                    path_hash: path2.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(20, 30)],
                    symbols: vec![],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 2,
                },
                FileChange {
                    path_hash: path3.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(200, 210)],
                    symbols: vec![HashedSymbol {
                        symbol_hash: sym3.clone(),
                        kind: SymbolKind::Function,
                        range: LineRange::new(200, 210),
                        signature_hash: sig3.clone(),
                        local_name: None,
                    }],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: 2,
                },
                FileChange {
                    path_hash: path4.clone(),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(100, 120)],
                    symbols: vec![],
                    is_critical_asset: true,
                    critical_rule_id: Some("builtin:lockfile:cargo".into()),
                    modified_at_ms: 2,
                },
            ],
        );

        let collisions = matcher.detect(&wt_a, &[wt_b]);
        assert_eq!(collisions.len(), 4);

        // Ordered by severity DESC, tier DESC.
        assert_eq!(collisions[0].tier, CollisionTier::Tier4CriticalAsset);
        assert_eq!(collisions[0].severity, Severity::Block);
        assert_eq!(
            collisions[0].rule_id.as_deref(),
            Some("builtin:lockfile:cargo")
        );

        assert_eq!(collisions[1].tier, CollisionTier::Tier3AstSemantic);
        assert_eq!(collisions[1].overlapping_symbol_hashes, vec![sym3]);

        assert_eq!(collisions[2].tier, CollisionTier::Tier2Hunk);
        assert_eq!(
            collisions[2].overlapping_ranges,
            vec![LineRange::new(20, 25)]
        );

        assert_eq!(collisions[3].tier, CollisionTier::Tier1Path);
        assert_eq!(collisions[3].severity, Severity::Info);

        // Zero-code privacy check: none of the summaries contain plaintext filenames.
        for c in &collisions {
            assert!(c.local_path.is_none());
            assert!(!c.summary.contains("Cargo.lock"));
            assert!(!c.summary.contains("tier1.rs"));
            assert!(!c.summary.contains("process_order"));
        }
    }

    #[test]
    fn detects_cross_file_tier3_symbol_reference_collision() {
        let h = SaltedHasher::from_salt("team-salt");
        let repo = h.hash_repo("git@github.com:acme/app.git");
        let shared_sym = h.hash_symbol("src/api.rs", SymbolKind::Function, "Api::charge");

        let wt_a = make_worktree(
            &repo,
            "wt-a",
            "alice",
            vec![FileChange {
                path_hash: h.hash_path("src/api.rs"),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(10, 20)],
                symbols: vec![HashedSymbol {
                    symbol_hash: shared_sym.clone(),
                    kind: SymbolKind::Function,
                    range: LineRange::new(10, 20),
                    signature_hash: h.hash_signature("fn charge(cents: u64)"),
                    local_name: None,
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 1,
            }],
        );

        let wt_b = make_worktree(
            &repo,
            "wt-b",
            "bob",
            vec![FileChange {
                path_hash: h.hash_path("src/checkout.rs"),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(40, 50)],
                symbols: vec![HashedSymbol {
                    symbol_hash: shared_sym.clone(),
                    kind: SymbolKind::Function,
                    range: LineRange::new(40, 50),
                    signature_hash: h.hash_signature("fn charge(cents: u64)"),
                    local_name: None,
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 2,
            }],
        );

        let collisions = HubCollisionMatcher::default().detect(&wt_a, &[wt_b]);
        assert_eq!(collisions.len(), 1);
        assert_eq!(collisions[0].tier, CollisionTier::Tier3AstSemantic);
        assert_eq!(collisions[0].overlapping_symbol_hashes, vec![shared_sym]);
    }

    #[test]
    fn import_callers_with_shared_ref_signature_do_not_false_positive_while_def_vs_caller_matches()
    {
        let h = SaltedHasher::from_salt("team-salt");
        let repo = h.hash_repo("git@github.com:acme/app.git");
        let ref_sig = h.hash_signature("ref");
        let helper_a = h.hash_symbol("*", SymbolKind::Import, "helper_a");
        let helper_b = h.hash_symbol("*", SymbolKind::Import, "helper_b");
        let shared_fn = h.hash_symbol("*", SymbolKind::Import, "charge_card");

        // 1. Cross-file: two Import callers with identical signature_hash ("ref") and
        //    either different OR identical symbol_hash must NOT trigger Tier 3.
        let caller_a = make_worktree(
            &repo,
            "wt-a",
            "alice",
            vec![FileChange {
                path_hash: h.hash_path("src/caller_a.rs"),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(10, 12)],
                symbols: vec![
                    HashedSymbol {
                        symbol_hash: helper_a.clone(),
                        kind: SymbolKind::Import,
                        range: LineRange::new(10, 12),
                        signature_hash: ref_sig.clone(),
                        local_name: None,
                    },
                    HashedSymbol {
                        symbol_hash: shared_fn.clone(),
                        kind: SymbolKind::Import,
                        range: LineRange::new(11, 11),
                        signature_hash: ref_sig.clone(),
                        local_name: None,
                    },
                ],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 1,
            }],
        );
        let caller_b = make_worktree(
            &repo,
            "wt-b",
            "bob",
            vec![FileChange {
                path_hash: h.hash_path("src/caller_b.rs"),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(50, 52)],
                symbols: vec![
                    HashedSymbol {
                        symbol_hash: helper_b.clone(),
                        kind: SymbolKind::Import,
                        range: LineRange::new(50, 52),
                        signature_hash: ref_sig.clone(),
                        local_name: None,
                    },
                    HashedSymbol {
                        symbol_hash: shared_fn.clone(),
                        kind: SymbolKind::Import,
                        range: LineRange::new(51, 51),
                        signature_hash: ref_sig.clone(),
                        local_name: None,
                    },
                ],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 2,
            }],
        );
        assert!(
            HubCollisionMatcher::default()
                .detect(&caller_a, &[caller_b])
                .is_empty(),
            "two Import callers must not produce cross-file Tier 3 collisions"
        );

        // 2. Same-file: two distant Import callers sharing signature_hash ("ref") must stay
        //    Tier 1 (path only), NOT escalate to Tier 3.
        let same_path = h.hash_path("src/shared.rs");
        let same_file_a = make_worktree(
            &repo,
            "wt-a",
            "alice",
            vec![FileChange {
                path_hash: same_path.clone(),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(1, 3)],
                symbols: vec![HashedSymbol {
                    symbol_hash: helper_a,
                    kind: SymbolKind::Import,
                    range: LineRange::new(1, 3),
                    signature_hash: ref_sig.clone(),
                    local_name: None,
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 1,
            }],
        );
        let same_file_b = make_worktree(
            &repo,
            "wt-b",
            "bob",
            vec![FileChange {
                path_hash: same_path,
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(80, 82)],
                symbols: vec![HashedSymbol {
                    symbol_hash: helper_b,
                    kind: SymbolKind::Import,
                    range: LineRange::new(80, 82),
                    signature_hash: ref_sig.clone(),
                    local_name: None,
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 2,
            }],
        );
        let same_file_hits = HubCollisionMatcher::default().detect(&same_file_a, &[same_file_b]);
        assert_eq!(same_file_hits.len(), 1);
        assert_eq!(same_file_hits[0].tier, CollisionTier::Tier1Path);

        // 3. Cross-file: a Function definition vs an Import caller with matching symbol_hash
        //    MUST trigger a Tier 3 semantic collision.
        let def_wt = make_worktree(
            &repo,
            "wt-def",
            "alice",
            vec![FileChange {
                path_hash: h.hash_path("src/payments.rs"),
                local_path: None,
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(20, 40)],
                symbols: vec![HashedSymbol {
                    symbol_hash: shared_fn.clone(),
                    kind: SymbolKind::Function,
                    range: LineRange::new(20, 40),
                    signature_hash: h.hash_signature("fn charge_card(cents: u64, currency: &str)"),
                    local_name: None,
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: 1,
            }],
        );
        let def_vs_caller = HubCollisionMatcher::default().detect(&def_wt, &[caller_a]);
        assert_eq!(def_vs_caller.len(), 1);
        assert_eq!(def_vs_caller[0].tier, CollisionTier::Tier3AstSemantic);
        assert_eq!(def_vs_caller[0].overlapping_symbol_hashes, vec![shared_fn]);
    }
}
