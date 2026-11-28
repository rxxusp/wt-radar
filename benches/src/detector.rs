//! Reference 4-tier incremental collision detector for `wt-radar-bench`,
//! plus a clean adapter hook for benchmarking `wt_radar_core::RadarEngine` directly.

use std::collections::{HashMap, HashSet};

use globset::{Glob, GlobMatcher};
use wt_radar_proto::domain::{
    normalize_rel_path, now_unix_ms, CollisionEvent, CollisionTier, FileChange, LineRange,
    WorktreeState,
};
use wt_radar_proto::policy::{PolicyConfig, ProtectedRule};
use wt_radar_proto::traits::CollisionDetector;

/// Fast indexed 4-tier [`CollisionDetector`] operating on `wt-radar-proto` wire types.
///
/// Pre-compiles policy critical-asset glob matchers once and builds a `path_hash -> &FileChange`
/// lookup index over the local worktree so scanning `P` concurrent peer worktrees runs in
/// sub-millisecond O(sum(|peer.changes|)) time.
#[derive(Debug, Default, Clone)]
pub struct BenchCollisionDetector {
    compiled_rules: Option<Vec<(ProtectedRule, GlobMatcher)>>,
}

impl BenchCollisionDetector {
    /// Construct a detector that compiles policy globs on demand.
    pub fn new() -> Self {
        Self {
            compiled_rules: None,
        }
    }

    /// Construct a detector with pre-compiled critical-asset globs for hot-path checks.
    pub fn with_policy(policy: &PolicyConfig) -> Self {
        let compiled = policy
            .critical_assets
            .effective_rules()
            .into_iter()
            .filter_map(|rule| {
                let matcher = Glob::new(&rule.pattern).ok()?.compile_matcher();
                Some((rule, matcher))
            })
            .collect();
        Self {
            compiled_rules: Some(compiled),
        }
    }

    fn match_critical_asset(&self, rel_path: &str, policy: &PolicyConfig) -> Option<ProtectedRule> {
        if let Some(rules) = &self.compiled_rules {
            let normalized = normalize_rel_path(rel_path);
            for (rule, matcher) in rules {
                if matcher.is_match(&normalized) {
                    return Some(rule.clone());
                }
            }
            None
        } else {
            policy.matches_critical_asset(rel_path)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_pair(
        &self,
        local_wt: &WorktreeState,
        local_change: &FileChange,
        peer_wt: &WorktreeState,
        peer_change: &FileChange,
        policy: &PolicyConfig,
        ts: u64,
        seq: usize,
    ) -> CollisionEvent {
        let proximity = policy.severity.hunk_proximity_lines;

        // Tier 2: Hunk overlap / proximity check.
        let mut overlapping_ranges: Vec<LineRange> = Vec::new();
        for l_hunk in &local_change.hunks {
            for p_hunk in &peer_change.hunks {
                if let Some(inter) = l_hunk.intersection(p_hunk) {
                    overlapping_ranges.push(inter);
                } else if l_hunk.overlaps_with_proximity(p_hunk, proximity) {
                    overlapping_ranges.push(LineRange::new(
                        l_hunk.start_line.min(p_hunk.start_line),
                        l_hunk.end_line.max(p_hunk.end_line),
                    ));
                }
            }
        }

        // Tier 3: AST semantic symbol hash overlap check.
        let mut overlapping_symbol_hashes: Vec<String> = Vec::new();
        if !local_change.symbols.is_empty() && !peer_change.symbols.is_empty() {
            let peer_syms: HashSet<&str> = peer_change
                .symbols
                .iter()
                .map(|s| s.symbol_hash.as_str())
                .collect();
            for sym in &local_change.symbols {
                if peer_syms.contains(sym.symbol_hash.as_str()) {
                    overlapping_symbol_hashes.push(sym.symbol_hash.clone());
                }
            }
        }

        // Tier 4: Critical asset guard (flag on either change or pre-compiled policy glob match).
        let policy_rule = local_change
            .local_path
            .as_deref()
            .and_then(|p| self.match_critical_asset(p, policy));
        let is_critical = local_change.is_critical_asset
            || peer_change.is_critical_asset
            || policy_rule.is_some();

        let (tier, rule_id, severity) = if is_critical {
            let rid = local_change
                .critical_rule_id
                .clone()
                .or_else(|| peer_change.critical_rule_id.clone())
                .or_else(|| policy_rule.as_ref().map(|r| r.id.clone()));
            let sev = policy_rule
                .as_ref()
                .map(|r| r.severity)
                .unwrap_or_else(|| policy.severity_for_tier(CollisionTier::Tier4CriticalAsset));
            (CollisionTier::Tier4CriticalAsset, rid, sev)
        } else if !overlapping_symbol_hashes.is_empty() {
            (
                CollisionTier::Tier3AstSemantic,
                None,
                policy.severity_for_tier(CollisionTier::Tier3AstSemantic),
            )
        } else if !overlapping_ranges.is_empty() {
            (
                CollisionTier::Tier2Hunk,
                None,
                policy.severity_for_tier(CollisionTier::Tier2Hunk),
            )
        } else {
            (
                CollisionTier::Tier1Path,
                None,
                policy.severity_for_tier(CollisionTier::Tier1Path),
            )
        };

        let display_target = local_change
            .local_path
            .as_deref()
            .unwrap_or(&local_change.path_hash[..12.min(local_change.path_hash.len())]);

        CollisionEvent {
            event_id: format!("bench-col-{seq}"),
            repo_hash: local_wt.repo_hash.clone(),
            path_hash: local_change.path_hash.clone(),
            local_path: local_change.local_path.clone(),
            tier,
            severity,
            local_worktree_id: local_wt.worktree_id.clone(),
            remote_worktree_id: peer_wt.worktree_id.clone(),
            remote_developer_id: peer_wt.developer_id.clone(),
            remote_agent_id: peer_wt.agent_id.clone(),
            overlapping_ranges,
            overlapping_symbol_hashes,
            rule_id,
            summary: format!(
                "{tier} collision on {display_target} with {} ({})",
                peer_wt.worktree_id, peer_wt.developer_id
            ),
            detected_at_ms: ts,
        }
    }
}

impl CollisionDetector for BenchCollisionDetector {
    fn detect(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent> {
        let local_by_path: HashMap<&str, &FileChange> = local
            .changes
            .iter()
            .map(|c| (c.path_hash.as_str(), c))
            .collect();

        let ts = now_unix_ms();
        let mut events = Vec::new();

        for peer in peers {
            if peer.worktree_id == local.worktree_id || peer.repo_hash != local.repo_hash {
                continue;
            }
            for peer_change in &peer.changes {
                if let Some(local_change) = local_by_path.get(peer_change.path_hash.as_str()) {
                    let seq = events.len() + 1;
                    events.push(self.evaluate_pair(
                        local,
                        local_change,
                        peer,
                        peer_change,
                        policy,
                        ts,
                        seq,
                    ));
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
}

/// Extension hook allowing Step 2 integration to swap in `wt_radar_core::RadarEngine`
/// / `wt_radar_core::FourTierDetector` without altering the benchmark CLI or report schema.
pub trait BenchmarkEngineHook: Send + Sync {
    fn engine_name(&self) -> &'static str;
    fn run_incremental_check(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent>;
}

impl BenchmarkEngineHook for BenchCollisionDetector {
    fn engine_name(&self) -> &'static str {
        "wt-radar-proto/BenchCollisionDetector"
    }

    fn run_incremental_check(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent> {
        self.detect(local, peers, policy)
    }
}

impl BenchmarkEngineHook for wt_radar_core::FourTierDetector {
    fn engine_name(&self) -> &'static str {
        "wt-radar-core/FourTierDetector"
    }

    fn run_incremental_check(
        &self,
        local: &WorktreeState,
        peers: &[WorktreeState],
        policy: &PolicyConfig,
    ) -> Vec<CollisionEvent> {
        self.detect(local, peers, policy)
    }
}

/// Factory returning the active benchmark engine hook backed by `wt_radar_core::FourTierDetector`.
pub fn default_engine_hook(_policy: &PolicyConfig) -> Box<dyn BenchmarkEngineHook> {
    Box::new(wt_radar_core::FourTierDetector::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::WorktreeScenario;
    use wt_radar_proto::domain::Severity;

    #[test]
    fn detector_identifies_all_four_tiers_across_20_worktrees() {
        let scenario = WorktreeScenario::generate(20, 12, "unit-test-salt");
        let policy = PolicyConfig::default();
        let detector = BenchCollisionDetector::with_policy(&policy);

        let collisions = detector.detect(&scenario.local, &scenario.peers, &policy);
        assert_eq!(
            collisions.len(),
            5,
            "expected 5 synthetic collisions across Tiers 1-4"
        );

        let tiers: HashSet<CollisionTier> = collisions.iter().map(|c| c.tier).collect();
        assert!(tiers.contains(&CollisionTier::Tier1Path));
        assert!(tiers.contains(&CollisionTier::Tier2Hunk));
        assert!(tiers.contains(&CollisionTier::Tier3AstSemantic));
        assert!(tiers.contains(&CollisionTier::Tier4CriticalAsset));

        // Highest severity/tier sorted first.
        assert_eq!(collisions[0].tier, CollisionTier::Tier4CriticalAsset);
        assert_eq!(collisions[0].severity, Severity::Block);
    }
}
