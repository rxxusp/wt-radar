import * as path from 'path';
import {
  CollisionEvent,
  formatLineRanges,
  formatTierLabel,
  highestSeverity,
  normalizePathForMatch,
  Severity,
} from './protocol';

export interface StatusBarSummary {
  connected: boolean;
  activeWorktrees: number;
  collisions: readonly CollisionEvent[];
  hubConnected: boolean;
  reconnecting?: boolean;
}

export interface FormattedStatusBar {
  text: string;
  tooltip: string;
  tone: 'disconnected' | 'clean' | 'info' | 'warn' | 'block';
}

export interface ZeroBasedLineRange {
  startLine: number;
  endLine: number;
}

/**
 * Compute status bar label (`wt:<N> ⚡<C>` or `wt:<N> ✓`), hover tooltip,
 * and semantic highlight tone.
 */
export function formatStatusBarText(summary: StatusBarSummary): FormattedStatusBar {
  if (!summary.connected) {
    return {
      text: summary.reconnecting ? 'wt-radar: reconnecting…' : 'wt-radar: offline',
      tooltip: summary.reconnecting
        ? 'wt-radar daemon disconnected — attempting to reconnect. Click to inspect options.'
        : 'wt-radar local daemon is not reachable. Click to reconnect or inspect collisions.',
      tone: 'disconnected',
    };
  }

  const wtCount = summary.activeWorktrees;
  const collisionCount = summary.collisions.length;
  const hubLabel = summary.hubConnected ? 'Hub connected' : 'Local-only mode';

  if (collisionCount === 0) {
    return {
      text: `wt:${wtCount} ✓`,
      tooltip: `wt-radar: ${wtCount} active worktree(s), no collisions (${hubLabel})`,
      tone: 'clean',
    };
  }

  const maxSev: Severity = highestSeverity(summary.collisions) ?? 'info';
  return {
    text: `wt:${wtCount} ⚡${collisionCount}`,
    tooltip: `wt-radar: ${wtCount} active worktree(s), ${collisionCount} collision(s) [max: ${maxSev.toUpperCase()}] (${hubLabel}). Click to jump to colliding files.`,
    tone: maxSev,
  };
}

/**
 * Format a rich Markdown hover tooltip for a single collision event.
 */
export function formatCollisionHoverMarkdown(collision: CollisionEvent): string {
  const severityTag = collision.severity.toUpperCase();
  const tierLabel = formatTierLabel(collision.tier);
  const ranges = formatLineRanges(collision.overlapping_ranges);
  const actor = collision.remote_agent_id
    ? `\`${collision.remote_developer_id}\` (agent: \`${collision.remote_agent_id}\`)`
    : `\`${collision.remote_developer_id}\``;

  const lines: string[] = [
    `**wt-radar · ${severityTag}** — ${tierLabel}`,
    '',
    collision.summary,
    '',
    `- **Colliding worktree:** \`${collision.remote_worktree_id}\``,
    `- **Peer:** ${actor}`,
    `- **Lines:** ${ranges}`,
  ];

  if (collision.rule_id) {
    lines.push(`- **Critical rule:** \`${collision.rule_id}\``);
  }
  if (collision.overlapping_symbol_hashes.length > 0) {
    lines.push(`- **Overlapping symbols:** ${collision.overlapping_symbol_hashes.length}`);
  }

  return lines.join('\n');
}

/**
 * Format a concise single-line message for the VS Code Problems panel.
 */
export function formatDiagnosticMessage(collision: CollisionEvent): string {
  const actor = collision.remote_agent_id
    ? `${collision.remote_developer_id}/${collision.remote_agent_id}`
    : collision.remote_developer_id;
  const tierLabel = formatTierLabel(collision.tier);
  const rangeStr = formatLineRanges(collision.overlapping_ranges);
  const ruleSuffix = collision.rule_id ? ` [rule: ${collision.rule_id}]` : '';
  return `[${tierLabel}] ${collision.summary} — worktree ${collision.remote_worktree_id} (${actor}, ${rangeStr})${ruleSuffix}`;
}

/**
 * Convert 1-indexed inclusive `LineRange`s into 0-indexed inclusive line ranges
 * clamped to `[0, maxLines - 1]`. Falls back to line 0 when no hunk ranges exist.
 */
export function collisionLineRanges(
  collision: CollisionEvent,
  maxLines?: number,
): ZeroBasedLineRange[] {
  const clamp = (line0: number): number => {
    const nonNegative = Math.max(0, line0);
    if (typeof maxLines === 'number' && maxLines > 0) {
      return Math.min(nonNegative, maxLines - 1);
    }
    return nonNegative;
  };

  if (collision.overlapping_ranges.length === 0) {
    return [{ startLine: 0, endLine: 0 }];
  }

  return collision.overlapping_ranges.map((r) => {
    const rawStart = Math.min(r.start_line, r.end_line);
    const rawEnd = Math.max(r.start_line, r.end_line);
    return {
      startLine: clamp(rawStart - 1),
      endLine: clamp(rawEnd - 1),
    };
  });
}

/**
 * Return collisions whose `local_path` matches a given editor document path.
 */
export function matchCollisionsForDocument(
  collisions: readonly CollisionEvent[],
  documentFsPath: string,
  workspaceRoot?: string,
): CollisionEvent[] {
  const normalizedDoc = normalizePathForMatch(documentFsPath);
  const normalizedRel = workspaceRoot
    ? normalizePathForMatch(path.relative(workspaceRoot, documentFsPath))
    : undefined;

  return collisions.filter((c) => {
    if (!c.local_path) {
      return false;
    }
    const target = normalizePathForMatch(c.local_path);
    if (normalizedRel && target === normalizedRel) {
      return true;
    }
    return normalizedDoc === target || normalizedDoc.endsWith(`/${target}`);
  });
}
