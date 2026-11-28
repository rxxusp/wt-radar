import * as assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  collisionLineRanges,
  formatCollisionHoverMarkdown,
  formatDiagnosticMessage,
  formatStatusBarText,
  matchCollisionsForDocument,
} from '../formatting';
import { CollisionEvent, meetsMinSeverity } from '../protocol';

const WARN_COLLISION: CollisionEvent = {
  event_id: 'c-warn',
  repo_hash: 'repo-1',
  path_hash: 'path-1',
  local_path: 'src/auth/session.ts',
  tier: 'tier3_ast_semantic',
  severity: 'warn',
  local_worktree_id: 'wt-main',
  remote_worktree_id: 'wt-feature-oauth',
  remote_developer_id: 'alice',
  remote_agent_id: 'claude-code',
  overlapping_ranges: [{ start_line: 42, end_line: 58 }],
  overlapping_symbol_hashes: ['sym-1', 'sym-2'],
  summary: 'Both worktrees modify function refreshSession',
  detected_at_ms: 1_700_000_000_000,
};

const BLOCK_COLLISION: CollisionEvent = {
  event_id: 'c-block',
  repo_hash: 'repo-1',
  path_hash: 'path-2',
  local_path: 'Cargo.lock',
  tier: 'tier4_critical_asset',
  severity: 'block',
  local_worktree_id: 'wt-main',
  remote_worktree_id: 'wt-deps',
  remote_developer_id: 'bob',
  overlapping_ranges: [],
  overlapping_symbol_hashes: [],
  rule_id: 'lockfile-guard',
  summary: 'Concurrent edit to protected lockfile Cargo.lock',
  detected_at_ms: 1_700_000_000_100,
};

describe('status bar, hover, and diagnostic formatting', () => {
  it('formats status bar for offline, reconnecting, clean, warn, and block states', () => {
    const offline = formatStatusBarText({
      connected: false,
      activeWorktrees: 0,
      collisions: [],
      hubConnected: false,
    });
    assert.equal(offline.text, 'wt-radar: offline');
    assert.equal(offline.tone, 'disconnected');

    const reconnecting = formatStatusBarText({
      connected: false,
      activeWorktrees: 0,
      collisions: [],
      hubConnected: false,
      reconnecting: true,
    });
    assert.equal(reconnecting.text, 'wt-radar: reconnecting…');

    const clean = formatStatusBarText({
      connected: true,
      activeWorktrees: 4,
      collisions: [],
      hubConnected: true,
    });
    assert.equal(clean.text, 'wt:4 ✓');
    assert.equal(clean.tone, 'clean');

    const warn = formatStatusBarText({
      connected: true,
      activeWorktrees: 3,
      collisions: [WARN_COLLISION],
      hubConnected: false,
    });
    assert.equal(warn.text, 'wt:3 ⚡1');
    assert.equal(warn.tone, 'warn');

    const block = formatStatusBarText({
      connected: true,
      activeWorktrees: 3,
      collisions: [WARN_COLLISION, BLOCK_COLLISION],
      hubConnected: true,
    });
    assert.equal(block.text, 'wt:3 ⚡2');
    assert.equal(block.tone, 'block');
  });

  it('formats Markdown hover tooltips with tier, worktree, developer/agent, lines, and rule', () => {
    const warnHover = formatCollisionHoverMarkdown(WARN_COLLISION);
    assert.match(warnHover, /WARN/);
    assert.match(warnHover, /Tier 3 · AST Semantic/);
    assert.match(warnHover, /wt-feature-oauth/);
    assert.match(warnHover, /`alice` \(agent: `claude-code`\)/);
    assert.match(warnHover, /L42–L58/);
    assert.match(warnHover, /Overlapping symbols:\*\* 2/);

    const blockHover = formatCollisionHoverMarkdown(BLOCK_COLLISION);
    assert.match(blockHover, /BLOCK/);
    assert.match(blockHover, /Tier 4 · Critical Asset/);
    assert.match(blockHover, /whole file/);
    assert.match(blockHover, /lockfile-guard/);
  });

  it('formats diagnostic messages and clamps line ranges safely', () => {
    const msg = formatDiagnosticMessage(WARN_COLLISION);
    assert.match(msg, /\[Tier 3 · AST Semantic\]/);
    assert.match(msg, /alice\/claude-code/);
    assert.match(msg, /L42–L58/);

    const blockMsg = formatDiagnosticMessage(BLOCK_COLLISION);
    assert.match(blockMsg, /\[rule: lockfile-guard\]/);

    // 1-indexed [42, 58] -> 0-indexed [41, 57], clamped to document length 50 -> [41, 49]
    assert.deepEqual(collisionLineRanges(WARN_COLLISION, 50), [{ startLine: 41, endLine: 49 }]);
    // Empty overlapping_ranges falls back to line 0.
    assert.deepEqual(collisionLineRanges(BLOCK_COLLISION, 100), [{ startLine: 0, endLine: 0 }]);
  });

  it('matches collisions to document paths and filters by minimum severity', () => {
    const matched = matchCollisionsForDocument(
      [WARN_COLLISION, BLOCK_COLLISION],
      '/repo/src/auth/session.ts',
      '/repo',
    );
    assert.equal(matched.length, 1);
    assert.equal(matched[0].event_id, 'c-warn');

    assert.equal(meetsMinSeverity('info', 'warn'), false);
    assert.equal(meetsMinSeverity('warn', 'warn'), true);
    assert.equal(meetsMinSeverity('block', 'warn'), true);
  });
});
