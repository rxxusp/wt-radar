# wt-radar Container Images

Both images use multi-stage Rust release builds copied onto `gcr.io/distroless/cc-debian12:nonroot` (UID `65532`, no shell, no package manager) for minimal image size and attack surface.

## Build Commands (Run from Repository Root)

```bash
# Coordination Hub (gRPC :50051, HTTP metrics/health :9090)
docker build -f deploy/docker/Dockerfile.hub -t ghcr.io/wt-radar/wt-radar-hub:1.0.0 .

# CLI / CI Sidecar / MCP Server
docker build -f deploy/docker/Dockerfile.cli -t ghcr.io/wt-radar/wt-radar:1.0.0 .
```

## Multi-Arch Buildx (linux/amd64 + linux/arm64)

```bash
docker buildx build \
  --platform linux/amd64,linux/arm64 \
  -f deploy/docker/Dockerfile.hub \
  -t ghcr.io/wt-radar/wt-radar-hub:1.0.0 \
  --push .
```

## Runtime Notes

- **Non-root UID**: Both containers run as `65532:65532`. Mounted host volumes for SQLite persistence (`/var/lib/wt-radar`) must be writable by UID `65532` (or use Docker named volumes / Kubernetes `fsGroup: 65532`).
- **Distroless Probes**: Because distroless intentionally omits `sh` and `curl`, use HTTP probes (`GET :9090/healthz` and `GET :9090/readyz`) from Kubernetes, a load balancer, or an external monitor rather than in-container shell healthchecks.
- **Air-Gapped Pinning**: Pin images by immutable SHA-256 digest in `deploy/helm/wt-radar-hub/values-airgapped.yaml`.
