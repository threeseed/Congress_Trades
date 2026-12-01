#!/usr/bin/env bash
# Provision the PlanetScale Postgres database.
#
# Usage: planetscale.sh <out-file>
# Writes a new connection string to <out-file> when credentials were created
# (leaves it absent otherwise); the caller stores it as the Worker's
# DATABASE_URL secret and in Hyperdrive.
#
# Idempotent:
#   - creates the database only if it does not exist, then waits until ready;
#   - creates a database role (password) only when the Worker has no
#     DATABASE_URL secret yet, since PlanetScale shows a password only once.
#     Set ROTATE=1 to force new credentials.
# The connection string is never printed.
#
# Env: PLANETSCALE_ORG, and PLANETSCALE_SERVICE_TOKEN_ID + PLANETSCALE_SERVICE_TOKEN (CI),
#      plus Cloudflare auth for wrangler (CLOUDFLARE_API_TOKEN).
# Optional: PS_DATABASE (congress-trades), PS_BRANCH (main), PS_REGION (us-east).
set -euo pipefail
OUT_FILE="${1:?usage: planetscale.sh <out-file>}"
cd "$(dirname "$0")"
rm -f "$OUT_FILE"

DB="${PS_DATABASE:-congress-trades}"
BRANCH="${PS_BRANCH:-main}"
REGION="${PS_REGION:-us-east}"
: "${PLANETSCALE_ORG:?PLANETSCALE_ORG is required}"
# pscale reads PLANETSCALE_SERVICE_TOKEN_ID / PLANETSCALE_SERVICE_TOKEN from the
# environment; without them it uses a `pscale auth login` session.
command -v pscale >/dev/null || { echo "error: pscale CLI not installed" >&2; exit 1; }
command -v jq >/dev/null || { echo "error: jq not installed" >&2; exit 1; }

ps() { pscale "$@" --org "$PLANETSCALE_ORG"; }

if ps database show "$DB" --format json >/dev/null 2>&1; then
  echo "==> PlanetScale database $DB exists"
else
  echo "==> Creating PlanetScale Postgres database $DB in $REGION"
  ps database create "$DB" --engine postgresql --region "$REGION"
fi

echo "==> Waiting for $DB to be ready"
for _ in $(seq 1 60); do
  state="$(ps database show "$DB" --format json 2>/dev/null | jq -r '.state // .status // empty')"
  [[ "$state" == "ready" ]] && break
  sleep 10
done
[[ "$state" == "ready" ]] || { echo "error: database $DB not ready (state: ${state:-unknown})" >&2; exit 1; }

if [[ "${ROTATE:-0}" != "1" ]] && npx wrangler secret list 2>/dev/null | grep -q '"DATABASE_URL"'; then
  echo "==> Worker already has DATABASE_URL; keeping existing credentials (ROTATE=1 to replace)"
  exit 0
fi

echo "==> Creating database role"
ROLE="congress-trades-$(date +%Y%m%d%H%M%S)"
OUT="$(ps role create "$DB" "$BRANCH" "$ROLE" --inherited-roles postgres --format json 2>/dev/null \
       || ps role create "$DB" "$BRANCH" "$ROLE" --format json)"

# Prefer a ready-made URL from the response; otherwise assemble one.
URL="$(jq -r '[.. | strings | select(startswith("postgres://") or startswith("postgresql://"))][0] // empty' <<<"$OUT")"
if [[ -z "$URL" ]]; then
  USER_="$(jq -r '.username // .name // empty' <<<"$OUT")"
  PASS="$(jq -r '.password // .plain_text // empty' <<<"$OUT")"
  HOST="$(jq -r '.access_host_url // .host // empty' <<<"$OUT")"
  [[ -n "$USER_" && -n "$PASS" && -n "$HOST" ]] || { echo "error: unexpected 'pscale role create' output; fields: $(jq -c 'keys' <<<"$OUT")" >&2; exit 1; }
  URL="postgresql://${USER_}:${PASS}@${HOST}:5432/postgres?sslmode=verify-full"
fi
[[ -n "${GITHUB_ACTIONS:-}" ]] && echo "::add-mask::$URL"

(umask 077; printf '%s' "$URL" > "$OUT_FILE")
echo "==> New credentials created for role $ROLE"
