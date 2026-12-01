# Congress Trades

A Rust ETL pipeline that collects stock trades disclosed by members of the U.S. **House** and **Senate**, links each trader to their **committee assignments**, enriches every stock with **readable details and 10 years of daily prices**, and computes the **ROI since each trade was disclosed**. Everything lands in SQLite: **Cloudflare D1** when deployed, or a local SQLite file for development.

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
# Local SQLite file (default congress_trades.sqlite; or set SQLITE_PATH / --sqlite).
# To write to Cloudflare D1 instead, set D1_ACCOUNT_ID, D1_DATABASE_ID and D1_API_TOKEN.

congress_trades init-db                       # create tables and views (idempotent)
congress_trades committees                    # legislators, committees, memberships; links trades to politicians
congress_trades house --from-year 2014        # House PTRs (only filings not yet loaded)
congress_trades senate --from 2014-01-01      # Senate PTRs (only reports not yet loaded)
congress_trades committees                    # re-run to link newly loaded trades
congress_trades stocks                        # details, new daily prices and look-backs for every traded ticker
congress_trades holdings                      # how long each position was held
congress_trades roi                           # entry prices for new trades (ROI is the trade_returns view)
congress_trades aggregate                     # rebuild the summary tables the UI reads

congress_trades all --from-year 2014          # everything above, in order
```

`house` and `senate` take `--print` to write JSON lines to stdout instead of the database. `--delay-ms` (default 500) throttles HTTP requests. Re-running any command is safe; it is suitable for a daily cron job.

### Write volume

D1 bills per row written, so every step writes only what changed:

- **Prices:** a new ticker gets its 10-year history once. After that only trading days from the last stored day onward are fetched and written, so a daily run adds about one row per ticker.
- **Filings:** every House and Senate filing processed is recorded in `filings` (loaded, empty, or failed), so each is downloaded once. Filings with no stock trades are not fetched again; failures are retried on later runs, up to 3 attempts. To re-check empty filings after a parser change, delete their rows: `DELETE FROM filings WHERE status = 'empty'`.
- **Trades, committees, holdings:** rows are inserted if missing and updated only when a value differs. Ended committee memberships and holding periods that no longer apply are deleted individually.
- **ROI and days held:** these change every day, so they are computed in views (`trade_returns`, `holdings_detail`) from stored entry prices and the latest close, not rewritten.
- **Look-backs:** the 25 period snapshots per ticker are upserted only when their values change (in practice once per trading day).

Each step logs how many rows it wrote. If the container is stopped (platform restart, redeploy), the pipeline finishes the item it is on, saves its progress and records the run as *interrupted*; the Worker then resumes it automatically, up to 3 times, and the resumed run skips work already saved. The Worker keeps its Durable Object awake with a one-minute alarm while the container runs, since Cloudflare otherwise shuts an idle object and its container down. In `all`, a failing step (e.g. a source site being down) is logged and the remaining steps still run; the run is then marked failed with the list of failed steps. Re-running a step with no new data writes 0 rows.

## Deploy to Cloudflare

```sh
D1_API_TOKEN=... ./deploy.sh --run-now
```

`deploy.sh` (via `cloudflare/d1.sh`) creates the D1 database `congress-trades` on the first deploy and applies the schema. It then builds the Docker image, deploys the Worker plus a Cloudflare Container (`cloudflare/`), stores `D1_API_TOKEN` as a secret, and with `--run-now` starts the first full run. The **initial deploy** (no pipeline run recorded in D1 yet) automatically starts a full run, which you can follow on the Status tab; `--run-now` starts one on later deploys too. The pipeline then runs `all` daily at 06:17 UTC.

The UI reads D1 through the Worker's `DB` binding. The pipeline container writes through the D1 HTTP API, which is why it needs `D1_API_TOKEN`: a Cloudflare API token with **D1: Edit**.

Requirements: Docker running, Node.js 18+, `jq`, and a Cloudflare account on the Workers Paid plan (Containers). Wrangler uses `CLOUDFLARE_API_TOKEN` if set, otherwise a browser login.

Manual control (public, no authentication; only one run at a time, and a manual start is refused with HTTP 429 within 10 minutes of the previous run):

```sh
curl "https://congress-trades.<subdomain>.workers.dev/run?cmd=stocks"   # GET or POST; or use "Start full run" on the Status tab
curl "https://congress-trades.<subdomain>.workers.dev/status"
```

### Deploy from GitHub Actions

`.github/workflows/deploy-cloudflare.yml` does the same on every push to `main` that touches the code, or on demand (Actions → Deploy to Cloudflare → Run workflow, optionally ticking *run_now*). Like `deploy.sh`, it starts a full run on the initial deploy. The URL is printed in the log and in the run summary.

Repository secrets (Settings → Secrets and variables → Actions):

| Secret | |
|---|---|
| `CLOUDFLARE_API_TOKEN` | Required. Token from the "Edit Cloudflare Workers" template, plus Containers: Edit and D1: Edit |
| `CLOUDFLARE_ACCOUNT_ID` | Recommended. Your Cloudflare account id |
| `D1_API_TOKEN` | Optional. A narrower token with only D1: Edit for the pipeline container; `CLOUDFLARE_API_TOKEN` is used if unset |

## Browsing UI

The deployed Worker also serves a web UI at its root URL (`cloudflare/public/index.html`, backed by read-only `/api/*` endpoints in `cloudflare/src/api.js`):

- **Most held**: stocks currently held by the most politicians.
- **Biggest movers**: largest rises or falls over 1w–10y, with who holds or previously held each stock.
- **Committees**: each committee's most-held stocks, plus members' recent purchases and sales (30 days to 1 year).
- **Leaderboard**: politicians ranked by size-weighted return since disclosure, for trades disclosed in the last 6 or 12 months or all time.
- **Recommended portfolio**: stocks the top all-time performers (5+ trades) bought in the last 180 days and still hold, weighted by the buyers' records, recency and 3-month momentum. Mechanical, not investment advice.
- **Common trades**: the same stock bought (or sold) by two or more politicians within a week of each other, with the average return since disclosure; filter by buys/sells, number of politicians and period, sort by recency, size of the group, return or amount.
- **Politician pages**: click any politician's name (leaderboard, holder lists, committee members, trade tables, common trades) to see their party, state, committees, returns for 6 / 12 months / all time, open positions and every trade with its return. Linkable as `#politician/<bioguide id>`.
- **Status**: progress of the current or a past pipeline run (overall and per-step bars with item counts, what is being processed and an estimated time left) and its logs, filterable to warnings or errors. It refreshes every 5 seconds while a run is going. A run with no progress for 10 minutes is shown as *stalled*.

Run it locally with a local D1 database:

```sh
cd cloudflare && npm install
npx wrangler d1 execute congress-trades --local --file ../schema/schema.sql
# Point the pipeline at the local D1 file and load data:
export SQLITE_PATH=$(ls .wrangler/state/v3/d1/miniflare-D1DatabaseObject/[0-9a-f]*.sqlite)
cargo run --release -- all
npx wrangler dev --enable-containers=false   # http://localhost:8787
```

## Schema (`schema/schema.sql`)

| Table / view | Contents |
|---|---|
| `trades` | One row per disclosed transaction, both chambers: politician, owner, ticker, asset name/type, P/S/E, transaction & disclosure dates, amount range (min/max), partial-sale flag |
| `politicians` | Current members (bioguide id, name, chamber, state, district, party) |
| `committees` | Committees and subcommittees (`parent_code`) |
| `committee_memberships` | Who sits on which committee, title and rank; `is_leader` = chair/co-chair, `is_ranking` = ranking (minority-lead) member |
| `stocks` | Ticker, readable name, exchange, currency, instrument type (name falls back to the filing's asset name), latest close |
| `stock_prices` | Daily open/high/low/close/adj close/volume, up to 10 years; only new days are added |
| `stock_price_lookbacks` | Price and % change for 1d, 1w, 2w, 1–12m and 1–10y before the latest close |
| `trade_entry_prices` | Per trade: close on the first trading day on/after disclosure (written once) |
| `trade_returns` (view) | Per trade: entry price, latest close, `roi_pct`, and `directional_roi_pct` (negated for sales) |
| `holding_periods` / `holdings_detail` (view) | How long each position was held: purchase and sale paired first-in first-out per politician, owner and ticker. A partial sale pairs with the oldest open purchase and leaves it open; a full sale closes every open purchase. Unsold positions are `is_open` and `days_held` counts up to today; a sale with no earlier purchase on record has `NULL` `days_held` |
| `stock_status` | For traded tickers with no price data: what SEC EDGAR says happened (delisting date, SPAC merger / merger / bankruptcy / listing failure / deregistration, successor company, link to the Form 25). Looked up at most monthly; delisted tickers are no longer requested from Yahoo. Needs `SEC_USER_AGENT` (a contact email, per SEC fair-access rules). Open positions in delisted stocks count days held up to the delisting date |
| `agg_tickers`, `agg_committees`, `agg_committee_held`, `agg_leaderboard` | Pre-aggregated summaries the UI reads (holders per stock, committee overviews, leaderboards for 6 / 12 months / all time). Rebuilt by the `aggregate` step at the end of each run, writing only rows that changed, so pages load in milliseconds instead of scanning all trades and holdings |
| `agg_common_trades` / `agg_common_trade_members` | Common-trade groups (same ticker and direction, two or more politicians, each trade within 7 days of the previous one) and their trades |
| `stock_roi` (view) | Per stock: first disclosure, trade count, average ROI |
| `trades_with_committees` (view) | Trades joined with the trader's committee posts |
| `pipeline_runs` / `pipeline_steps` / `pipeline_logs` | Run history (last 50 runs), per-step progress and log lines for the Status tab. Progress is saved at most every 10 seconds and logs are capped at 5,000 lines per run, to keep writes low |

Committee data covers **current** members only; trades by former members keep a `NULL` `bioguide_id`.

## Tests

```sh
cargo test
cargo clippy --all-targets
```
