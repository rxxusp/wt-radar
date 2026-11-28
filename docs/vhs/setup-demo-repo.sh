#!/usr/bin/env bash
# Seeds a disposable demo repository with 3 linked worktrees (acme-billing, claude, cursor)
# and parallel "AI agent" edits that trigger Tier 1-4 collisions. Used by the VHS tapes
# in docs/vhs/ to render docs/assets/*.gif against real wt-radar output.
#
# Usage: docs/vhs/setup-demo-repo.sh [DEMO_ROOT]   (default: ${TMPDIR:-/tmp}/wt-radar-demo)
# Prints the agent-b worktree path on stdout.

set -euo pipefail

DEMO_ROOT="${1:-${TMPDIR:-/tmp}/wt-radar-demo}"
MAIN_WT="${DEMO_ROOT}/acme-billing"
AGENT_A_WT="${DEMO_ROOT}/claude"
AGENT_B_WT="${DEMO_ROOT}/cursor"

rm -rf "${DEMO_ROOT}"
mkdir -p "${MAIN_WT}/src" "${MAIN_WT}/config" "${MAIN_WT}/db/migrations"

git -C "${MAIN_WT}" init -q -b main
git -C "${MAIN_WT}" config user.name "wt-radar-demo"
git -C "${MAIN_WT}" config user.email "demo@wt-radar.dev"

cat > "${MAIN_WT}/.wtradar.toml" <<'EOF'
version = 1

[severity]
tier1_path = "info"
tier2_hunk = "warn"
tier3_ast_semantic = "warn"
tier4_critical_asset = "block"
hunk_proximity_lines = 5

[critical_assets]
enable_builtins = true

[ast]
enabled = true
EOF

cat > "${MAIN_WT}/config/routes.txt" <<'EOF'
# Service routing table
/healthz -> ok
/readyz -> ready
/v1/orders -> orders_handler
/v1/invoices -> invoices_handler
/v1/customers -> customers_handler
* -> not_found
EOF

cat > "${MAIN_WT}/src/billing.ts" <<'EOF'
export interface InvoiceInput {
  accountId: string;
  amountCents: number;
}

export function calculateInvoiceTotal(input: InvoiceInput): number {
  const tax = Math.round(input.amountCents * 0.08);
  return input.amountCents + tax;
}

export function buildReceipt(accountId: string, amountCents: number): string {
  const total = calculateInvoiceTotal({ accountId, amountCents });
  return `${accountId}:${total}`;
}
EOF

cat > "${MAIN_WT}/db/migrations/001_init.sql" <<'EOF'
CREATE TABLE accounts (
    id UUID PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
EOF

git -C "${MAIN_WT}" add .
git -C "${MAIN_WT}" commit -q -m "chore: seed baseline"
git -C "${MAIN_WT}" worktree add -q -b feat/agent-a-claude "${AGENT_A_WT}" main
git -C "${MAIN_WT}" worktree add -q -b feat/agent-b-cursor "${AGENT_B_WT}" main

# Tier 2: overlapping hunks in a non-AST route table
sed -i.bak 's/orders_handler/orders_v2_handler/' "${AGENT_A_WT}/config/routes.txt"
sed -i.bak 's/invoices_handler/invoices_v2_handler/' "${AGENT_B_WT}/config/routes.txt"
rm -f "${AGENT_A_WT}/config/routes.txt.bak" "${AGENT_B_WT}/config/routes.txt.bak"

# Tier 3: Agent A changes calculateInvoiceTotal's signature, Agent B edits a caller
cat > "${AGENT_A_WT}/src/billing.ts" <<'EOF'
export interface InvoiceInput {
  accountId: string;
  amountCents: number;
  currency: "USD" | "EUR";
}

export function calculateInvoiceTotal(input: InvoiceInput, taxRate: number): number {
  const tax = Math.round(input.amountCents * taxRate);
  return input.amountCents + tax;
}

export function buildReceipt(accountId: string, amountCents: number): string {
  const total = calculateInvoiceTotal({ accountId, amountCents, currency: "USD" }, 0.08);
  return `${accountId}:${total}`;
}
EOF

cat > "${AGENT_B_WT}/src/billing.ts" <<'EOF'
export interface InvoiceInput {
  accountId: string;
  amountCents: number;
}

export function calculateInvoiceTotal(input: InvoiceInput): number {
  const tax = Math.round(input.amountCents * 0.08);
  return input.amountCents + tax;
}

export function buildReceipt(accountId: string, amountCents: number): string {
  const total = calculateInvoiceTotal({ accountId, amountCents });
  return `RECEIPT(${accountId})=${total}`;
}
EOF

# Tier 4: concurrent edits to the same DB migration
printf "\nALTER TABLE accounts ADD COLUMN tier TEXT DEFAULT 'free';\n" >> "${AGENT_A_WT}/db/migrations/001_init.sql"
printf "\nALTER TABLE accounts ADD COLUMN org_id UUID;\n" >> "${AGENT_B_WT}/db/migrations/001_init.sql"

echo "${AGENT_B_WT}"
