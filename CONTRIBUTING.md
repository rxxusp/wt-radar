# Contributing to wt-radar

Thank you for contributing to **wt-radar**! We welcome bug reports, documentation improvements, AST grammar enhancements, IDE plugin fixes, and performance optimizations.

## Repository Layout

`wt-radar` is organized as a Rust Cargo workspace plus thin IDE extensions, deployment manifests, and end-to-end test scripts:

| Path | Ownership / Responsibility |
| :--- | :--- |
| `crates/wt-radar-proto` | Frozen contract layer: `proto/wt_radar.proto`, domain types, `SaltedHasher`, `.wtradar.toml` `PolicyConfig`, NDJSON IPC protocol, and core traits |
| `crates/wt-radar-core` | Pure-Rust `gix` worktree inspector, `notify` watcher + adaptive burst debouncer, 4-tier collision engine + Tree-sitter AST analyzers, RSS guard |
| `crates/wt-radar-cli` | `wt-radar` binary: CLI (`status`, `check`, `watch`, `tui`, `prompt`, `mcp`, `init`), `ratatui` TUI, local IPC server/client, Hub gRPC client, `rmcp` MCP server |
| `crates/wt-radar-hub` | `wt-radar-hub` binary: `tonic` `HubSyncService`, mTLS/OIDC middleware, SQLite/Postgres/Valkey/NATS backends, 60s lease reaper, webhooks, `/metrics` |
| `benches` | `wt-radar-bench` 100k-file monorepo benchmark & budget assertion suite |
| `extensions/vscode` | Thin TypeScript VS Code / Cursor extension speaking local NDJSON IPC |
| `extensions/jetbrains` | Thin Kotlin IntelliJ Platform plugin speaking local NDJSON IPC |
| `deploy/` & `action.yml` | Distroless Dockerfiles, Docker Compose stacks, Grafana dashboard, Kubernetes Helm chart, and companion GitHub Action |
| `scripts/` & `docs/` | E2E harnesses, VHS demo tapes, systemd/launchd unit files, and engineering documentation |

## Prerequisites

- **Rust**: `1.96+` (`rustup` or Homebrew `rust`) with `rustfmt` and `clippy`
- **Protobuf compiler**: `protoc` (hermetic fallback via `protoc-bin-vendored` is enabled automatically if `protoc` is absent)
- **Node.js**: `22+` (for `extensions/vscode`)
- **OpenJDK 21** (for `extensions/jetbrains`)
- **Docker** & **Helm 3** (optional, for validating `deploy/`)

## Local Development Workflow

```bash
# Format check, strict Clippy, and full workspace unit/integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Run the 100k-file monorepo latency & RSS benchmark budget gate
cargo run --release -p wt-radar-bench -- --files 100000 --assert-budgets

# Build release CLI and run the 3-worktree 4-tier E2E harness
cargo build --release --bin wt-radar
bash scripts/e2e-multi-worktree.sh

# Test the VS Code extension
cd extensions/vscode && npm ci && npm run compile && npm test
```

## Engineering Invariants

All pull requests must preserve these core guarantees:

1. **Zero-Code Privacy Invariant**: Never transmit raw source code, plaintext file paths, branch names, or unhashed symbol names over `HubSyncService` gRPC or hub logs/webhooks. All wire conversions in `wt-radar-proto` must strip `local_*` fields.
2. **Pure-Rust Git Inspection**: `wt-radar-core` uses `gix` (gitoxide). Do not shell out to the `git` CLI or introduce `libgit2` C dependencies in core hot paths.
3. **Resource Ceilings**: Keep steady-state daemon memory `< 30 MB` RSS, CPU `< 1%`, and incremental checks `< 50 ms` on 100k-file monorepos.
4. **License & Supply Chain Hygiene**: Dependencies must pass `cargo deny check all` (`deny.toml`) and `cargo audit` under Apache-2.0 / MIT compatible licenses.
5. **Dogfooding**: Run `wt-radar watch` when developing across parallel worktrees!

## Commit Style & Pull Requests

- Use [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, `perf:`, `ci:`, `refactor:`, `test:`).
- Keep PRs focused and include unit or integration tests for every behavioral change.
- Update `docs/` and `.wtradar.toml` examples whenever CLI flags, IPC messages, or policy fields change.

## Licensing

By contributing to `wt-radar`, you agree that your contributions will be dual-licensed under **Apache-2.0** and **MIT** (see [`LICENSE-APACHE`](LICENSE-APACHE) and [`LICENSE-MIT`](LICENSE-MIT)).
