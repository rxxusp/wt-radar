//! Output formatters: terminal tables, structured JSON, SARIF 2.1.0, and shell prompts.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use wt_radar_proto::{CollisionEvent, CollisionTier, Severity};

use crate::cli::PromptFormat;
use crate::engine::ScanSnapshot;

/// SARIF 2.1.0 schema URL.
pub const SARIF_SCHEMA_URL: &str = "https://json.schemastore.org/sarif-2.1.0.json";
/// SARIF specification version.
pub const SARIF_VERSION: &str = "2.1.0";

/// Determine whether a command should exit non-zero given `--fail-on`.
pub fn should_fail(collisions: &[CollisionEvent], fail_on: Option<Severity>) -> bool {
    match fail_on {
        Some(threshold) => collisions.iter().any(|c| c.severity >= threshold),
        None => false,
    }
}

/// Format a human-readable severity badge.
pub fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "INFO",
        Severity::Warn => "WARN",
        Severity::Block => "BLOCK",
    }
}

/// Format a concise tier label.
pub fn tier_label(tier: CollisionTier) -> &'static str {
    match tier {
        CollisionTier::Tier1Path => "T1:Path",
        CollisionTier::Tier2Hunk => "T2:Hunk",
        CollisionTier::Tier3AstSemantic => "T3:AST",
        CollisionTier::Tier4CriticalAsset => "T4:Critical",
    }
}

/// Render clean terminal tables for worktrees and collisions.
pub fn render_table(snapshot: &ScanSnapshot, min_severity: Option<Severity>) -> String {
    let mut out = String::new();
    let filtered = snapshot.filtered_collisions(min_severity);

    let rss_mb = snapshot.rss_bytes as f64 / (1024.0 * 1024.0);
    let short_repo = &snapshot.repo_hash[..snapshot.repo_hash.len().min(12)];
    out.push_str(&format!(
        "wt-radar status | repo: {} | worktrees: {} | collisions: {} | scan: {}ms | rss: {:.1} MB{}\n",
        short_repo,
        snapshot.worktrees.len(),
        filtered.len(),
        snapshot.scan_duration_ms,
        rss_mb,
        if snapshot.degraded_ast {
            " [AST degraded]"
        } else {
            ""
        }
    ));

    // Worktrees table
    out.push_str("\nACTIVE WORKTREES\n");
    let wt_headers = ["WORKTREE", "BRANCH", "ACTOR", "CHANGES", "TTL"];
    let wt_rows: Vec<[String; 5]> = snapshot
        .worktrees
        .iter()
        .map(|wt| {
            let branch = wt
                .local_branch
                .clone()
                .unwrap_or_else(|| short_hash(&wt.branch_hash));
            let actor = match &wt.agent_id {
                Some(agent) => format!("{} ({})", wt.developer_id, agent),
                None => wt.developer_id.clone(),
            };
            [
                wt.worktree_id.clone(),
                branch,
                actor,
                wt.changes.len().to_string(),
                format!("{}s", wt.lease_ttl_secs),
            ]
        })
        .collect();
    out.push_str(&format_ascii_table(&wt_headers, &wt_rows));

    // Collisions table
    out.push_str("\nCOLLISIONS\n");
    if filtered.is_empty() {
        out.push_str("  ✓ No collisions detected.\n");
    } else {
        let col_headers = ["SEVERITY", "TIER", "WORKTREES", "FILE", "LINES / SYMBOLS"];
        let col_rows: Vec<[String; 5]> = filtered
            .iter()
            .map(|c| {
                let file = c
                    .local_path
                    .clone()
                    .unwrap_or_else(|| format!("hash:{}", short_hash(&c.path_hash)));
                let wts = format!("{} ↔ {}", c.local_worktree_id, c.remote_worktree_id);
                let detail = format_collision_detail(c);
                [
                    severity_label(c.severity).to_string(),
                    tier_label(c.tier).to_string(),
                    wts,
                    file,
                    detail,
                ]
            })
            .collect();
        out.push_str(&format_ascii_table(&col_headers, &col_rows));
    }

    out
}

fn format_collision_detail(c: &CollisionEvent) -> String {
    let mut parts = Vec::new();
    if !c.overlapping_ranges.is_empty() {
        let ranges: Vec<String> = c
            .overlapping_ranges
            .iter()
            .map(|r| {
                if r.start_line == r.end_line {
                    format!("L{}", r.start_line)
                } else {
                    format!("L{}-{}", r.start_line, r.end_line)
                }
            })
            .collect();
        parts.push(ranges.join(","));
    }
    if !c.overlapping_symbol_hashes.is_empty() {
        parts.push(format!("{} sym(s)", c.overlapping_symbol_hashes.len()));
    }
    if let Some(ref rule) = c.rule_id {
        parts.push(format!("rule:{rule}"));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" | ")
    }
}

fn short_hash(hash: &str) -> String {
    hash.chars().take(10).collect()
}

fn format_ascii_table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) -> String {
    let mut widths = [0usize; N];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.len();
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    let mut out = String::new();
    let sep = build_border(&widths);
    out.push_str(&sep);
    out.push_str(&format_row(headers.map(str::to_string), &widths));
    out.push_str(&sep);
    for row in rows {
        out.push_str(&format_row(row.clone(), &widths));
    }
    out.push_str(&sep);
    out
}

fn build_border<const N: usize>(widths: &[usize; N]) -> String {
    let mut line = String::from("+");
    for w in widths {
        line.push_str(&"-".repeat(*w + 2));
        line.push('+');
    }
    line.push('\n');
    line
}

fn format_row<const N: usize>(cells: [String; N], widths: &[usize; N]) -> String {
    let mut line = String::from("|");
    for (i, cell) in cells.into_iter().enumerate() {
        let pad = widths[i].saturating_sub(cell.chars().count());
        line.push(' ');
        line.push_str(&cell);
        line.push_str(&" ".repeat(pad));
        line.push_str(" |");
    }
    line.push('\n');
    line
}

/// Structured JSON status output payload.
#[derive(Debug, Serialize)]
pub struct JsonStatusReport<'a> {
    pub version: &'static str,
    pub repo_hash: &'a str,
    pub active_worktrees: usize,
    pub collision_count: usize,
    pub highest_severity: Option<Severity>,
    pub degraded_ast: bool,
    pub scan_duration_ms: u64,
    pub rss_bytes: u64,
    pub worktrees: &'a [wt_radar_proto::WorktreeState],
    pub collisions: Vec<&'a CollisionEvent>,
}

/// Render structured JSON report for `wt-radar status --json`.
pub fn render_json(snapshot: &ScanSnapshot, min_severity: Option<Severity>) -> Result<String> {
    let collisions = snapshot.filtered_collisions(min_severity);
    let highest_severity = collisions.iter().map(|c| c.severity).max();
    let report = JsonStatusReport {
        version: env!("CARGO_PKG_VERSION"),
        repo_hash: &snapshot.repo_hash,
        active_worktrees: snapshot.worktrees.len(),
        collision_count: collisions.len(),
        highest_severity,
        degraded_ast: snapshot.degraded_ast,
        scan_duration_ms: snapshot.scan_duration_ms,
        rss_bytes: snapshot.rss_bytes,
        worktrees: &snapshot.worktrees,
        collisions,
    };
    Ok(serde_json::to_string_pretty(&report)?)
}

/// Render a valid SARIF 2.1.0 JSON report for GitHub Code Scanning and CI gates.
pub fn render_sarif(snapshot: &ScanSnapshot, min_severity: Option<Severity>) -> Result<String> {
    let filtered = snapshot.filtered_collisions(min_severity);

    let mut rules_map: BTreeMap<String, Value> = BTreeMap::new();
    // Always register core 4-tier rule definitions so SARIF consumers have stable metadata.
    for (id, name, short_desc, default_level) in [
        (
            "wt-radar/tier1-path",
            "Tier1PathCollision",
            "Same file modified concurrently across multiple Git worktrees",
            "note",
        ),
        (
            "wt-radar/tier2-hunk",
            "Tier2HunkOverlap",
            "Overlapping or adjacent diff hunks across concurrent Git worktrees",
            "warning",
        ),
        (
            "wt-radar/tier3-ast-semantic",
            "Tier3AstSemanticCollision",
            "Overlapping AST symbol definitions or references across concurrent Git worktrees",
            "warning",
        ),
        (
            "wt-radar/tier4-critical-asset",
            "Tier4CriticalAssetCollision",
            "Concurrent modification to a protected critical asset (lockfile, migration, IaC, or schema)",
            "error",
        ),
    ] {
        rules_map.insert(
            id.to_string(),
            json!({
                "id": id,
                "name": name,
                "shortDescription": { "text": short_desc },
                "defaultConfiguration": { "level": default_level }
            }),
        );
    }

    let mut results = Vec::with_capacity(filtered.len());
    for c in filtered {
        let rule_id = sarif_rule_id(c);
        rules_map.entry(rule_id.clone()).or_insert_with(|| {
            json!({
                "id": rule_id,
                "name": format!("ProtectedRule_{}", sanitize_rule_name(&rule_id)),
                "shortDescription": {
                    "text": format!("Critical asset policy rule '{}'", rule_id)
                },
                "defaultConfiguration": { "level": sarif_level(c.severity) }
            })
        });

        let uri = c
            .local_path
            .clone()
            .unwrap_or_else(|| format!("hashed://{}", c.path_hash));

        let region = c.overlapping_ranges.first().map(|r| {
            json!({
                "startLine": r.start_line.max(1),
                "endLine": r.end_line.max(r.start_line.max(1))
            })
        });

        let mut physical_location = json!({
            "artifactLocation": { "uri": uri }
        });
        if let Some(reg) = region {
            physical_location["region"] = reg;
        }

        results.push(json!({
            "ruleId": rule_id,
            "level": sarif_level(c.severity),
            "message": { "text": c.summary },
            "locations": [
                {
                    "physicalLocation": physical_location
                }
            ],
            "properties": {
                "eventId": c.event_id,
                "tier": c.tier.to_string(),
                "severity": c.severity.to_string(),
                "pathHash": c.path_hash,
                "localWorktreeId": c.local_worktree_id,
                "remoteWorktreeId": c.remote_worktree_id,
                "remoteDeveloperId": c.remote_developer_id,
                "remoteAgentId": c.remote_agent_id,
                "overlappingSymbolHashes": c.overlapping_symbol_hashes,
            }
        }));
    }

    let rules: Vec<Value> = rules_map.into_values().collect();
    let sarif = json!({
        "$schema": SARIF_SCHEMA_URL,
        "version": SARIF_VERSION,
        "runs": [
            {
                "tool": {
                    "driver": {
                        "name": "wt-radar",
                        "version": env!("CARGO_PKG_VERSION"),
                        "informationUri": "https://github.com/wt-radar/wt-radar",
                        "rules": rules
                    }
                },
                "results": results
            }
        ]
    });

    Ok(serde_json::to_string_pretty(&sarif)?)
}

fn sarif_rule_id(c: &CollisionEvent) -> String {
    if let Some(ref rid) = c.rule_id {
        if !rid.is_empty() {
            return format!("wt-radar/rule/{rid}");
        }
    }
    match c.tier {
        CollisionTier::Tier1Path => "wt-radar/tier1-path".to_string(),
        CollisionTier::Tier2Hunk => "wt-radar/tier2-hunk".to_string(),
        CollisionTier::Tier3AstSemantic => "wt-radar/tier3-ast-semantic".to_string(),
        CollisionTier::Tier4CriticalAsset => "wt-radar/tier4-critical-asset".to_string(),
    }
}

fn sarif_level(severity: Severity) -> &'static str {
    match severity {
        Severity::Block => "error",
        Severity::Warn => "warning",
        Severity::Info => "note",
    }
}

fn sanitize_rule_name(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Render fast shell / tmux / Starship status indicator (`wt:3 ⚡1`, `wt:3 ✓`, or empty if `--quiet-clean`).
pub fn render_prompt(
    worktree_count: usize,
    collisions: &[CollisionEvent],
    format: PromptFormat,
    quiet_clean: bool,
) -> String {
    let collision_count = collisions.len();
    if collision_count == 0 && quiet_clean {
        return String::new();
    }

    let highest = collisions.iter().map(|c| c.severity).max();
    let body = if collision_count == 0 {
        format!("wt:{worktree_count} ✓")
    } else {
        format!("wt:{worktree_count} ⚡{collision_count}")
    };

    match format {
        PromptFormat::Plain => body,
        PromptFormat::Tmux => match highest {
            None => format!("#[fg=green]{body}#[default]"),
            Some(Severity::Info) => format!("#[fg=cyan]{body}#[default]"),
            Some(Severity::Warn) => format!("#[fg=yellow,bold]{body}#[default]"),
            Some(Severity::Block) => format!("#[fg=red,bold]{body}#[default]"),
        },
        PromptFormat::Starship => match highest {
            None => format!("\x1b[32m{body}\x1b[0m"),
            Some(Severity::Info) => format!("\x1b[36m{body}\x1b[0m"),
            Some(Severity::Warn) => format!("\x1b[33;1m{body}\x1b[0m"),
            Some(Severity::Block) => format!("\x1b[31;1m{body}\x1b[0m"),
        },
    }
}

