#!/usr/bin/env bash
# Create (or update) the Cloudflare Hyperdrive config for DATABASE_URL and
# write its id into wrangler.jsonc. Run from anywhere; needs wrangler auth
# (CLOUDFLARE_API_TOKEN or `wrangler login`) and DATABASE_URL.
#
# DATABASE_URL can be any Postgres reachable from the internet, including a
# PlanetScale Postgres database created through Cloudflare.
set -euo pipefail

NAME="${HYPERDRIVE_NAME:-congress-trades}"
cd "$(dirname "$0")"
# DATABASE_URL may be empty when the config already exists and is unchanged.
DATABASE_URL="${DATABASE_URL:-}"
# Hyperdrive manages TLS itself; drop libpq-only query parameters.
ORIGIN="${DATABASE_URL%%\?*}"

uuid_re='[0-9a-f]{32}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
ID="$(npx wrangler hyperdrive list 2>/dev/null | grep -E "[│| ]${NAME}[│| ]" | grep -oE "$uuid_re" | head -1 || true)"

if [[ -n "$ID" && -z "$ORIGIN" ]]; then
  echo "==> Using existing Hyperdrive config $NAME ($ID)"
elif [[ -n "$ID" ]]; then
  echo "==> Updating Hyperdrive config $NAME ($ID)"
  npx wrangler hyperdrive update "$ID" --connection-string="$ORIGIN" >/dev/null \
    || echo "warning: could not update Hyperdrive $ID; keeping its current settings" >&2
else
  [[ -n "$ORIGIN" ]] || { echo "error: no Hyperdrive config $NAME yet and no DATABASE_URL to create it from" >&2; exit 1; }
  echo "==> Creating Hyperdrive config $NAME"
  OUT="$(npx wrangler hyperdrive create "$NAME" --connection-string="$ORIGIN" 2>&1)" || { echo "$OUT" >&2; exit 1; }
  ID="$(grep -oE "$uuid_re" <<<"$OUT" | head -1)"
fi
[[ -n "$ID" ]] || { echo "error: could not determine the Hyperdrive id" >&2; exit 1; }

sed -i.bak -E "s#\"id\": \"[^\"]*\"( \} // hyperdrive-id)#\"id\": \"$ID\"\1#" wrangler.jsonc && rm -f wrangler.jsonc.bak
echo "Hyperdrive id: $ID"
