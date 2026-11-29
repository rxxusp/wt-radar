# wt-radar for VS Code & Cursor

Thin, zero-runtime-dependency VS Code & Cursor extension for [`wt-radar`](../../README.md). Connects directly to the local `wt-radar` daemon over NDJSON Unix domain sockets (macOS/Linux) or named pipes (`\\.\pipe\wt-radar` on Windows) to surface real-time Git worktree and AI agent collision alerts.

## Features

- **Status Bar Radar**: Displays `wt:<N> ✓` when clear or `wt:<N> ⚡<C>` with theme-aware warning/error highlights when collisions are active. Click to open a QuickPick list and jump directly to colliding files and line ranges.
- **Inline Gutter Badges & Hover Tooltips**: Custom SVG gutter badges for `info`, `warn`, and `block` severities with Markdown hover tooltips detailing the collision tier (`tier1_path` .. `tier4_critical_asset`), colliding worktree, peer developer/agent, overlapping line ranges, and critical asset rule ID.
- **Problems Panel Diagnostics**: Streams collisions into VS Code's `DiagnosticCollection` (`wt-radar`) so errors and warnings show alongside compiler diagnostics.
- **Live NDJSON Streaming & Auto-Reconnect**: Speaks `wt-radar-proto` IPC v1 (`ping`, `get_status`, `check_file`, `subscribe`, `unsubscribe`, and push events `status_update`, `collision_notification`, `collision_resolved`) with exponential-backoff reconnection.

## Commands

| Command | Description |
| --- | --- |
| `wtRadar.refresh` | Fetch the latest worktrees and collisions from the local daemon (`get_status`). |
| `wtRadar.showCollisions` | Open the QuickPick collision navigator (also bound to the status bar item). |
| `wtRadar.reconnect` | Force an immediate reconnect and protocol handshake with the local daemon. |

## Settings

| Setting | Type | Default | Description |
| --- | --- | --- | --- |
| `wtRadar.socketPath` | `string` | `""` | Optional override for the local daemon socket/pipe path. Falls back to `WT_RADAR_SOCKET`, `$XDG_RUNTIME_DIR/wt-radar.sock`, `<tmpdir>/wt-radar-<user>.sock` (Unix), or `\\.\pipe\wt-radar` (Windows). |
| `wtRadar.minSeverity` | `"info" \| "warn" \| "block"` | `"info"` | Minimum collision severity subscribed to and displayed. |
| `wtRadar.autoReconnect` | `boolean` | `true` | Automatically reconnect using exponential backoff when the daemon restarts or disconnects. |

## Local Development & Testing

```bash
cd extensions/vscode
npm install
npm run compile
npm test
```

To package a `.vsix` for VS Code or Cursor:

```bash
npm run package
```

## License

Licensed under the **Apache License, Version 2.0** (see [`LICENSE`](../../LICENSE) and [`NOTICE`](../../NOTICE)).
