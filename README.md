# Congress Trades

A Rust ETL pipeline that collects stock trades disclosed by members of the U.S. **House** and **Senate**, links each trader to their **committee assignments**, enriches every stock with **readable details and 10 years of daily prices**, and computes the **ROI since each trade was disclosed**. Everything lands in PostgreSQL for analysis.

## Data sources

| Data | Source |
|---|---|
| House trades | Clerk of the House yearly index (`{year}FD.zip`) and electronic PTR PDFs |
| Senate trades | Senate eFD search (`efdsearch.senate.gov`), electronic PTRs (paper/scanned filings are skipped) |
| Legislators & committees | [`unitedstates/congress-legislators`](https://github.com/unitedstates/congress-legislators) (current members, committees, subcommittees, memberships) |
| Stock names & prices | Yahoo Finance chart API (name, exchange, currency, instrument type, daily OHLCV for 10 years) |

## Build

```sh
cargo build --release
```

## Usage

```sh
export DATABASE_URL=postgres://user:pass@localhost/congress

congress_trades init-db                       # create tables and views (idempotent)
congress_trades committees                    # legislators, committees, memberships; links trades to politicians
congress_trades house --from-year 2014        # House PTRs (only filings not yet loaded)
congress_trades senate --from 2014-01-01      # Senate PTRs (only reports not yet loaded)
congress_trades committees                    # re-run to link newly loaded trades
congress_trades stocks                        # details, daily prices and look-backs for every traded ticker
congress_trades holdings                      # how long each position was held
congress_trades roi                           # ROI since disclosure for every trade

congress_trades all --from-year 2014          # everything above, in order
```

`house` and `senate` take `--print` to write JSON lines to stdout instead of the database. `--delay-ms` (default 500) throttles HTTP requests. Re-running any command is safe; it is suitable for a daily cron job.

## Deploy to Cloudflare

The database is **PlanetScale Postgres**, created automatically on the first deploy.

```sh
PLANETSCALE_ORG=my-org ./deploy.sh --run-now
```

`deploy.sh`:
1. creates the PlanetScale Postgres database `congress-trades` (region `PS_REGION`, default `us-east`) if it does not exist and waits until it is ready;
2. on the first deploy (or with `ROTATE=1`), creates a database role and stores its connection string as the Worker secret `DATABASE_URL`, never printing it;
3. creates or updates the Cloudflare **Hyperdrive** config `congress-trades`, which the UI's API uses for pooled access;
4. builds the Docker image and deploys the Worker plus a Cloudflare Container (`cloudflare/`), sets a generated `RUN_TOKEN`, and (with `--run-now`) starts the first full run.

The pipeline then runs `all` daily at 06:17 UTC; the container connects to PlanetScale directly with TLS.

Requirements: Docker running, Node.js 18+, `jq`, the [PlanetScale CLI](https://planetscale.com/docs/cli) (`pscale`), a Cloudflare account on the Workers Paid plan (Containers) and a PlanetScale organization. `pscale` uses `PLANETSCALE_SERVICE_TOKEN_ID` / `PLANETSCALE_SERVICE_TOKEN` if set, otherwise `pscale auth login`; wrangler uses `CLOUDFLARE_API_TOKEN` if set, otherwise a browser login.

Manual control (with the printed `RUN_TOKEN`):

```sh
curl -X POST -H "Authorization: Bearer $RUN_TOKEN" "https://congress-trades.<subdomain>.workers.dev/run?cmd=stocks"
curl -H "Authorization: Bearer $RUN_TOKEN" "https://congress-trades.<subdomain>.workers.dev/status"
```

### Deploy from GitHub Actions

`.github/workflows/deploy-cloudflare.yml` does the same on every push to `main` that touches the code, or on demand (Actions → Deploy to Cloudflare → Run workflow), with options to start a full run (*run_now*), choose the region of a new database, and rotate database credentials. The URL is printed in the log and in the run summary.

Repository secrets (Settings → Secrets and variables → Actions):

| Secret | |
|---|---|
| `CLOUDFLARE_API_TOKEN` | Required. Token from the "Edit Cloudflare Workers" template, plus Containers: Edit and Hyperdrive: Edit |
| `PLANETSCALE_ORG` | Required. PlanetScale organization name |
| `PLANETSCALE_SERVICE_TOKEN_ID` | Required. PlanetScale service token id |
| `PLANETSCALE_SERVICE_TOKEN` | Required. PlanetScale service token, with the `create_databases` organization permission (and access to the database once created) |
| `CLOUDFLARE_ACCOUNT_ID` | Only if the Cloudflare token can access more than one account |
| `RUN_TOKEN` | Optional. Enables the `/run` and `/status` endpoints and the *run_now* option |

For local runs against your own Postgres, set `DATABASE_URL` (add `?sslmode=disable` if it has no TLS).

## Browsing UI

The deployed Worker also serves a web UI at its root URL (`cloudflare/public/index.html`, backed by read-only `/api/*` endpoints in `cloudflare/src/api.js`):

- **Most held**: stocks currently held by the most politicians.
- **Biggest movers**: largest rises or falls over 1w–10y, with who holds or previously held each stock.
- **Committees**: each committee's most-held stocks, plus members' recent purchases and sales (30 days to 1 year).
- **Leaderboard**: politicians ranked by size-weighted return since disclosure, for trades disclosed in the last 6 or 12 months or all time.
- **Recommended portfolio**: stocks the top all-time performers (5+ trades) bought in the last 180 days and still hold, weighted by the buyers' records, recency and 3-month momentum. Mechanical, not investment advice.

Run it locally against your database:

```sh
cd cloudflare && npm install
export CLOUDFLARE_HYPERDRIVE_LOCAL_CONNECTION_STRING_HYPERDRIVE="postgres://user:pass@localhost/congress"
npx wrangler dev --enable-containers=false   # http://localhost:8787
```

## Schema (`schema/schema.sql`)

| Table / view | Contents |
|---|---|
| `trades` | One row per disclosed transaction, both chambers: politician, owner, ticker, asset name/type, P/S/E, transaction & disclosure dates, amount range (min/max), partial-sale flag |
| `politicians` | Current members (bioguide id, name, chamber, state, district, party) |
| `committees` | Committees and subcommittees (`parent_code`) |
| `committee_memberships` | Who sits on which committee, title and rank; `is_leader` = chair/co-chair, `is_ranking` = ranking (minority-lead) member |
| `stocks` | Ticker, readable name, exchange, currency, instrument type (name falls back to the filing's asset name) |
| `stock_prices` | Daily open/high/low/close/adj close/volume, up to 10 years |
| `stock_price_lookbacks` | Price and % change for 1d, 1w, 2w, 1–12m and 1–10y before the latest close |
| `trade_returns` | Per trade: close on the first trading day on/after disclosure, latest close, `roi_pct`, and `directional_roi_pct` (negated for sales) |
| `holding_periods` / `holdings_detail` (view) | How long each position was held: purchase and sale paired first-in first-out per politician, owner and ticker. A partial sale pairs with the oldest open purchase and leaves it open; a full sale closes every open purchase. Unsold positions are `is_open` and counted up to today; a sale with no earlier purchase on record has `NULL` `days_held` |
| `stock_roi` (view) | Per stock: first disclosure, trade count, average ROI |
| `trades_with_committees` (view) | Trades joined with the trader's committee posts |

Committee data covers **current** members only; trades by former members keep a `NULL` `bioguide_id`.

## Tests

```sh
cargo test
cargo clippy --all-targets
```
