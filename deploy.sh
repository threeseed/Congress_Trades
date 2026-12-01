#!/usr/bin/env bash
# Deploy Congress Trades to Cloudflare: D1 database, Worker (UI + API + daily
# cron) and the pipeline Container.
#
# Requirements: Docker (running), Node.js 18+, jq, and a Cloudflare account on
# the Workers Paid plan (Containers).
#
# Usage:
#   D1_API_TOKEN=... ./deploy.sh [--run-now]
#
# The initial deploy (no pipeline run recorded yet) always starts a full run;
# --run-now starts one on later deploys too.
#
# D1_API_TOKEN: Cloudflare API token with "D1: Edit", used by the pipeline
# container to write to D1 (prompted for if unset; kept from a previous deploy
# if left empty). Wrangler uses CLOUDFLARE_API_TOKEN if set, otherwise a
# browser login. RUN_TOKEN (for /run and /status) is generated if unset.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
RUN_NOW=false
[[ "${1:-}" == "--run-now" ]] && RUN_NOW=true

need() { command -v "$1" >/dev/null || { echo "error: $1 is required" >&2; exit 1; }; }
need docker
need npx
need curl
need jq
docker info >/dev/null 2>&1 || { echo "error: Docker is not running" >&2; exit 1; }

if [[ -z "${D1_API_TOKEN+x}" ]]; then
  read -rsp "Cloudflare API token with D1 edit (empty to keep the current one): " D1_API_TOKEN
  echo
fi
RUN_TOKEN="${RUN_TOKEN:-$(openssl rand -hex 24 2>/dev/null || head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')}"

cd "$ROOT/cloudflare"
echo "==> Installing wrangler"
npm install --silent --no-fund --no-audit

if [[ -z "${CLOUDFLARE_API_TOKEN:-}" ]] && ! npx wrangler whoami >/dev/null 2>&1; then
  npx wrangler login
fi

./d1.sh

echo "==> Building container image and deploying Worker"
DEPLOY_LOG="$(npx wrangler deploy 2>&1 | tee /dev/stderr)"
URL="$(grep -oE 'https://[a-zA-Z0-9.-]+\.workers\.dev' <<<"$DEPLOY_LOG" | head -1 || true)"

echo "==> Setting secrets"
[[ -n "$D1_API_TOKEN" ]] && printf '%s' "$D1_API_TOKEN" | npx wrangler secret put D1_API_TOKEN
printf '%s' "$RUN_TOKEN" | npx wrangler secret put RUN_TOKEN

cat <<MSG

Deployed. The pipeline runs daily at 06:17 UTC.

  RUN_TOKEN=$RUN_TOKEN    (keep this; it is not shown again)

Browse the data:  ${URL:-the Worker URL shown in the wrangler deploy output above}
Run a step now:   curl -X POST -H "Authorization: Bearer \$RUN_TOKEN" "${URL:-<worker-url>}/run?cmd=all"
Check progress:   curl -H "Authorization: Bearer \$RUN_TOKEN" "${URL:-<worker-url>}/status"
Logs:             (cd cloudflare && npx wrangler tail)
MSG

if [[ "$(./first-run.sh check)" == "yes" ]] || $RUN_NOW; then
  [[ -n "$URL" ]] || read -rp "Worker URL: " URL
  echo "==> Starting a full pipeline run (follow it at $URL/#status)"
  RUN_TOKEN="$RUN_TOKEN" ./first-run.sh start "$URL"
fi
