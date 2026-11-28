# Self-Hosted Deployment Guide

`wt-radar` scales smoothly from a zero-network solo developer daemon to a multi-AZ Kubernetes fleet coordinating thousands of developers and AI coding agents.

---

## Deployment Profiles at a Glance

| Profile | Scale | Binary / Manifest | Storage & Pub/Sub | Auth |
| :--- | :--- | :--- | :--- | :--- |
| **1. Solo / Local** | 1 dev + parallel agents | `wt-radar watch` (`systemd` / `launchd`) | Local in-memory + Unix socket / Named pipe | OS `0600` socket permissions |
| **2. Team Box** | 1–50 devs | `deploy/docker-compose.yml` | Embedded WAL SQLite or in-memory | Optional mTLS or OIDC |
| **3. Enterprise Fleet** | 50–5,000+ devs | `deploy/helm/wt-radar-hub/` or `deploy/docker-compose.fleet.yml` | PostgreSQL + Valkey/Redis or NATS | mTLS + OIDC/JWKS |
| **4. Air-Gapped** | Any (regulated) | `deploy/helm/wt-radar-hub/values-airgapped.yaml` | Internal Postgres + Valkey/NATS | Mandatory internal PKI mTLS + deny-all egress |

---

## 1. Solo / Local Background Daemon

### Linux (`systemd --user`)

Copy [`docs/systemd/wt-radar.service`](systemd/wt-radar.service) to `~/.config/systemd/user/wt-radar.service`, update `--path` to your repository root, and enable it:

```bash
mkdir -p ~/.config/systemd/user
cp docs/systemd/wt-radar.service ~/.config/systemd/user/wt-radar.service
# Edit ExecStart --path to match your repository path
systemctl --user daemon-reload
systemctl --user enable --now wt-radar.service
systemctl --user status wt-radar.service
```

The unit applies `MemoryHigh=32M`, `MemoryMax=64M`, `CPUQuota=10%`, and `NoNewPrivileges=true`.

### macOS (`launchd`)

Copy [`docs/launchd/dev.wtradar.daemon.plist`](launchd/dev.wtradar.daemon.plist) to `~/Library/LaunchAgents/`, replace `YOUR_USERNAME` and the repository path, and load it:

```bash
cp docs/launchd/dev.wtradar.daemon.plist ~/Library/LaunchAgents/dev.wtradar.daemon.plist
# Edit ProgramArguments repository path
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/dev.wtradar.daemon.plist
launchctl list | grep wtradar
```

Verify the local IPC daemon is responding:

```bash
wt-radar prompt --format plain
wt-radar status
```

---

## 2. Team Box (Docker Compose — 60-Second Setup)

Ideal for small-to-medium teams (1–50 developers) running a single VM or container host with zero external database dependencies.

```bash
docker compose -f deploy/docker-compose.yml up -d
```

What starts up:
- **`wt-radar-hub`**:
  - gRPC `HubSyncService`: `0.0.0.0:50051`
  - HTTP Observability: `0.0.0.0:9090` (`/metrics`, `/healthz`, `/readyz`, `/api/v1/cluster`)
  - Storage: Embedded SQLite (WAL mode) persisted on a Docker volume
- **Prometheus**: `http://localhost:9091` scraping `wt-radar-hub:9090/metrics`
- **Grafana**: `http://localhost:3000` with auto-provisioned Prometheus datasource and the **wt-radar Hub** dashboard (`deploy/grafana/dashboards/wt-radar-hub.json`)

Verify the stack end-to-end:

```bash
bash scripts/e2e-docker-compose.sh
```

Connect developer laptops:

```bash
export WT_RADAR_SALT="$(openssl rand -hex 32)" # Share securely with your team
wt-radar watch --hub http://<team-box-host>:50051
```

---

## 3. Enterprise Fleet (Kubernetes Helm + Postgres + Valkey/NATS)

For high-availability, multi-AZ deployments serving 50–5,000+ developers and headless CI/agent pools:

### Local Fleet Preview (Docker Compose)

Test the full Fleet topology locally (`wt-radar-hub` + `postgres:16-alpine` + `valkey/valkey:8-alpine` + `nats:2-alpine` + Prometheus + Grafana):

```bash
docker compose -f deploy/docker-compose.fleet.yml up -d
```

### Kubernetes Helm Deployment

```bash
helm upgrade --install wt-radar-hub deploy/helm/wt-radar-hub \
  --namespace wt-radar --create-namespace \
  --set hub.mode=fleet \
  --set hub.storage=postgres \
  --set hub.pubsub=redis \
  --set hub.authMode=oidc \
  --set oidc.issuer="https://idp.example.com" \
  --set oidc.audience="wt-radar-hub" \
  --set oidc.jwksUrl="https://idp.example.com/.well-known/jwks.json"
```

Key chart capabilities (`deploy/helm/wt-radar-hub/`):
- **HorizontalPodAutoscaler (`hpa.yaml`)** + **PodDisruptionBudget (`pdb.yaml`)** with Multi-AZ topology spread / pod anti-affinity.
- **Hardened Pods**: `runAsNonRoot: true` (UID `65532`), `readOnlyRootFilesystem: true`, `allowPrivilegeEscalation: false`, `capabilities.drop: ["ALL"]`.
- **Health Probes**: HTTP `livenessProbe` on `/healthz:9090` and `readinessProbe` on `/readyz:9090` (verifies database/store reachability).
- **Prometheus Operator**: Optional `ServiceMonitor` (`servicemonitor.yaml`) scraping `:9090/metrics`.

---

## 4. Air-Gapped / Regulated Environments

1. Mirror the signed multi-arch distroless OCI image to your internal registry and record its immutable `@sha256:...` digest:
   ```bash
   cosign verify ghcr.io/wt-radar/wt-radar-hub:1.0.0 \
     --certificate-identity-regexp="^https://github.com/wt-radar/wt-radar/\.github/workflows/release\.yml@" \
     --certificate-oidc-issuer="https://token.actions.githubusercontent.com"
   ```
2. Provision an internal PKI Kubernetes Secret containing `server.crt`, `server.key`, and `ca.crt`.
3. Install using the hardened air-gapped values profile:
   ```bash
   helm upgrade --install wt-radar-hub deploy/helm/wt-radar-hub \
     --namespace wt-radar --create-namespace \
     -f deploy/helm/wt-radar-hub/values-airgapped.yaml
   ```

`values-airgapped.yaml` pins the internal registry, enforces `--auth-mode mtls`, disables external webhook egress, and applies a Kubernetes `NetworkPolicy` permitting traffic only to internal ingress and your private Postgres/Valkey/NATS CIDR.

---

## 5. `wt-radar-hub` Configuration Reference

All CLI flags have matching `WT_RADAR_HUB_*` environment variables:

| CLI Flag | Env Variable | Default | Description |
| :--- | :--- | :--- | :--- |
| `--grpc-addr` | `WT_RADAR_HUB_GRPC_ADDR` | `0.0.0.0:50051` | gRPC `HubSyncService` bind address |
| `--http-addr` | `WT_RADAR_HUB_HTTP_ADDR` | `0.0.0.0:9090` | HTTP `/metrics`, `/healthz`, `/readyz`, `/api/v1/cluster` bind address |
| `--mode` | `WT_RADAR_HUB_MODE` | `team` | Operating profile: `team` or `fleet` |
| `--storage` | `WT_RADAR_HUB_STORAGE` | `memory` | State backend: `memory`, `sqlite`, or `postgres` |
| `--sqlite-path` | `WT_RADAR_HUB_SQLITE_PATH` | — | Path to SQLite WAL database when `--storage sqlite` |
| `--database-url` | `WT_RADAR_HUB_DATABASE_URL` | — | PostgreSQL connection string when `--storage postgres` |
| `--pubsub` | `WT_RADAR_HUB_PUBSUB` | `memory` | Pub/Sub fan-out backend: `memory`, `redis` (Valkey/Redis), or `nats` |
| `--redis-url` | `WT_RADAR_HUB_REDIS_URL` | — | Valkey/Redis connection URL when `--pubsub redis` |
| `--nats-url` | `WT_RADAR_HUB_NATS_URL` | — | NATS server URL when `--pubsub nats` |
| `--lease-ttl-secs` | `WT_RADAR_HUB_LEASE_TTL_SECS` | `60` | Default worktree lease TTL in seconds |
| `--reaper-interval-secs` | `WT_RADAR_HUB_REAPER_INTERVAL_SECS` | `5` | Background lease expiration sweep interval |
| `--auth-mode` | `WT_RADAR_HUB_AUTH_MODE` | `none` | Authentication mode: `none`, `mtls`, or `oidc` |
| `--tls-cert` / `--tls-key` / `--tls-client-ca` | `WT_RADAR_HUB_TLS_*` | — | PEM certificate paths for TLS / mTLS |
| `--oidc-issuer` / `--oidc-audience` / `--oidc-jwks-url` | `WT_RADAR_HUB_OIDC_*` | — | OIDC JWT verification parameters |
| `--webhook-slack` / `--webhook-discord` / `--webhook-mattermost` | `WT_RADAR_HUB_WEBHOOK_*` | — | Optional deduplicated collision webhook endpoints |
| `--log-format` | `WT_RADAR_HUB_LOG_FORMAT` | `json` | Structured logging format: `json` or `pretty` |
| `--otlp-endpoint` | `WT_RADAR_HUB_OTLP_ENDPOINT` | — | Optional OpenTelemetry OTLP trace exporter endpoint |

---

## 6. Observability & Prometheus Metrics

`wt-radar-hub` exposes standard Prometheus metrics on `:9090/metrics`:

- `wt_radar_hub_active_worktrees` — Gauge of live non-expired worktree leases.
- `wt_radar_hub_active_streams` — Gauge of active bidirectional `StreamSync` gRPC streams.
- `wt_radar_hub_collisions_total{tier,severity}` — Counter of detected cross-workstation collisions by tier and severity.
- `wt_radar_hub_sync_deltas_total` — Counter of processed `SyncDelta` messages.
- `wt_radar_hub_sync_latency_seconds` — Histogram of delta processing & collision matching latency.
- `wt_radar_hub_leases_expired_total` — Counter of stale worktree leases evicted by the reaper.
- `wt_radar_hub_webhook_deliveries_total{provider,status}` — Counter of webhook dispatch outcomes (`slack`, `discord`, `mattermost`).
