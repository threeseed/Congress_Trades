-- Congress Trades schema (PostgreSQL). Idempotent: safe to run repeatedly.

CREATE TABLE IF NOT EXISTS politicians (
    bioguide_id   VARCHAR(16) PRIMARY KEY,         -- Congress bioguide id
    full_name     VARCHAR(255) NOT NULL,
    first_name    VARCHAR(128),
    last_name     VARCHAR(128) NOT NULL,
    chamber       VARCHAR(8) NOT NULL,             -- 'house' | 'senate'
    state         CHAR(2),
    district      INT,                             -- NULL for senators
    party         VARCHAR(64)
);

CREATE TABLE IF NOT EXISTS committees (
    code          VARCHAR(16) PRIMARY KEY,         -- thomas id, e.g. SSAF, or SSAF13 for a subcommittee
    name          VARCHAR(512) NOT NULL,
    chamber       VARCHAR(8) NOT NULL,             -- 'house' | 'senate' | 'joint'
    parent_code   VARCHAR(16) REFERENCES committees(code)
);

CREATE TABLE IF NOT EXISTS committee_memberships (
    bioguide_id    VARCHAR(16) NOT NULL REFERENCES politicians(bioguide_id),
    committee_code VARCHAR(16) NOT NULL REFERENCES committees(code),
    title          VARCHAR(64),                    -- Chairman, Ranking Member, Vice Chair, Ex Officio...
    rank           INT,
    party_side     VARCHAR(16),                    -- majority | minority
    is_leader      BOOLEAN NOT NULL DEFAULT FALSE, -- chairs (or co-chairs) the committee
    is_ranking     BOOLEAN NOT NULL DEFAULT FALSE, -- leads the minority side (ranking member)
    PRIMARY KEY (bioguide_id, committee_code)
);

CREATE TABLE IF NOT EXISTS stocks (
    ticker          VARCHAR(16) PRIMARY KEY,
    name            VARCHAR(512),
    exchange        VARCHAR(64),
    currency        VARCHAR(8),
    instrument_type VARCHAR(32),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Daily prices, up to 10 years back.
CREATE TABLE IF NOT EXISTS stock_prices (
    ticker     VARCHAR(16) NOT NULL REFERENCES stocks(ticker),
    date       DATE NOT NULL,
    open       NUMERIC(20, 6),
    high       NUMERIC(20, 6),
    low        NUMERIC(20, 6),
    close      NUMERIC(20, 6) NOT NULL,
    adj_close  NUMERIC(20, 6),
    volume     BIGINT,
    PRIMARY KEY (ticker, date)
);

-- Price at fixed look-back periods: 1d, 1w, 2w, 1m..12m, 1y..10y.
CREATE TABLE IF NOT EXISTS stock_price_lookbacks (
    ticker       VARCHAR(16) NOT NULL REFERENCES stocks(ticker),
    period       VARCHAR(8) NOT NULL,              -- e.g. 1d, 1w, 2w, 3m, 5y
    as_of        DATE NOT NULL,                    -- latest trading day
    price_date   DATE,                             -- trading day used for the period
    close        NUMERIC(20, 6),
    change_pct   NUMERIC(20, 6),                   -- % change from price_date close to as_of close
    PRIMARY KEY (ticker, period)
);

CREATE TABLE IF NOT EXISTS trades (
    trade_id          BIGSERIAL PRIMARY KEY,
    chamber           VARCHAR(8) NOT NULL,         -- 'house' | 'senate'
    filing_id         VARCHAR(64) NOT NULL,        -- House DocID or Senate report UUID
    row_num           INT NOT NULL,                -- position within the filing
    filing_year       INT,
    politician_name   VARCHAR(255) NOT NULL,
    bioguide_id       VARCHAR(16) REFERENCES politicians(bioguide_id),
    state_district    VARCHAR(10),
    owner             VARCHAR(32),
    ticker            VARCHAR(16),
    asset_name        VARCHAR(1024),
    asset_type        VARCHAR(64),
    transaction_type  CHAR(1),                     -- P purchase, S sale, E exchange
    transaction_date  DATE,
    disclosure_date   DATE,
    amount_min        NUMERIC(20, 2),
    amount_max        NUMERIC(20, 2),
    comment           TEXT,
    UNIQUE (chamber, filing_id, row_num)
);
ALTER TABLE trades ADD COLUMN IF NOT EXISTS is_partial BOOLEAN NOT NULL DEFAULT FALSE;

-- How long each position was held (FIFO lot matching per politician, owner, ticker).
CREATE TABLE IF NOT EXISTS holding_periods (
    holding_id         BIGSERIAL PRIMARY KEY,
    purchase_trade_id  BIGINT REFERENCES trades(trade_id) ON DELETE CASCADE,
    sale_trade_id      BIGINT REFERENCES trades(trade_id) ON DELETE CASCADE,
    purchase_date      DATE,
    sale_date          DATE,
    days_held          INT,                         -- NULL when the purchase predates the records
    is_open            BOOLEAN NOT NULL,            -- not sold yet: days_held runs to computed_at
    computed_at        DATE NOT NULL
);

CREATE INDEX IF NOT EXISTS trades_ticker_idx ON trades (ticker);
CREATE INDEX IF NOT EXISTS trades_bioguide_idx ON trades (bioguide_id);

-- ROI of each trade from the disclosure-date close to the latest close.
CREATE TABLE IF NOT EXISTS trade_returns (
    trade_id              BIGINT PRIMARY KEY REFERENCES trades(trade_id) ON DELETE CASCADE,
    disclosure_price_date DATE,
    disclosure_price      NUMERIC(20, 6),
    latest_price_date     DATE,
    latest_price          NUMERIC(20, 6),
    roi_pct               NUMERIC(20, 6),          -- % change of the stock since disclosure
    directional_roi_pct   NUMERIC(20, 6),          -- sign flipped for sales (a fall after selling is a gain)
    computed_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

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
JOIN trade_returns r USING (trade_id)
LEFT JOIN stocks s ON s.ticker = t.ticker
GROUP BY t.ticker, s.name;

-- Trades joined with the trader's committee posts.
DROP VIEW IF EXISTS trades_with_committees;
CREATE VIEW trades_with_committees AS
SELECT t.*,
       c.code AS committee_code,
       c.name AS committee_name,
       m.title AS committee_title,
       m.is_leader,
       m.is_ranking
FROM trades t
JOIN committee_memberships m ON m.bioguide_id = t.bioguide_id
JOIN committees c ON c.code = m.committee_code;

-- Holding periods with politician and stock.
DROP VIEW IF EXISTS holdings_detail;
CREATE VIEW holdings_detail AS
SELECT h.*,
       COALESCE(b.politician_name, s.politician_name) AS politician_name,
       COALESCE(b.bioguide_id, s.bioguide_id)         AS bioguide_id,
       COALESCE(b.owner, s.owner)                     AS owner,
       COALESCE(b.ticker, s.ticker)                   AS ticker,
       st.name                                        AS stock_name
FROM holding_periods h
LEFT JOIN trades b ON b.trade_id = h.purchase_trade_id
LEFT JOIN trades s ON s.trade_id = h.sale_trade_id
LEFT JOIN stocks st ON st.ticker = COALESCE(b.ticker, s.ticker);
