# wt-radar for JetBrains IDEs

Thin IntelliJ Platform plugin for [`wt-radar`](../../README.md) supporting IntelliJ IDEA, WebStorm, RustRover, GoLand, PyCharm, and other JetBrains IDEs (`2024.2+`, JVM 21).

Connects directly to the local `wt-radar` daemon over NDJSON Unix domain sockets (using Java 21 `UnixDomainSocketAddress` + `SocketChannel`) on macOS/Linux or named pipes (`\\.\pipe\wt-radar`) on Windows.

## Features

- **Inline Gutter Badges (`WtRadarLineMarkerProvider`)**: Renders custom SVG gutter badges (`info`, `warn`, `block`) on colliding lines with rich HTML tooltips showing collision tier (`tier1_path` .. `tier4_critical_asset`), colliding worktree, peer developer/agent, overlapping line ranges, and critical asset rule IDs.
- **Status Bar Widget (`WtRadarStatusBarWidgetFactory`)**: Shows `wt:<N> ✓` when clear or `wt:<N> ⚡<C>` when collisions are active. Click to open a popup listing every active collision and jump straight to the colliding file and line.
- **Live NDJSON Streaming (`WtRadarIpcClient`)**: Implements `wt-radar-proto` IPC v1 (`ping`, `get_status`, `check_file`, `subscribe`, `unsubscribe`, plus push events `status_update`, `collision_notification`, `collision_resolved`) with `request_id` correlation and exponential-backoff auto-reconnect.
- **Configurable Settings (`Settings -> Tools -> wt-radar`)**: Override the local daemon socket/pipe path, filter by minimum severity (`info`, `warn`, `block`), and toggle automatic reconnection.

## Requirements

- JDK 21 (OpenJDK 21 / Temurin 21)
- Gradle 8.10+ (or Gradle Wrapper `./gradlew`)

## Building, Testing & Running

```bash
cd extensions/jetbrains

# Run unit and Unix domain socket roundtrip tests
./gradlew test

# Build the distributable plugin archive (build/distributions/wt-radar-1.0.0.zip)
./gradlew buildPlugin

# Launch a sandboxed JetBrains IDE with the plugin installed
./gradlew runIde
```

## IPC Socket Resolution Order

1. Plugin setting override (`Settings -> Tools -> wt-radar -> Daemon socket / pipe path override`)
2. `WT_RADAR_SOCKET` environment variable
3. Platform default:
   - Windows: `\\.\pipe\wt-radar`
   - Unix with `XDG_RUNTIME_DIR`: `$XDG_RUNTIME_DIR/wt-radar.sock`
   - Unix fallback: `<java.io.tmpdir>/wt-radar-<sanitized_user>.sock`

## License

Licensed under the **Apache License, Version 2.0** (see [`LICENSE`](../../LICENSE) and [`NOTICE`](../../NOTICE)).
