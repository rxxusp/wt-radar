# Native MCP Integration Guide

`wt-radar` includes a first-class **Model Context Protocol (MCP)** server built on the official Rust `rmcp` SDK. It lets AI coding agents (Claude Code, Cursor, Antigravity, Windsurf, custom orchestrators) check for active worktree collisions and Tier 4 critical asset guards **before** editing or writing files.

---

## 1. Transports

`wt-radar mcp` supports both official MCP transports:

| Transport | Command | Best For |
| :--- | :--- | :--- |
| **stdio** (default) | `wt-radar mcp --transport stdio` | Local IDE/CLI agents (Claude Code, Cursor, Antigravity) spawning a per-session MCP server |
| **Streamable HTTP** | `wt-radar mcp --transport http --bind 127.0.0.1:3849` | Shared container sandboxes, remote devboxes, or multi-agent swarms connecting over HTTP |

Optional flags:
- `--path <dir>`: Target repository or worktree root (defaults to current working directory).
- `--bind <addr>`: Listen address for `--transport http` (default `127.0.0.1:3849`).

---

## 2. Exposed MCP Tools

### `check_collision`

Checks whether editing a file (and optional line range) collides with another active worktree or violates a Tier 4 critical asset rule.

**Parameters:**
- `file_path` (`string`, required): Repository-relative or absolute path to check.
- `line_start` (`integer`, optional): 1-indexed start line of planned edit.
- `line_end` (`integer`, optional): 1-indexed end line of planned edit.
- `worktree_id` (`string`, optional): Override calling worktree identifier.

**Response schema:**
```json
{
  "action": "block",
  "file_path": "db/migrations/001_init.sql",
  "is_critical_asset": true,
  "highest_severity": "block",
  "collisions": [
    {
      "event_id": "evt-8a2c",
      "tier": "tier4_critical_asset",
      "severity": "block",
      "local_worktree_id": "agent-b",
      "remote_worktree_id": "agent-a",
      "remote_developer_id": "alice",
      "remote_agent_id": "claude",
      "overlapping_ranges": [{ "start_line": 1, "end_line": 8 }],
      "rule_id": "builtin:migration:dir",
      "summary": "Concurrent edit on critical asset db/migrations/001_init.sql"
    }
  ],
  "guidance": "BLOCKED by policy (tier4_critical_asset). Coordinate with worktree 'agent-a' or target a separate migration file before writing."
}
```

`action` values:
- `"allow"`: No blocking or warning collisions detected; safe to proceed.
- `"warn"`: Overlapping hunk (Tier 2) or AST symbol/signature (Tier 3) collision detected; inspect peer changes or narrow scope.
- `"block"`: Policy-enforced block (e.g., Tier 4 critical asset or escalated rule); do not write without human/coordinator approval.

### `list_worktrees`

Returns all active local linked worktrees plus any synced remote worktrees from `wt-radar-hub` (branch, worktree ID, developer/agent ID, modified file count, lease TTL).

### `list_collisions`

Returns all currently active collision events.
- `min_severity` (`"info" | "warn" | "block"`, optional): Filter out lower-severity notices.

### `get_policy`

Returns the active `.wtradar.toml` policy configuration, including tier severities, built-in and custom Tier 4 `protected_globs`, enabled AST languages, and resource ceilings.

---

## 3. Client Setup Guides

### Claude Code

Add via the Claude Code CLI:

```bash
claude mcp add wt-radar -- wt-radar mcp --transport stdio
```

Or add to `.mcp.json` in your repository root:

```json
{
  "mcpServers": {
    "wt-radar": {
      "command": "wt-radar",
      "args": ["mcp", "--transport", "stdio"]
    }
  }
}
```

### Cursor

Add to `.cursor/mcp.json` (project-scoped) or `~/.cursor/mcp.json` (global):

```json
{
  "mcpServers": {
    "wt-radar": {
      "command": "wt-radar",
      "args": ["mcp", "--transport", "stdio"]
    }
  }
}
```

### Antigravity

Register `wt-radar` in your Antigravity MCP server configuration (stdio or Streamable HTTP):

```json
{
  "mcpServers": {
    "wt-radar": {
      "command": "wt-radar",
      "args": ["mcp", "--transport", "stdio"]
    }
  }
}
```

Or connect multiple parallel agents to a single local Streamable HTTP server:

```bash
# Start once in the repository root
wt-radar mcp --transport http --bind 127.0.0.1:3849
```

```json
{
  "mcpServers": {
    "wt-radar": {
      "url": "http://127.0.0.1:3849/mcp"
    }
  }
}
```

---

## 4. Recommended Agent System-Prompt Rule

Add the following guardrail to your `CLAUDE.md`, `.cursorrules`, or agent instructions so parallel agents automatically check `wt-radar` before mutating shared files:

```markdown
## Parallel Worktree Safety (wt-radar)
- Before modifying any existing source file, lockfile, schema, or database migration,
  call the `wt-radar` MCP tool `check_collision(file_path, line_start, line_end)`.
- If `action == "block"`, STOP immediately and report the colliding worktree, rule_id,
  and summary to the user or coordinator. Never overwrite a blocked Tier 4 asset.
- If `action == "warn"`, call `list_collisions` to understand the peer edit and avoid
  changing colliding function signatures or overlapping line ranges.
```

---

## 5. Combining MCP with `wt-radar watch` & Hub Sync

When `wt-radar watch` is running locally (optionally connected to `wt-radar-hub`), `wt-radar mcp` shares live worktree and remote collision state via the local daemon IPC socket—giving AI coding agents real-time visibility into teammates' uncommitted edits across the entire organization with sub-50 ms latency.
