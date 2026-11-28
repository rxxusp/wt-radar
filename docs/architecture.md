# wt-radar Architecture

`wt-radar` is engineered as a modular Rust workspace with a strict contract boundary (`wt-radar-proto`), a pure-Rust local analysis engine (`wt-radar-core`), a single-binary local UX/MCP daemon (`wt-radar`), and an optional stateless zero-code coordination hub (`wt-radar-hub`).

## Crate & Component Topology

| Crate / Directory | Artifact | Role |
| :--- | :--- | :--- |
| `crates/wt-radar-proto` | library | Frozen wire schema (`wt_radar.v1`), domain types, `SaltedHasher`, `.wtradar.toml` `PolicyConfig`, NDJSON IPC protocol (`v1`), and core traits (`StateStore`, `PubSubBus`, `FsWatcher`, `CollisionDetector`) |
| `crates/wt-radar-core` | library | Pure-Rust `gix` worktree discovery & diffing, `notify` watcher + adaptive burst debouncer, 4-Tier collision detector + embedded Tree-sitter parsers, RSS ceiling guard |
| `crates/wt-radar-cli` | `wt-radar` | CLI (`status`, `check`, `watch`, `tui`, `prompt`, `mcp`, `init`), `ratatui` dashboard, local NDJSON IPC server/client, Hub gRPC streaming client, `rmcp` MCP server |
| `crates/wt-radar-hub` | `wt-radar-hub` | Stateless `tonic` gRPC hub (`:50051`), `axum` observability server (`:9090`), mTLS/OIDC auth, SQLite/Postgres/Valkey/NATS backends, 60s lease reaper, webhook dispatcher |
| `extensions/vscode` & `extensions/jetbrains` | IDE plugins | Thin UI clients communicating over local NDJSON IPC with zero gRPC dependencies |

---

## 1. Local Engine & IPC Architecture

The local `wt-radar watch` daemon inspects linked Git worktrees directly via `gix` (no `git` CLI subprocesses), reacts to native OS filesystem events, and serves all local consumers (CLI, TUI, shell prompt, MCP agents, and IDE extensions) over a single local Unix domain socket (`$XDG_RUNTIME_DIR/wt-radar.sock` or `$TMPDIR/wt-radar-<user>.sock`) or Windows named pipe (`\\.\pipe\wt-radar`).

```mermaid
flowchart LR
    subgraph Worktrees["Linked Git Worktrees (Local Disk)"]
        WT1["main worktree"]
        WT2["agent-a worktree"]
        WT3["agent-b worktree"]
    end

    subgraph Daemon["wt-radar watch Daemon (< 30 MB RSS, < 1% CPU)"]
        WATCH["notify FsWatcher + AdaptiveDebouncer"]
        GIX["Pure-Rust gix Inspector + Diff Hunks"]
        AST["Tree-sitter AST Extractor"]
        DET["FourTierDetector + PolicyConfig"]
        IPC["NDJSON IPC Server (0600 Socket / Named Pipe)"]
        HUBC["Optional Hub gRPC Client (SaltedHasher)"]
    end

    subgraph Consumers["Local Consumers"]
        CLI["wt-radar status / check / prompt"]
        TUI["wt-radar tui (ratatui)"]
        MCP["wt-radar mcp (rmcp stdio / HTTP)"]
        IDE["VS Code / Cursor / JetBrains"]
    end

    WT1 & WT2 & WT3 --> WATCH
    WATCH --> GIX
    GIX --> AST
    GIX --> DET
    AST --> DET
    DET --> IPC
    DET --> HUBC
    IPC <--> CLI & TUI & MCP & IDE
```

### Adaptive Burst Shedding & Resource Ceilings

During high-churn repository events (`git rebase`, `git checkout`, `npm install`, `cargo clean`), filesystem notifications can spike dramatically. `AdaptiveDebouncer` applies:

1. **Debounce window** (`watcher.debounce_ms`, default `150 ms`) to coalesce rapid editor writes.
2. **Burst throttling** (`watcher.max_burst_events = 256` per `watcher.burst_window_ms = 1000 ms`): when exceeded, the engine sets `degraded_ast = true`, temporarily shedding deep Tree-sitter parsing while continuing fast Tier 1/2/4 checks, then recovers automatically once the burst subsides.
3. **RSS ceiling guard** (`resources.max_rss_mb = 30`): cross-platform RSS monitoring (`mach_task_basic_info` on macOS, `/proc/self/statm` on Linux) prevents unbounded memory growth on 100k+ file monorepos.

---

## 2. 4-Level Collision Detection Engine

Every pair of distinct worktrees sharing a `repo_hash` passes through `FourTierDetector`, evaluating progressively deeper semantic signals:

```mermaid
flowchart TD
    IN["Local WorktreeState vs. Peer WorktreeStates"] --> P{"Same normalized path_hash?"}
    P -- No --> SAFE["No Collision"]
    P -- Yes --> T4{"Matches Tier 4 Critical Asset? (26 built-ins + protected_globs)"}
    T4 -- Yes --> E4["Emit tier4_critical_asset (default: block)"]
    T4 -- No --> T3{"AST enabled & overlapping symbol_hash / signature_hash?"}
    T3 -- Yes --> E3["Emit tier3_ast_semantic (default: warn)"]
    T3 -- No --> T2{"LineRange hunks overlap or within hunk_proximity_lines?"}
    T2 -- Yes --> E2["Emit tier2_hunk (default: warn)"]
    T2 -- No --> E1["Emit tier1_path (default: info)"]
```

- **Tier 1 (`tier1_path`)**: Detects concurrent edits, renames, or deletions to the same normalized repository-relative path.
- **Tier 2 (`tier2_hunk`)**: Computes 1-indexed inclusive `LineRange` hunks against merge-base and detects exact overlaps or edits within `severity.hunk_proximity_lines` (default `5` lines).
- **Tier 3 (`tier3_ast_semantic`)**: Parses changed source files with embedded Tree-sitter grammars (TypeScript, JavaScript, Python, Rust, Go, Java, C++) to extract definitions (functions, methods, structs, classes, interfaces, traits, enums, type aliases, constants, modules, exports) and references/calls into `HashedSymbol` records (`symbol_hash` + `signature_hash`). Catches breaking signature/interface edits even when line numbers do not overlap.
- **Tier 4 (`tier4_critical_asset`)**: Enforces high-priority policy rules over lockfiles, database migrations, IaC manifests, wire contracts, and custom `[[critical_assets.protected_globs]]`, escalating to `block` for Git hooks, CI gates, and MCP agents.

---

## 3. Zero-Code Coordination Sync

When `hub.enabled = true` (or `--hub <url>` is passed), `wt-radar` streams hashed deltas to `wt-radar-hub` over gRPC (`wt_radar.v1.HubSyncService`) while keeping all source code and plaintext metadata strictly local:

```mermaid
sequenceDiagram
    participant DevA as Workstation A (wt-radar)
    participant Hub as wt-radar-hub (:50051)
    participant DevB as Workstation B (wt-radar)

    Note over DevA,DevB: Both share WT_RADAR_SALT locally (Hub never sees salt)
    DevA->>DevA: SaltedHasher (BLAKE3 keyed) hashes repo, path, branch, symbols
    DevA->>DevA: Proto conversion strips local_path, local_branch, local_root, local_name
    DevA->>Hub: StreamSync(SyncDelta{repo_hash, path_hash, hunks, hashed_symbols, lease_ttl_secs=60})
    Hub->>Hub: Upsert StateStore + run cross-workstation matcher on hashes & LineRanges
    Hub-->>DevB: HubBroadcast(CollisionEvent{tier, severity, path_hash, overlapping_ranges})
    DevB->>DevB: Resolve path_hash locally to plaintext file path for IDE/TUI/MCP display
    loop Every heartbeat_interval_secs (20s)
        DevA->>Hub: Heartbeat(repo_hash, worktree_id, lease_ttl_secs=60)
        Hub-->>DevA: HeartbeatAck(lease_expires_at_ms)
    end
```

---

## 4. Enterprise Fleet Mode (`wt-radar-hub`)

In Team Box mode (1–50 developers), a single `wt-radar-hub` instance runs with embedded WAL SQLite or in-memory storage and zero external services. In Enterprise Fleet mode (50–5,000+ developers), stateless `wt-radar-hub` replicas scale horizontally behind a gRPC load balancer:

```mermaid
flowchart LR
    subgraph Clients["Developer Workstations & Agent Sandboxes"]
        C1["wt-radar (mTLS / OIDC)"]
        C2["wt-radar (mTLS / OIDC)"]
        C3["CI Action / Headless Agents"]
    end

    LB["L7 gRPC Load Balancer / Ingress (HTTP/2 :50051)"]

    subgraph Fleet["Kubernetes Multi-AZ wt-radar-hub Fleet (HPA)"]
        H1["wt-radar-hub Pod A (:50051 / :9090)"]
        H2["wt-radar-hub Pod B (:50051 / :9090)"]
        H3["wt-radar-hub Pod C (:50051 / :9090)"]
    end

    subgraph Data["Shared State & Fan-Out"]
        PG["PostgreSQL (Persistent leases & audit)"]
        BUS["Valkey / Redis or NATS (Sub-ms Pub/Sub fan-out)"]
    end

    subgraph Obs["Observability & Alerting"]
        PROM["Prometheus + Grafana (:9090/metrics)"]
        OTEL["OpenTelemetry Collector (OTLP)"]
        HOOKS["Slack / Discord / Mattermost Webhooks"]
    end

    C1 & C2 & C3 --> LB
    LB --> H1 & H2 & H3
    H1 & H2 & H3 <--> PG
    H1 & H2 & H3 <--> BUS
    H1 & H2 & H3 --> PROM & OTEL & HOOKS
```

### Ephemeral Lease Reaper

Every `wt-radar-hub` instance runs a background reaper (`--reaper-interval-secs`, default `5s`) that evicts worktrees whose `60s` lease TTL has elapsed without a `Heartbeat`. On eviction, the hub increments `wt_radar_hub_leases_expired_total` and publishes `BusMessage::WorktreeExpired` across the `PubSubBus` so stale worktrees from sleeping laptops or terminated CI containers vanish automatically.

---

## 5. Local IPC Protocol (`wt-radar-proto/src/ipc.rs`)

Thin IDE extensions and shell tools avoid heavy gRPC runtime dependencies by speaking newline-delimited JSON (NDJSON, `PROTOCOL_VERSION = 1`) over the local daemon socket:

- **Socket Resolution**:
  1. `WT_RADAR_SOCKET` environment variable (if set and non-empty).
  2. Unix: `$XDG_RUNTIME_DIR/wt-radar.sock` or `$TMPDIR/wt-radar-<sanitized_user>.sock` (`chmod 0600`).
  3. Windows: `\\.\pipe\wt-radar`.
- **Requests (`type`)**: `ping`, `get_status`, `check_file`, `subscribe`, `unsubscribe`.
- **Responses (`type`)**: `pong`, `status`, `file_check_result`, `subscribed`, `unsubscribed`, `error`.
- **Server Push Events (`type`)**: `status_update`, `collision_notification`, `collision_resolved`.
