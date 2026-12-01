#!/usr/bin/env bash
# Deploy the Congress Trades pipeline to Cloudflare (Workers + Containers).
#
# The database is PlanetScale Postgres, created on first deploy.
#
# Requirements: Docker (running), Node.js 18+, jq, the PlanetScale CLI (pscale),
# a Cloudflare account on the Workers Paid plan (Containers) and a PlanetScale
# organization.
#
# Usage:
#   PLANETSCALE_ORG=my-org ./deploy.sh [--run-now]
#
# pscale uses PLANETSCALE_SERVICE_TOKEN_ID / PLANETSCALE_SERVICE_TOKEN if set,
# otherwise `pscale auth login`. PS_REGION picks the region (default us-east).
#
# Without CLOUDFLARE_API_TOKEN, wrangler opens a browser to log in.
# RUN_TOKEN (for the manual /run and /status endpoints) is generated if unset.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
CF="$ROOT/cloudflare"
RUN_NOW=false
[[ "${1:-}" == "--run-now" ]] && RUN_NOW=true

need() { command -v "$1" >/dev/null || { echo "error: $1 is required" >&2; exit 1; }; }
need docker
need npx
need curl
need jq
need pscale
docker info >/dev/null 2>&1 || { echo "error: Docker is not running" >&2; exit 1; }

[[ -n "${PLANETSCALE_ORG:-}" ]] || read -rp "PlanetScale organization: " PLANETSCALE_ORG
export PLANETSCALE_ORG
if [[ -z "${PLANETSCALE_SERVICE_TOKEN:-}" ]] && ! pscale org list >/dev/null 2>&1; then
  pscale auth login
fi
RUN_TOKEN="${RUN_TOKEN:-$(openssl rand -hex 24 2>/dev/null || head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')}"

cd "$CF"
echo "==> Installing wrangler"
npm install --silent --no-fund --no-audit

if [[ -z "${CLOUDFLARE_API_TOKEN:-}" ]] && ! npx wrangler whoami >/dev/null 2>&1; then
  npx wrangler login
fi

DB_URL_FILE="$(mktemp)"
trap 'rm -f "$DB_URL_FILE"' EXIT
./planetscale.sh "$DB_URL_FILE"

echo "==> Configuring Hyperdrive"
if [[ -s "$DB_URL_FILE" ]]; then
  DATABASE_URL="$(cat "$DB_URL_FILE")" ./hyperdrive.sh
else
  ./hyperdrive.sh
fi

echo "==> Building container image and deploying Worker"
DEPLOY_LOG="$(npx wrangler deploy 2>&1 | tee /dev/stderr)"
URL="$(grep -oE 'https://[a-zA-Z0-9.-]+\.workers\.dev' <<<"$DEPLOY_LOG" | head -1 || true)"

echo "==> Setting secrets"
if [[ -s "$DB_URL_FILE" ]]; then
  npx wrangler secret put DATABASE_URL < "$DB_URL_FILE"
fi
printf '%s' "$RUN_TOKEN" | npx wrangler secret put RUN_TOKEN


cat <<EOF

Deployed. The pipeline runs daily at 06:17 UTC.

  RUN_TOKEN=$RUN_TOKEN    (keep this; it is not shown again)

Browse the data:  ${URL:-the Worker URL shown in the wrangler deploy output above}
Run a step now:   curl -X POST -H "Authorization: Bearer \$RUN_TOKEN" "${URL:-<worker-url>}/run?cmd=all"
Check progress:   curl -H "Authorization: Bearer \$RUN_TOKEN" "${URL:-<worker-url>}/status"
Logs:             (cd cloudflare && npx wrangler tail)
EOF

if $RUN_NOW; then
  [[ -n "$URL" ]] || read -rp "Worker URL: " URL
  echo "==> Starting first full run"
  curl -fsS -X POST -H "Authorization: Bearer $RUN_TOKEN" "$URL/run?cmd=all"
  echo
fi
