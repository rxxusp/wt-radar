# `.wtradar.toml` Policy-as-Code Reference

Commit `.wtradar.toml` at your repository root to define collision severities, Tier 4 protected assets, watcher burst throttling, resource ceilings, optional Hub sync parameters, AST language toggles, and Git hook/CI enforcement.

This reference mirrors the frozen schema in [`crates/wt-radar-proto/src/policy.rs`](../crates/wt-radar-proto/src/policy.rs). Generate a starter file with `wt-radar init`.

---

## Top-Level Key

| Key | Type | Default | Constraints |
| :--- | :--- | :---: | :--- |
| `version` | `u32` | `1` | Must be `>= 1` (`POLICY_SCHEMA_VERSION = 1`). |

---

## `[severity]`

Maps each collision tier to an enforcement severity (`"info"`, `"warn"`, or `"block"`) and configures Tier 2 hunk proximity.

| Key | Type | Default | Description |
| :--- | :--- | :---: | :--- |
| `tier1_path` | `Severity` | `"info"` | Severity when two worktrees touch the same normalized file path. |
| `tier2_hunk` | `Severity` | `"warn"` | Severity when diff hunks overlap or fall within `hunk_proximity_lines`. |
| `tier3_ast_semantic` | `Severity` | `"warn"` | Severity when AST symbols/signatures collide across worktrees. |
| `tier4_critical_asset` | `Severity` | `"block"` | Default severity for Tier 4 critical assets (unless overridden per rule). |
| `hunk_proximity_lines` | `u32` | `5` | Adjacent line radius around a diff hunk treated as a Tier 2 collision. |

```toml
[severity]
tier1_path = "info"
tier2_hunk = "warn"
tier3_ast_semantic = "warn"
tier4_critical_asset = "block"
hunk_proximity_lines = 5
```

---

## `[critical_assets]`

Configures Tier 4 high-blast-radius assets. Custom `[[critical_assets.protected_globs]]` entries are evaluated **before** built-in rules so you can override severity or add domain-specific patterns.

| Key | Type | Default | Description |
| :--- | :--- | :---: | :--- |
| `enable_builtins` | `bool` | `true` | Enable the 26 built-in rules for lockfiles, DB migrations, IaC, and wire schemas. |
| `protected_globs` | `Array<ProtectedRule>` | `[]` | Custom glob rules (evaluated in order before built-ins). |

### `[[critical_assets.protected_globs]]` Fields

| Key | Type | Default | Description |
| :--- | :--- | :---: | :--- |
| `id` | `string` | _required_ | Unique rule identifier reported in CLI/SARIF/MCP output. |
| `pattern` | `string` | _required_ | Valid `globset` pattern matched against POSIX-normalized relative paths. |
| `severity` | `Severity` | `"block"` | `"info"`, `"warn"`, or `"block"`. |
| `reason` | `string` (optional) | `null` | Human/agent explanation surfaced in collision guidance. |

```toml
[critical_assets]
enable_builtins = true

[[critical_assets.protected_globs]]
id = "proto-contracts"
pattern = "crates/wt-radar-proto/proto/**/*.proto"
severity = "block"
reason = "Frozen wire protocol definitions require coordinated review across tracks."
```

### Built-In Critical Asset Rules (`enable_builtins = true`)

All 26 built-in rules default to `severity = "block"`:

| Category | Rule ID | Glob Pattern |
| :--- | :--- | :--- |
| **Lockfiles** | `builtin:lockfile:cargo` | `**/Cargo.lock` |
| | `builtin:lockfile:npm` | `**/package-lock.json` |
| | `builtin:lockfile:yarn` | `**/yarn.lock` |
| | `builtin:lockfile:pnpm` | `**/pnpm-lock.yaml` |
| | `builtin:lockfile:poetry` | `**/poetry.lock` |
| | `builtin:lockfile:uv` | `**/uv.lock` |
| | `builtin:lockfile:go` | `**/go.sum` |
| | `builtin:lockfile:gem` | `**/Gemfile.lock` |
| | `builtin:lockfile:composer` | `**/composer.lock` |
| | `builtin:lockfile:flake` | `**/flake.lock` |
| **DB Migrations & Schemas** | `builtin:migration:dir` | `**/migrations/**` |
| | `builtin:migration:prisma` | `**/prisma/migrations/**` |
| | `builtin:migration:alembic` | `**/alembic/versions/**` |
| | `builtin:migration:rails` | `**/db/schema.rb` |
| **IaC & Deployment** | `builtin:iac:terraform` | `**/*.tf` |
| | `builtin:iac:tfvars` | `**/*.tfvars` |
| | `builtin:iac:terragrunt` | `**/terragrunt.hcl` |
| | `builtin:iac:helm-chart` | `**/Chart.yaml` |
| | `builtin:iac:helm-values` | `**/helm/**/values*.yaml` |
| | `builtin:iac:k8s` | `**/k8s/**/*.yaml` |
| | `builtin:iac:dockerfile` | `**/Dockerfile*` |
| | `builtin:iac:compose` | `**/docker-compose*.y*ml` |
| **API & Wire Contracts** | `builtin:schema:proto` | `**/*.proto` |
| | `builtin:schema:openapi-yaml` | `**/openapi*.yaml` |
| | `builtin:schema:openapi-json` | `**/openapi*.json` |
| | `builtin:schema:graphql` | `**/schema.graphql` |

---

## `[watcher]`

Controls native filesystem watcher debouncing, burst shedding, and ignored paths.

| Key | Type | Default | Constraints |
| :--- | :--- | :---: | :--- |
| `debounce_ms` | `u64` | `150` | Coalesce window for rapid editor saves (ms). |
| `max_burst_events` | `usize` | `256` | Must be `> 0`. Events exceeding this in `burst_window_ms` trigger adaptive AST shedding. |
| `burst_window_ms` | `u64` | `1000` | Sliding window for burst rate evaluation (ms). |
| `ignore_globs` | `Array<string>` | `[".git/**", "target/**", "node_modules/**", "dist/**", "build/**", ".wt-radar/**", "*.swp", ".DS_Store"]` | Every entry must compile as a valid `globset` glob. |

---

## `[resources]`

Enforces hard local daemon resource ceilings so `wt-radar watch` stays invisible on developer machines.

| Key | Type | Default | Constraints |
| :--- | :--- | :---: | :--- |
| `max_rss_mb` | `u32` | `30` | Must be `> 0`. Soft/hard RSS memory ceiling in MiB. |
| `max_cpu_percent` | `f32` | `1.0` | Must be in `(0.0, 100.0]`. Target steady-state CPU budget. |
| `max_tracked_files` | `usize` | `10000` | Maximum concurrently tracked dirty files per worktree. |
| `max_file_size_bytes` | `u64` | `1048576` | Skip deep AST/diff parsing on files larger than 1 MiB. |

---

## `[hub]` and `[hub.auth]`

Configures optional zero-code team synchronization against `wt-radar-hub`.

| Key | Type | Default | Constraints |
| :--- | :--- | :---: | :--- |
| `enabled` | `bool` | `false` | Enables gRPC `StreamSync` + `Heartbeat`. |
| `endpoint` | `string` (optional) | `null` | **Required and non-empty when `hub.enabled = true`** (e.g., `"https://hub.internal:50051"`). |
| `lease_ttl_secs` | `u32` | `60` | Must be `>= 10`. Ephemeral worktree lease duration on the hub. |
| `heartbeat_interval_secs` | `u32` | `20` | Must be `> 0` and strictly `< lease_ttl_secs`. |
| `reconnect_backoff_ms` | `u64` | `500` | Initial exponential reconnect backoff (ms). |
| `max_reconnect_backoff_ms` | `u64` | `30000` | Cap on reconnect backoff (ms). |
| `salt_env_var` | `string` | `"WT_RADAR_SALT"` | Env var supplying the organization BLAKE3 salt. |

### `[hub.auth]`

| Key | Type | Default | Description |
| :--- | :--- | :---: | :--- |
| `ca_cert_path` | `string` (optional) | `null` | Custom PEM root CA certificate for TLS/mTLS verification. |
| `client_cert_path` | `string` (optional) | `null` | Client PEM certificate for mTLS. |
| `client_key_path` | `string` (optional) | `null` | Client PEM private key for mTLS. |
| `oidc_issuer_url` | `string` (optional) | `null` | Expected OIDC issuer URL. |
| `oidc_audience` | `string` (optional) | `null` | Expected OIDC audience (`aud`). |
| `oidc_token_env_var` | `string` | `"WT_RADAR_OIDC_TOKEN"` | Env var holding the Bearer JWT sent on gRPC calls. |

---

## `[ast]` and `[ast.languages]`

Toggles Tier 3 Tree-sitter semantic analysis globally or per language.

| Key | Type | Default |
| :--- | :--- | :---: |
| `ast.enabled` | `bool` | `true` |
| `ast.languages.rust` | `bool` | `true` |
| `ast.languages.typescript` | `bool` | `true` |
| `ast.languages.javascript` | `bool` | `true` |
| `ast.languages.python` | `bool` | `true` |
| `ast.languages.go` | `bool` | `true` |
| `ast.languages.java` | `bool` | `true` |
| `ast.languages.kotlin` | `bool` | `true` |

> **Note**: `wt-radar-core` embeds Tree-sitter grammars for Rust, TypeScript, JavaScript, Python, Go, Java, and C++ (with the `kotlin` policy flag reserved for the Kotlin grammar module).

---

## `[hooks]`

Controls Git pre-commit/pre-push hooks and CI fail-on gating.

| Key | Type | Default | Description |
| :--- | :--- | :---: | :--- |
| `block_on_severity` | `Severity` | `"block"` | Minimum severity (`"info"`, `"warn"`, `"block"`) that causes hooks/gates to exit non-zero. |
| `allow_bypass_env` | `string` | `"WT_RADAR_BYPASS"` | Setting this env var to a truthy value (`1`/`true`) bypasses local hook blocking for emergencies. |

> **Note**: the `[hooks]` keys are parsed and validated but are **not yet consumed** by `wt-radar hook`. The managed `pre-commit` hook bakes its threshold in at install time (`wt-radar hook install --fail-on <severity>`) and is bypassed with `WT_RADAR_SKIP_HOOK=1`, as described below.

### Commit-time enforcement with `wt-radar hook`

`wt-radar status --fail-on <info|warn|block>` exits `2` when any collision meets or exceeds the given severity (and `0` otherwise), so it can gate commits, pushes, or CI jobs directly. The opt-in hook manager wires it into Git for you:

| Command | Effect |
| :--- | :--- |
| `wt-radar hook install [--path <dir>] [--fail-on info\|warn\|block] [--force]` | Creates `pre-commit` (`#!/bin/sh`, mode `0755` on Unix) or appends a managed block to an existing hook. Default `--fail-on block`. Idempotent; `--force` replaces the managed block (e.g. `block` → `warn`). |
| `wt-radar hook uninstall [--path <dir>]` | Removes only the managed block. Deletes `pre-commit` only if nothing but blank lines / a bare shebang remains; otherwise your hook is written back intact. |
| `wt-radar hook status [--path <dir>] [--json]` | Reports `installed`, the resolved `hook_path` / `hooks_dir`, whether `core_hooks_path` is in effect, and the configured `fail_on`. |

Hook location (pure-Rust `gix`, no `git` subprocess): Git config `core.hooksPath` if set (relative paths resolve against the main worktree root), otherwise `<common .git dir>/hooks` — the single directory Git uses for **all** linked worktrees.

Managed block written to `pre-commit`:

```sh
# BEGIN wt-radar pre-commit hook
if [ "${WT_RADAR_SKIP_HOOK:-0}" != "1" ]; then
  wt-radar status --fail-on block || exit $?
fi
# END wt-radar pre-commit hook
```

Bypass a single commit with `WT_RADAR_SKIP_HOOK=1 git commit ...` (or Git's own `git commit --no-verify`).

---

## Validation Rules Summary

`PolicyConfig::validate()` rejects configurations that violate any of:
- `version == 0`
- `resources.max_rss_mb == 0`
- `resources.max_cpu_percent <= 0.0` or `> 100.0`
- `hub.lease_ttl_secs < 10`
- `hub.heartbeat_interval_secs == 0` or `>= hub.lease_ttl_secs`
- `hub.enabled == true` with missing or blank `hub.endpoint`
- `watcher.max_burst_events == 0`
- Any invalid `globset` syntax in `critical_assets.protected_globs` or `watcher.ignore_globs`
