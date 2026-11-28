#!/usr/bin/env bash
set -euo pipefail

# Companion GitHub Action entrypoint for wt-radar pre-merge collision risk checks.
# Runs `wt-radar status --sarif`, evaluates configured fail-on-severity threshold,
# emits GitHub Action outputs & Job Summary, and optionally posts/updates a PR comment.

SCAN_PATH="${INPUT_PATH:-.}"
FAIL_ON_SEVERITY="${INPUT_FAIL_ON_SEVERITY:-block}"
HUB_URL="${INPUT_HUB_URL:-}"
SARIF_FILE="${INPUT_SARIF_FILE:-wt-radar.sarif}"
COMMENT_PR="${INPUT_COMMENT_PR:-true}"
WT_RADAR_VERSION="${INPUT_WT_RADAR_VERSION:-1.0.0}"
WT_RADAR_BIN="${INPUT_WT_RADAR_BIN:-}"

case "${FAIL_ON_SEVERITY}" in
  info|warn|block) ;;
  *)
    echo "::error::Invalid fail-on-severity '${FAIL_ON_SEVERITY}'. Expected one of: info, warn, block." >&2
    exit 2
    ;;
esac

resolve_binary() {
  if [[ -n "${WT_RADAR_BIN}" ]]; then
    if [[ -x "${WT_RADAR_BIN}" ]]; then
      echo "${WT_RADAR_BIN}"
      return 0
    fi
    echo "::error::Configured wt-radar-bin '${WT_RADAR_BIN}' is not executable." >&2
    return 1
  fi

  if command -v wt-radar >/dev/null 2>&1; then
    command -v wt-radar
    return 0
  fi

  if [[ -x "./target/release/wt-radar" ]]; then
    echo "./target/release/wt-radar"
    return 0
  fi

  local os arch target url tmp_dir
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    linux:x86_64) target="x86_64-unknown-linux-gnu" ;;
    linux:aarch64|linux:arm64) target="aarch64-unknown-linux-gnu" ;;
    darwin:arm64|darwin:aarch64) target="aarch64-apple-darwin" ;;
    darwin:x86_64) target="x86_64-apple-darwin" ;;
    *)
      echo "::error::Unsupported platform ${os}/${arch} for automatic wt-radar download." >&2
      return 1
      ;;
  esac

  tmp_dir="$(mktemp -d)"
  url="https://github.com/wt-radar/wt-radar/releases/download/v${WT_RADAR_VERSION}/wt-radar-cli-${target}.tar.xz"
  echo "Downloading wt-radar v${WT_RADAR_VERSION} from ${url}..." >&2
  curl -fsSL "${url}" | tar -xJf - -C "${tmp_dir}"
  local found
  found="$(find "${tmp_dir}" -type f -name wt-radar -perm -111 | head -n 1)"
  if [[ -z "${found}" ]]; then
    echo "::error::wt-radar binary not found inside release archive." >&2
    return 1
  fi
  echo "${found}"
}

BIN="$(resolve_binary)"
mkdir -p "$(dirname "${SARIF_FILE}")"

CMD=("${BIN}" status --path "${SCAN_PATH}" --sarif --fail-on "${FAIL_ON_SEVERITY}")
if [[ -n "${HUB_URL}" ]]; then
  CMD+=(--hub "${HUB_URL}")
fi

echo "Running: ${CMD[*]}"
CLI_EXIT=0
"${CMD[@]}" > "${SARIF_FILE}" || CLI_EXIT=$?

if [[ ! -s "${SARIF_FILE}" ]]; then
  # Emit valid empty SARIF 2.1.0 fallback if the CLI exited before writing stdout.
  cat > "${SARIF_FILE}" <<'EOF'
{
  "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
  "version": "2.1.0",
  "runs": [
    {
      "tool": {
        "driver": {
          "name": "wt-radar",
          "version": "1.0.0",
          "rules": []
        }
      },
      "results": []
    }
  ]
}
EOF
fi

SUMMARY_MD="$(mktemp)"
EVAL_JSON="$(mktemp)"
trap 'rm -f "${SUMMARY_MD}" "${EVAL_JSON}"' EXIT

python3 - "${SARIF_FILE}" "${FAIL_ON_SEVERITY}" "${CLI_EXIT}" "${SUMMARY_MD}" "${EVAL_JSON}" <<'PYEOF'
import json
import sys

sarif_path, threshold, cli_exit_str, summary_md_path, eval_json_path = sys.argv[1:6]
cli_exit = int(cli_exit_str)

with open(sarif_path, "r", encoding="utf-8") as fh:
    sarif = json.load(fh)

runs = sarif.get("runs") or []
results = []
for run in runs:
    results.extend(run.get("results") or [])

level_to_sev = {
    "error": "block",
    "warning": "warn",
    "note": "info",
    "none": "info",
}
sev_rank = {"none": 0, "info": 1, "warn": 2, "block": 3}

counts = {"block": 0, "warn": 0, "info": 0}
max_sev = "none"
rows = []

for res in results:
    props = res.get("properties") or {}
    sev = str(props.get("severity") or level_to_sev.get(res.get("level", "note"), "info")).lower()
    if sev not in counts:
        sev = "info"
    counts[sev] += 1
    if sev_rank[sev] > sev_rank[max_sev]:
        max_sev = sev

    rule_id = res.get("ruleId") or props.get("tier") or "wt-radar"
    message = (res.get("message") or {}).get("text") or "Collision detected"
    uri = "-"
    lines = "-"
    locs = res.get("locations") or []
    if locs:
        phys = (locs[0].get("physicalLocation") or {})
        uri = (phys.get("artifactLocation") or {}).get("uri") or "-"
        region = phys.get("region") or {}
        start = region.get("startLine")
        end = region.get("endLine")
        if start and end:
            lines = f"L{start}-L{end}" if start != end else f"L{start}"
        elif start:
            lines = f"L{start}"

    badge = {"block": "BLOCK", "warn": "WARN", "info": "INFO"}[sev]
    safe_msg = message.replace("|", "\\|").replace("\n", " ")
    safe_uri = uri.replace("|", "\\|")
    rows.append((sev_rank[sev], f"| **{badge}** | `{rule_id}` | `{safe_uri}` ({lines}) | {safe_msg} |"))

rows.sort(key=lambda item: item[0], reverse=True)

total = len(results)
threshold_exceeded = sev_rank[max_sev] >= sev_rank[threshold]
should_fail = threshold_exceeded or (cli_exit != 0 and total > 0)
effective_exit = 1 if should_fail else 0

marker = "<!-- wt-radar-pr-comment -->"
status_line = (
    f"Threshold `{threshold}` exceeded (max severity: `{max_sev}`)"
    if should_fail
    else f"Passed threshold `{threshold}` (max severity: `{max_sev}`)"
)

md_lines = [
    marker,
    "### wt-radar Collision Risk Report",
    "",
    f"- **Status:** {status_line}",
    f"- **Collisions:** `{total}` total (`{counts['block']}` block, `{counts['warn']}` warn, `{counts['info']}` info)",
    "",
]

if rows:
    md_lines.extend([
        "| Severity | Rule / Tier | Location | Details |",
        "| :--- | :--- | :--- | :--- |",
    ])
    for _, row in rows[:50]:
        md_lines.append(row)
    if len(rows) > 50:
        md_lines.append(f"\n_Showing top 50 of {len(rows)} collisions. See uploaded SARIF report for full details._")
else:
    md_lines.append("No cross-worktree collisions detected.")

with open(summary_md_path, "w", encoding="utf-8") as fh:
    fh.write("\n".join(md_lines) + "\n")

with open(eval_json_path, "w", encoding="utf-8") as fh:
    json.dump(
        {
            "collision_count": total,
            "max_severity": max_sev,
            "should_fail": should_fail,
            "exit_code": effective_exit,
        },
        fh,
    )
PYEOF

COLLISION_COUNT="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["collision_count"])' "${EVAL_JSON}")"
MAX_SEVERITY="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["max_severity"])' "${EVAL_JSON}")"
SHOULD_FAIL="$(python3 -c 'import json,sys; print("true" if json.load(open(sys.argv[1]))["should_fail"] else "false")' "${EVAL_JSON}")"
EXIT_CODE="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["exit_code"])' "${EVAL_JSON}")"

if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  {
    echo "sarif_file=${SARIF_FILE}"
    echo "sarif_exists=true"
    echo "collision_count=${COLLISION_COUNT}"
    echo "max_severity=${MAX_SEVERITY}"
    echo "should_fail=${SHOULD_FAIL}"
    echo "exit_code=${EXIT_CODE}"
  } >> "${GITHUB_OUTPUT}"
fi

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  cat "${SUMMARY_MD}" >> "${GITHUB_STEP_SUMMARY}"
fi

cat "${SUMMARY_MD}"

# Optionally post or update a concise PR summary comment
if [[ "${COMMENT_PR}" == "true" && -n "${GITHUB_TOKEN:-}" && -n "${GITHUB_EVENT_PATH:-}" && -f "${GITHUB_EVENT_PATH}" ]]; then
  PR_NUMBER="$(python3 - "${GITHUB_EVENT_PATH}" <<'PYEOF'
import json, sys
try:
    ev = json.load(open(sys.argv[1], encoding="utf-8"))
    pr = ev.get("pull_request") or {}
    num = pr.get("number") or ev.get("number") or ""
    print(num)
except Exception:
    print("")
PYEOF
)"
  if [[ -n "${PR_NUMBER}" && -n "${GITHUB_REPOSITORY:-}" ]]; then
    API_URL="${GITHUB_API_URL:-https://api.github.com}"
    COMMENTS_URL="${API_URL}/repos/${GITHUB_REPOSITORY}/issues/${PR_NUMBER}/comments"
    EXISTING_ID="$(curl -fsSL \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" \
      -H "Accept: application/vnd.github+json" \
      "${COMMENTS_URL}?per_page=100" | python3 -c '
import json, sys
marker = "<!-- wt-radar-pr-comment -->"
try:
    comments = json.load(sys.stdin)
    for c in comments:
        if marker in (c.get("body") or ""):
            print(c.get("id", ""))
            break
except Exception:
    pass
' || true)"

    PAYLOAD="$(python3 -c 'import json,sys; print(json.dumps({"body": open(sys.argv[1], encoding="utf-8").read()}))' "${SUMMARY_MD}")"
    if [[ -n "${EXISTING_ID}" ]]; then
      curl -fsSL -X PATCH \
        -H "Authorization: Bearer ${GITHUB_TOKEN}" \
        -H "Accept: application/vnd.github+json" \
        -H "Content-Type: application/json" \
        -d "${PAYLOAD}" \
        "${API_URL}/repos/${GITHUB_REPOSITORY}/issues/comments/${EXISTING_ID}" >/dev/null || \
        echo "::warning::Failed to update PR comment #${EXISTING_ID}."
    else
      curl -fsSL -X POST \
        -H "Authorization: Bearer ${GITHUB_TOKEN}" \
        -H "Accept: application/vnd.github+json" \
        -H "Content-Type: application/json" \
        -d "${PAYLOAD}" \
        "${COMMENTS_URL}" >/dev/null || \
        echo "::warning::Failed to post PR comment on PR #${PR_NUMBER}."
    fi
  fi
fi
