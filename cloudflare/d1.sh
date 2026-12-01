#!/usr/bin/env bash
# Create the Cloudflare D1 database on first deploy (reuse it afterwards),
# write its ids into wrangler.jsonc and apply the schema. Idempotent.
# Needs wrangler auth (CLOUDFLARE_API_TOKEN or `wrangler login`) and jq.
set -euo pipefail
cd "$(dirname "$0")"
NAME="${D1_NAME:-congress-trades}"

find_id() { npx wrangler d1 list --json 2>/dev/null | jq -r --arg n "$NAME" '.[] | select(.name == $n) | .uuid' | head -1; }

ID="$(find_id)"
if [[ -z "$ID" ]]; then
  echo "==> Creating D1 database $NAME"
  npx wrangler d1 create "$NAME" ${D1_LOCATION:+--location "$D1_LOCATION"} >/dev/null
  ID="$(find_id)"
fi
[[ -n "$ID" ]] || { echo "error: could not find or create D1 database $NAME" >&2; exit 1; }

ACCOUNT="${CLOUDFLARE_ACCOUNT_ID:-$(npx wrangler whoami 2>/dev/null | grep -oE '\b[0-9a-f]{32}\b' | head -1)}"
[[ -n "$ACCOUNT" ]] || { echo "error: set CLOUDFLARE_ACCOUNT_ID" >&2; exit 1; }

sed -i.bak -E \
  -e "s#: \"[^\"]*\"(,? // d1-database-id)#: \"$ID\"\1#" \
  -e "s#: \"[^\"]*\"(,? // d1-account-id)#: \"$ACCOUNT\"\1#" \
  wrangler.jsonc && rm -f wrangler.jsonc.bak
echo "D1 database $NAME: $ID"

echo "==> Applying migrations"
# Column additions for databases created before them. "duplicate column" means
# already applied; "no such table" means a new database (schema.sql creates it).
grep -vE '^\s*(--|$)' ../schema/migrations.sql | while IFS= read -r stmt; do
  if ! out="$(npx wrangler d1 execute "$NAME" --remote --command "$stmt" 2>&1)"; then
    if grep -qiE "duplicate column|no such table" <<<"$out"; then
      continue
    fi
    echo "$out" >&2
    exit 1
  fi
done

echo "==> Applying schema"
npx wrangler d1 execute "$NAME" --remote --file ../schema/schema.sql >/dev/null
