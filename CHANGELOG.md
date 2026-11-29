# Changelog

All notable changes to **wt-radar** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Opt-in Git `pre-commit` hook manager: `wt-radar hook install [--fail-on info|warn|block] [--force]`, `wt-radar hook uninstall`, and `wt-radar hook status [--json]`. Resolves the shared hooks directory in pure Rust via `gix` (honoring `core.hooksPath`), manages only a delimited `# BEGIN/END wt-radar pre-commit hook` block, preserves existing user hooks, and supports a one-off `WT_RADAR_SKIP_HOOK=1` bypass.
- `wt_radar_core::resolve_hooks_dir` / `HooksDirLocation`.

### Documentation
- README now states explicitly that live uncommitted working-tree changes (unstaged, staged, untracked non-ignored) plus committed branch divergence are scanned, adds a "Beyond `git merge-tree --write-tree`" comparison with an honest Tree-sitter vs LSP/SCIP trade-off, and documents commit-time enforcement (`wt-radar hook`, `wt-radar status --fail-on block`).

### Changed
- Switched project license to **Apache-2.0** with root [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE) attribution for Graham Richards.

## [1.0.0] - 2026-11-28

First General Availability (GA) release of **wt-radar** — real-time, zero-code Git worktree collision detection for parallel AI coding agents and engineering teams.

### Added

#### Frozen Contract Layer (`wt-radar-proto`)
- gRPC service contract (`wt_radar.v1.HubSyncService`) with `StreamSync`, `Heartbeat`, `GetClusterState`, and `CheckHealth`.
- Zero-code domain types (`WorktreeState`, `FileChange`, `HashedSymbol`, `LineRange`, `CollisionEvent`, `SyncStateDelta`) with `SaltedHasher` (keyed BLAKE3 with domain separation) and plaintext-stripping protobuf conversions.
- `.wtradar.toml` Policy-as-Code schema (`PolicyConfig`) with 26 built-in Tier 4 critical asset rules (lockfiles, DB migrations, IaC, wire schemas), custom `protected_globs`, resource ceilings (`30 MB` RSS / `1%` CPU), and validation.
- Local NDJSON IPC protocol (`PROTOCOL_VERSION = 1`) over Unix domain sockets (`$XDG_RUNTIME_DIR/wt-radar.sock`, `WT_RADAR_SOCKET`) and Windows named pipes (`\\.\pipe\wt-radar`).

#### Local Core Engine (`wt-radar-core`)
- Pure-Rust Git worktree discovery and diffing via `gix` (gitoxide) — zero `git` CLI subprocesses and zero `libgit2` C dependencies.
- Native filesystem watcher (`notify`) with adaptive burst debouncer that sheds deep AST analysis during `git rebase` / `npm install` spikes and recovers cleanly.
- 4-Level Collision Engine (`FourTierDetector`):
  - **Tier 1**: Normalized file path collision (`tier1_path`).
  - **Tier 2**: Diff hunk overlap & configurable line proximity (`tier2_hunk`).
  - **Tier 3**: Embedded Tree-sitter AST semantic collision detection for TypeScript, JavaScript, Python, Rust, Go, Java, and C++ (`tier3_ast_semantic`).
  - **Tier 4**: Critical Asset Guard blocking concurrent edits on lockfiles, migrations, IaC, and wire schemas (`tier4_critical_asset`).
- Cross-platform RSS memory monitor and graceful degradation guard.

#### CLI, TUI, Local Daemon & Native MCP Server (`wt-radar`)
- Subcommands: `status`, `check`, `watch`, `tui`, `prompt`, `mcp`, and `init`.
- Output formatters: human-readable terminal tables, structured `--json`, and SARIF 2.1.0 (`--sarif`) for GitHub Code Scanning.
- Interactive `ratatui` TUI dashboard with severity filtering, split worktree/collision panes, and detail inspector.
- Fast shell prompt integration (`wt-radar prompt --format starship|tmux|plain`, e.g., `wt:3 ⚡1`).
- Native `rmcp` MCP Server supporting both `stdio` and Streamable HTTP (`127.0.0.1:3849`) with `check_collision`, `list_worktrees`, `list_collisions`, and `get_policy` tools.
- Hub gRPC streaming client with automatic heartbeat lease renewal, mTLS, and OIDC Bearer token support.

#### Self-Hosted Coordination Hub (`wt-radar-hub`)
- Stateless `tonic` gRPC server (`:50051`) and `axum` observability HTTP server (`:9090`: `/metrics`, `/healthz`, `/readyz`, `/api/v1/cluster`).
- Team Mode (in-memory or embedded WAL SQLite — zero external dependencies) and Enterprise Fleet Mode (PostgreSQL + Valkey/Redis or NATS fan-out).
- Mutual TLS (`--auth-mode mtls`) and OIDC/JWT JWKS authentication (`--auth-mode oidc`).
- Automatic 60-second TTL lease expiration reaper (`WorktreeExpired` broadcasts).
- Deduplicated webhook alerting for Slack, Discord, and Mattermost.
- Prometheus metrics and OpenTelemetry tracing instrumentation.

#### Ecosystem, Infrastructure, CI & Supply Chain
- Thin VS Code / Cursor extension (`extensions/vscode/`) and JetBrains Kotlin plugin (`extensions/jetbrains/`) using the local NDJSON IPC protocol.
- Multi-stage distroless nonroot Dockerfiles (`deploy/docker/Dockerfile.hub`, `Dockerfile.cli`).
- 60-second Team Box Docker Compose stack (`deploy/docker-compose.yml`) with pre-provisioned Prometheus and Grafana dashboard, plus Enterprise Fleet Compose (`deploy/docker-compose.fleet.yml`).
- Production Kubernetes Helm chart (`deploy/helm/wt-radar-hub/`) with Multi-AZ HPA, PDB, ServiceMonitor, NetworkPolicy, and air-gapped profile (`values-airgapped.yaml`).
- Companion GitHub Action (`action.yml`) for PR collision gating and SARIF uploads.
- 100k-file monorepo benchmark suite (`wt-radar-bench`) with automated CI latency/RSS budget gates.
- Cross-platform `cargo-dist` release automation, Cosign keyless signing, SLSA Level 3 provenance attestations, CycloneDX SBOMs, `cargo-audit`, and `cargo-deny`.

[1.0.0]: https://github.com/rxxusp/wt-radar/releases/tag/v1.0.0
