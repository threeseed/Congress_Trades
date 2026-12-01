#!/usr/bin/env bash
# Start a pipeline run after deploying.
#
#   first-run.sh check          prints "yes" if D1 has never recorded a run (initial deploy)
#   first-run.sh start <url>    POST <url>/run?cmd=all, retrying while the
#                               new deployment comes up
set -euo pipefail
cd "$(dirname "$0")"
NAME="${D1_NAME:-congress-trades}"

case "${1:-}" in
  check)
    n="$(npx wrangler d1 execute "$NAME" --remote --json \
          --command "SELECT COUNT(*) AS n FROM pipeline_runs" 2>/dev/null | jq -r '.[0].results[0].n // empty' || true)"
    # Unknown (query failed) counts as "not initial" so a deploy never starts runs by mistake.
    [[ "$n" == "0" ]] && echo yes || echo no
    ;;
  start)
    URL="${2:?usage: first-run.sh start <worker-url>}"
    for attempt in 1 2 3 4 5 6; do
      code="$(curl -sS -o /tmp/first-run.out -w '%{http_code}' -X POST \
               "$URL/run?cmd=all" || echo 000)"
      case "$code" in
        202) echo "Started a full pipeline run: $(cat /tmp/first-run.out)"; exit 0 ;;
        409|429) echo "Not started: $(cat /tmp/first-run.out)"; exit 0 ;;
      esac
      echo "Attempt $attempt: HTTP $code; retrying in 20s"
      sleep 20
    done
    echo "error: could not start the run (last HTTP $code)" >&2
    exit 1
    ;;
  *) echo "usage: first-run.sh check | start <worker-url>" >&2; exit 2 ;;
esac
