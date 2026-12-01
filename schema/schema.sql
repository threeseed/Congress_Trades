-- Congress Trades schema (SQLite / Cloudflare D1). Idempotent: safe to run repeatedly.
-- Dates are ISO-8601 text (YYYY-MM-DD). Values that change every day (ROI,
-- days held) are computed in views rather than stored, so daily runs only
-- write rows that actually changed.

CREATE TABLE IF NOT EXISTS politicians (
    bioguide_id   TEXT PRIMARY KEY,               -- Congress bioguide id
    full_name     TEXT NOT NULL,
    first_name    TEXT,
    last_name     TEXT NOT NULL,
    chamber       TEXT NOT NULL,                  -- 'house' | 'senate'
    state         TEXT,
    district      INTEGER,                        -- NULL for senators
    party         TEXT
);

CREATE TABLE IF NOT EXISTS committees (
    code          TEXT PRIMARY KEY,               -- thomas id, e.g. SSAF, or SSAF13 for a subcommittee
    name          TEXT NOT NULL,
    chamber       TEXT NOT NULL,                  -- 'house' | 'senate' | 'joint'
    parent_code   TEXT
);

CREATE TABLE IF NOT EXISTS committee_memberships (
    bioguide_id    TEXT NOT NULL,
    committee_code TEXT NOT NULL,
    title          TEXT,                          -- Chairman, Ranking Member, Vice Chair, Ex Officio...
    rank           INTEGER,
    party_side     TEXT,                          -- majority | minority
    is_leader      INTEGER NOT NULL DEFAULT 0,    -- chairs (or co-chairs) the committee
    is_ranking     INTEGER NOT NULL DEFAULT 0,    -- leads the minority side (ranking member)
    PRIMARY KEY (bioguide_id, committee_code)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS stocks (
    ticker          TEXT PRIMARY KEY,
    name            TEXT,
    exchange        TEXT,
    currency        TEXT,
    instrument_type TEXT,
    last_date       TEXT,                         -- latest trading day stored
    last_close      REAL                          -- close on last_date
);

-- Daily prices, up to 10 years back. Only new trading days are written.
CREATE TABLE IF NOT EXISTS stock_prices (
    ticker     TEXT NOT NULL,
    date       TEXT NOT NULL,
    open       REAL,
    high       REAL,
    low        REAL,
    close      REAL NOT NULL,
    adj_close  REAL,
    volume     INTEGER,
    PRIMARY KEY (ticker, date)
) WITHOUT ROWID;

-- Price at fixed look-back periods: 1d, 1w, 2w, 1m..12m, 1y..10y.
CREATE TABLE IF NOT EXISTS stock_price_lookbacks (
    ticker       TEXT NOT NULL,
    period       TEXT NOT NULL,                   -- e.g. 1d, 1w, 2w, 3m, 5y
    as_of        TEXT NOT NULL,                   -- latest trading day
    price_date   TEXT,                            -- trading day used for the period
    close        REAL,
    change_pct   REAL,                            -- % change from price_date close to as_of close
    PRIMARY KEY (ticker, period)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS trades (
    trade_id          INTEGER PRIMARY KEY,
    chamber           TEXT NOT NULL,              -- 'house' | 'senate'
    filing_id         TEXT NOT NULL,              -- House DocID or Senate report UUID
    row_num           INTEGER NOT NULL,           -- position within the filing
    filing_year       INTEGER,
    politician_name   TEXT NOT NULL,
    bioguide_id       TEXT,
    state_district    TEXT,
    owner             TEXT,
    ticker            TEXT,
    asset_name        TEXT,
    asset_type        TEXT,
    transaction_type  TEXT,                       -- P purchase, S sale, E exchange
    is_partial        INTEGER NOT NULL DEFAULT 0, -- sale of part of the position
    transaction_date  TEXT,
    disclosure_date   TEXT,
    amount_min        REAL,
    amount_max        REAL,
    comment           TEXT,
    UNIQUE (chamber, filing_id, row_num)
);
CREATE INDEX IF NOT EXISTS trades_ticker_idx ON trades (ticker);
CREATE INDEX IF NOT EXISTS trades_bioguide_idx ON trades (bioguide_id);
CREATE INDEX IF NOT EXISTS trades_date_idx ON trades (transaction_date);

-- Close on the first trading day on/after disclosure. Written once per trade.
CREATE TABLE IF NOT EXISTS trade_entry_prices (
    trade_id     INTEGER PRIMARY KEY,
    price_date   TEXT NOT NULL,
    price        REAL NOT NULL
);

-- How long each position was held (FIFO lot matching per politician, owner, ticker).
CREATE TABLE IF NOT EXISTS holding_periods (
    holding_key        TEXT PRIMARY KEY,          -- '<purchase id>:<sale id>' (empty when unknown)
    purchase_trade_id  INTEGER,
    sale_trade_id      INTEGER,
    purchase_date      TEXT,
    sale_date          TEXT,
    is_open            INTEGER NOT NULL,          -- not sold yet: days held runs to today
    -- Copied from the trades so holdings can be filtered by stock or politician
    -- through an index (added to older databases by migrations in db.rs).
    ticker             TEXT,
    bioguide_id        TEXT,
    politician_name    TEXT
) WITHOUT ROWID;

-- ROI of each trade from the disclosure-date close to the latest close.
DROP VIEW IF EXISTS trade_returns;
CREATE VIEW trade_returns AS
SELECT e.trade_id,
       e.price_date                         AS disclosure_price_date,
       e.price                              AS disclosure_price,
       s.last_date                          AS latest_price_date,
       s.last_close                         AS latest_price,
       (s.last_close / e.price - 1) * 100   AS roi_pct,
       CASE WHEN t.transaction_type = 'S' THEN -1 ELSE 1 END
         * (s.last_close / e.price - 1) * 100 AS directional_roi_pct  -- a fall after selling is a gain
FROM trade_entry_prices e
JOIN trades t ON t.trade_id = e.trade_id
JOIN stocks s ON s.ticker = t.ticker
WHERE e.price > 0 AND s.last_close IS NOT NULL;

-- ROI per stock since it was (first) disclosed.
DROP VIEW IF EXISTS stock_roi;
CREATE VIEW stock_roi AS
SELECT t.ticker,
       s.name,
       MIN(t.disclosure_date)      AS first_disclosed,
       COUNT(*)                    AS trade_count,
       AVG(r.roi_pct)              AS avg_roi_pct,
       AVG(r.directional_roi_pct)  AS avg_directional_roi_pct
FROM trades t
JOIN trade_returns r ON r.trade_id = t.trade_id
LEFT JOIN stocks s ON s.ticker = t.ticker
GROUP BY t.ticker, s.name;

-- Trades joined with the trader's committee posts.
DROP VIEW IF EXISTS trades_with_committees;
CREATE VIEW trades_with_committees AS
SELECT t.*,
       c.code  AS committee_code,
       c.name  AS committee_name,
       m.title AS committee_title,
       m.is_leader,
       m.is_ranking
FROM trades t
JOIN committee_memberships m ON m.bioguide_id = t.bioguide_id
JOIN committees c ON c.code = m.committee_code;

-- Holding periods with politician, stock and days held (open positions count to today).
DROP VIEW IF EXISTS holdings_detail;
CREATE VIEW holdings_detail AS
SELECT h.holding_key, h.purchase_trade_id, h.sale_trade_id, h.purchase_date, h.sale_date, h.is_open,
       h.ticker, h.bioguide_id, h.politician_name,
       -- Open positions count to today, or to the delisting date if the stock was delisted.
       CAST(julianday(CASE WHEN h.is_open
                           THEN COALESCE((SELECT x.delisted_date FROM stock_status x
                                          WHERE x.ticker = h.ticker AND x.status = 'delisted'
                                            AND x.delisted_date >= h.purchase_date), date('now'))
                           ELSE h.sale_date END)
            - julianday(h.purchase_date) AS INTEGER)  AS days_held,
       (SELECT t.owner FROM trades t WHERE t.trade_id = COALESCE(h.purchase_trade_id, h.sale_trade_id)) AS owner,
       st.name AS stock_name
FROM holding_periods h
LEFT JOIN stocks st ON st.ticker = h.ticker;

-- Pipeline runs, per-step progress and logs (shown on the UI's Status tab).
CREATE TABLE IF NOT EXISTS pipeline_runs (
    run_id        INTEGER PRIMARY KEY,
    command       TEXT NOT NULL,
    status        TEXT NOT NULL,                  -- running | succeeded | failed
    started_at    TEXT NOT NULL,                  -- UTC, ISO-8601
    updated_at    TEXT NOT NULL,                  -- heartbeat while running
    finished_at   TEXT,
    current_step  TEXT,
    errors        INTEGER NOT NULL DEFAULT 0,
    error         TEXT                            -- failure reason
);

CREATE TABLE IF NOT EXISTS pipeline_steps (
    run_id       INTEGER NOT NULL,
    step         TEXT NOT NULL,
    position     INTEGER NOT NULL,
    done         INTEGER NOT NULL DEFAULT 0,
    total        INTEGER NOT NULL DEFAULT 0,
    detail       TEXT,
    status       TEXT NOT NULL,                   -- running | done | failed
    started_at   TEXT NOT NULL,
    finished_at  TEXT,
    PRIMARY KEY (run_id, step)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS pipeline_logs (
    log_id   INTEGER PRIMARY KEY,
    run_id   INTEGER NOT NULL,
    ts       TEXT NOT NULL,
    level    TEXT NOT NULL,                       -- info | warn | error
    step     TEXT,
    message  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS pipeline_logs_run_idx ON pipeline_logs (run_id, log_id);

-- Every filing the pipeline has processed, so re-runs fetch each one only once.
-- Filings with no stock trades are recorded as 'empty'; failures are retried
-- on later runs until they have failed 3 times.
CREATE TABLE IF NOT EXISTS filings (
    chamber          TEXT NOT NULL,
    filing_id        TEXT NOT NULL,
    filing_year      INTEGER,
    politician_name  TEXT,
    status           TEXT NOT NULL,               -- loaded | empty | failed
    trades           INTEGER NOT NULL DEFAULT 0,
    attempts         INTEGER NOT NULL DEFAULT 1,
    last_error       TEXT,
    processed_at     TEXT NOT NULL,
    PRIMARY KEY (chamber, filing_id)
) WITHOUT ROWID;

-- Why a ticker has no price data (delisted, merged, bankrupt...), from SEC EDGAR.
CREATE TABLE IF NOT EXISTS stock_status (
    ticker          TEXT PRIMARY KEY,
    status          TEXT NOT NULL,                -- delisted | unknown
    delisted_date   TEXT,
    reason_code     TEXT,                         -- spac_merger | merger | bankruptcy | listing_failure | deregistered | delisted
    reason          TEXT,                         -- human-readable explanation
    issuer_name     TEXT,
    successor_name  TEXT,                         -- name the company files under afterwards
    cik             TEXT,
    source_url      TEXT,                         -- the Form 25 on EDGAR
    checked_at      TEXT NOT NULL
) WITHOUT ROWID;

-- ----- Pre-aggregated tables for the UI, rebuilt at the end of each run -----
-- (written with "only if changed" upserts; see Db::refresh_aggregates)

CREATE TABLE IF NOT EXISTS agg_tickers (
    ticker           TEXT PRIMARY KEY,
    holders          INTEGER NOT NULL,            -- politicians with an open position
    open_positions   INTEGER NOT NULL,
    avg_days_held    INTEGER,
    holding          TEXT,                        -- JSON array of names holding now
    previously_held  TEXT                         -- JSON array of names who held and sold
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS agg_committee_held (
    committee_code  TEXT NOT NULL,
    ticker          TEXT NOT NULL,
    holders         INTEGER NOT NULL,
    politicians     TEXT,                         -- JSON array
    PRIMARY KEY (committee_code, ticker)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS agg_committees (
    code        TEXT PRIMARY KEY,
    chair       TEXT,
    top_stocks  TEXT,                             -- JSON [{ticker, holders}] top 5
    buys_90d    INTEGER NOT NULL,
    sells_90d   INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS agg_leaderboard (
    window        TEXT NOT NULL,                  -- '6' | '12' | 'all' (months)
    id            TEXT NOT NULL,                  -- bioguide id, else filed name
    name          TEXT,
    party         TEXT,
    state         TEXT,
    chamber       TEXT,
    trades        INTEGER NOT NULL,
    avg_roi       REAL,
    weighted_roi  REAL,
    win_rate      REAL,
    volume        REAL,
    PRIMARY KEY (window, id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS holding_ticker_idx ON holding_periods (ticker, is_open);
CREATE INDEX IF NOT EXISTS holding_bioguide_idx ON holding_periods (bioguide_id, is_open);
CREATE INDEX IF NOT EXISTS trades_bioguide_date_idx ON trades (bioguide_id, transaction_date);
CREATE INDEX IF NOT EXISTS memberships_committee_idx ON committee_memberships (committee_code);
CREATE INDEX IF NOT EXISTS holding_purchase_idx ON holding_periods (purchase_trade_id);

-- Common trades: one stock bought (or sold) by several politicians within a
-- few days of each other (see src/common.rs). Rebuilt by the aggregate step.
CREATE TABLE IF NOT EXISTS agg_common_trades (
    group_key         TEXT PRIMARY KEY,           -- ticker|type|start date
    ticker            TEXT NOT NULL,
    transaction_type  TEXT NOT NULL,              -- P | S
    start_date        TEXT NOT NULL,
    end_date          TEXT NOT NULL,
    politicians       INTEGER NOT NULL,           -- distinct politicians
    trades            INTEGER NOT NULL,
    volume            REAL,                       -- sum of amount-range midpoints
    names             TEXT,                       -- JSON [{id, name}]
    trade_ids         TEXT                        -- JSON array of trade ids
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS common_start_idx ON agg_common_trades (start_date);

CREATE TABLE IF NOT EXISTS agg_common_trade_members (
    group_key  TEXT NOT NULL,
    trade_id   INTEGER NOT NULL,
    PRIMARY KEY (group_key, trade_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS trades_name_idx ON trades (politician_name);
