#!/usr/bin/env bash
# End-to-end Docker Compose verification script for wt-radar Team Box stack.
#
# Starts deploy/docker-compose.yml (wt-radar-hub + Prometheus + Grafana), verifies
# /healthz, /readyz, and /metrics on wt-radar-hub:9090, checks Prometheus & Grafana
# health when reachable, and performs graceful teardown on exit.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
COMPOSE_FILE="${COMPOSE_FILE:-${REPO_ROOT}/deploy/docker-compose.yml}"
PROJECT_NAME="${COMPOSE_PROJECT_NAME:-wt-radar-e2e-$$}"
HUB_HTTP_URL="${HUB_HTTP_URL:-http://127.0.0.1:9090}"
PROMETHEUS_URL="${PROMETHEUS_URL:-http://127.0.0.1:9091}"
GRAFANA_URL="${GRAFANA_URL:-http://127.0.0.1:3000}"
STARTUP_TIMEOUT_SECS="${STARTUP_TIMEOUT_SECS:-90}"

log() {
  printf '[e2e-docker-compose] %s\n' "$*"
}

if [[ ! -f "${COMPOSE_FILE}" ]]; then
  echo "ERROR: Compose file not found at '${COMPOSE_FILE}'" >&2
  exit 1
fi

for cmd in docker curl; do
  if ! command -v "${cmd}" >/dev/null 2>&1; then
    echo "ERROR: Required command '${cmd}' not found in PATH." >&2
    exit 1
  fi
done

cleanup() {
  local exit_code=$?
  log "Tearing down Docker Compose stack (${PROJECT_NAME})..."
  docker compose -p "${PROJECT_NAME}" -f "${COMPOSE_FILE}" down --volumes --remove-orphans >/dev/null 2>&1 || true
  exit "${exit_code}"
}
trap cleanup EXIT

wait_for_http() {
  local name="$1"
  local url="$2"
  local deadline=$((SECONDS + STARTUP_TIMEOUT_SECS))

  log "Waiting for ${name} at ${url} (timeout ${STARTUP_TIMEOUT_SECS}s)..."
  while (( SECONDS < deadline )); do
    if curl -fsS --max-time 3 "${url}" >/dev/null 2>&1; then
      log "${name} is healthy."
      return 0
    fi
    sleep 2
  done

  echo "ERROR: Timed out waiting for ${name} at ${url}" >&2
  docker compose -p "${PROJECT_NAME}" -f "${COMPOSE_FILE}" logs --tail=50 >&2 || true
  return 1
}

log "Validating compose configuration: ${COMPOSE_FILE}"
docker compose -p "${PROJECT_NAME}" -f "${COMPOSE_FILE}" config --quiet

log "Starting wt-radar Team Box stack..."
docker compose -p "${PROJECT_NAME}" -f "${COMPOSE_FILE}" up -d --build

wait_for_http "wt-radar-hub /healthz" "${HUB_HTTP_URL}/healthz"
wait_for_http "wt-radar-hub /readyz" "${HUB_HTTP_URL}/readyz"

log "Verifying /metrics Prometheus exposition..."
METRICS_BODY="$(curl -fsS --max-time 5 "${HUB_HTTP_URL}/metrics")"
if ! grep -q "wt_radar_hub_" <<< "${METRICS_BODY}"; then
  echo "ERROR: Expected 'wt_radar_hub_' metrics in ${HUB_HTTP_URL}/metrics output." >&2
  exit 1
fi

log "Verifying /api/v1/cluster JSON summary..."
curl -fsS --max-time 5 "${HUB_HTTP_URL}/api/v1/cluster" | python3 -c "import json, sys; data = json.load(sys.stdin); assert isinstance(data, dict)"

wait_for_http "Prometheus" "${PROMETHEUS_URL}/-/ready"
wait_for_http "Grafana" "${GRAFANA_URL}/api/health"

log "All Team Box endpoints (/healthz, /readyz, /metrics, Prometheus, Grafana) passed."
