//! Persistence on SQLite / Cloudflare D1.
//!
//! Every write is either insert-if-missing or an upsert guarded by
//! "only if something changed", so re-running a step writes nothing new.
//! D1 bills per row written, so this keeps daily runs cheap.

use crate::committees::Dataset;
use crate::holdings::{Holding, HoldingTrade};
use crate::model::Trade;
use crate::progress::{self, Level, Run, Step};
use crate::stocks::{self, DailyPrice, StockInfo};
use crate::store::{self, multi_insert, Backend, Lit, Row};
use anyhow::Result;
use chrono::NaiveDate;
use std::collections::{HashMap, HashSet};

pub const SCHEMA: &str = include_str!("../schema/schema.sql");

/// The backend plus the state of the current tracked run.
pub struct Db(pub Backend, pub Run);

/// A filing that fails this many times is skipped on later runs.
pub const MAX_FILING_ATTEMPTS: i64 = 3;

/// Column additions, one per line (shared with cloudflare/d1.sh).
pub const MIGRATIONS: &str = include_str!("../schema/migrations.sql");

fn migrations() -> impl Iterator<Item = &'static str> {
    MIGRATIONS
        .lines()
        .map(|l| l.trim().trim_end_matches(';'))
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
}
/// Errors from the network or the source site (403s, timeouts, outages) are
/// always retried; only filings that fail to parse are given up on.
const TRANSIENT_ERROR_SQL: &str =
    "last_error LIKE '%HTTP %' OR last_error LIKE '%error sending request%'
     OR last_error LIKE '%eFD%' OR last_error LIKE '%timed out%' OR last_error LIKE '%connection%'";

/// (trade_id, chamber, politician name, state/district)
pub type UnlinkedTrade = (i64, String, String, Option<String>);

/// `ON CONFLICT ... DO UPDATE` that only writes when a column differs.
fn upsert_changed(conflict: &str, table: &str, cols: &[&str]) -> String {
    let set: Vec<String> = cols.iter().map(|c| format!("{c} = excluded.{c}")).collect();
    let old: Vec<String> = cols.iter().map(|c| format!("{table}.{c}")).collect();
    let new: Vec<String> = cols.iter().map(|c| format!("excluded.{c}")).collect();
    format!(
        "ON CONFLICT ({conflict}) DO UPDATE SET {} WHERE ({}) IS NOT ({})",
        set.join(", "),
        old.join(", "),
        new.join(", ")
    )
}

fn in_list<T: Lit>(items: &[T]) -> String {
    items.iter().map(Lit::lit).collect::<Vec<_>>().join(",")
}

/// Split SQL text into statements (the schema has no `;` inside literals).
pub fn split_sql(sql: &str) -> Vec<String> {
    sql.split(";\n")
        .map(|s| {
            s.lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .map(|s| s.trim().trim_end_matches(';').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Statements inserting trades; rows already loaded are skipped without writing.
pub fn insert_trades_sql(trades: &[Trade]) -> Vec<String> {
    let rows: Vec<String> = trades
        .iter()
        .map(|t| {
            format!(
                "({},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{})",
                t.chamber.as_str().lit(),
                t.filing_id.lit(),
                t.row_num.lit(),
                t.filing_year.lit(),
                t.politician_name.lit(),
                t.state_district.lit(),
                t.owner.lit(),
                t.ticker.lit(),
                t.asset_name.lit(),
                t.asset_type.lit(),
                t.transaction_type.lit(),
                t.is_partial.lit(),
                t.transaction_date.lit(),
                t.disclosure_date.lit(),
                t.amount_min.lit(),
                t.amount_max.lit(),
                t.comment.lit(),
            )
        })
        .collect();
    multi_insert(
        "INSERT INTO trades (chamber, filing_id, row_num, filing_year, politician_name, state_district, owner, ticker,
           asset_name, asset_type, transaction_type, is_partial, transaction_date, disclosure_date, amount_min, amount_max, comment)",
        &rows,
        "ON CONFLICT (chamber, filing_id, row_num) DO NOTHING",
    )
}

fn record_filing_sql(
    chamber: &str,
    filing_id: &str,
    year: Option<i32>,
    name: &str,
    outcome: std::result::Result<usize, String>,
) -> String {
    let (status, trades, error) = match &outcome {
        Ok(0) => ("empty", 0, None),
        Ok(n) => ("loaded", *n as i64, None),
        Err(e) => ("failed", 0, Some(e.chars().take(500).collect::<String>())),
    };
    format!(
            "INSERT INTO filings (chamber, filing_id, filing_year, politician_name, status, trades, attempts, last_error, processed_at)
             VALUES ({},{},{},{},{},{},1,{},{})
             ON CONFLICT (chamber, filing_id) DO UPDATE SET status = excluded.status, trades = excluded.trades,
               attempts = filings.attempts + 1, last_error = excluded.last_error, processed_at = excluded.processed_at",
            chamber.lit(),
            filing_id.lit(),
            year.lit(),
            name.lit(),
            status.lit(),
            trades.lit(),
            error.lit(),
            progress::now().lit()
        )
}

impl Db {
    pub fn new(backend: Backend) -> Self {
        Db(backend, Run::default())
    }

    // ----- run tracking -----

    /// Start a tracked run (creates tables if needed, prunes old runs).
    pub fn start_run(&mut self, command: &str) -> Result<i64> {
        self.init()?;
        let ts = progress::now();
        let id = self
            .0
            .query(&format!(
                "INSERT INTO pipeline_runs (command, status, started_at, updated_at) VALUES ({}, 'running', {}, {}) RETURNING run_id",
                command.lit(),
                ts.lit(),
                ts.lit()
            ))?
            .first()
            .and_then(|r| store::i(r, "run_id"))
            .ok_or_else(|| anyhow::anyhow!("could not create run"))?;
        let keep_from = id - progress::KEEP_RUNS;
        self.0.exec(&[
            format!("DELETE FROM pipeline_logs WHERE run_id <= {keep_from}"),
            format!("DELETE FROM pipeline_steps WHERE run_id <= {keep_from}"),
            format!("DELETE FROM pipeline_runs WHERE run_id <= {keep_from}"),
        ])?;
        self.1 = Run {
            id: Some(id),
            ..Run::default()
        };
        self.log(Level::Info, &format!("run {id} started: {command}"));
        Ok(id)
    }

    /// Begin a step with a known (or initial) total of work items.
    pub fn step(&mut self, name: &str, total: u64) {
        self.end_step("done");
        self.1.steps_started += 1;
        self.1.step = Some(Step {
            name: name.to_string(),
            position: self.1.steps_started,
            done: 0,
            total,
            detail: String::new(),
            status: "running",
            started_at: progress::now(),
            finished_at: None,
        });
        self.flush(true);
    }

    /// Mark the current step finished.
    pub fn end_step(&mut self, status: &'static str) {
        if let Some(s) = self.1.step.as_mut() {
            if s.status == "running" {
                s.status = status;
                if status == "done" {
                    s.done = s.done.max(s.total);
                    s.total = s.total.max(s.done);
                }
                s.finished_at = Some(progress::now());
                self.flush(true);
            }
        }
    }

    pub fn add_total(&mut self, n: u64) {
        if let Some(s) = self.1.step.as_mut() {
            s.total += n;
        }
        self.flush(false);
    }

    /// One work item done, with a short description of what is in progress.
    pub fn tick(&mut self, detail: &str) {
        if let Some(s) = self.1.step.as_mut() {
            s.done += 1;
            s.detail = detail.chars().take(200).collect();
        }
        self.flush(false);
    }

    /// Log to stderr and (for tracked runs) to the database.
    pub fn log(&mut self, level: Level, msg: &str) {
        eprintln!("{msg}");
        self.1.push_log(level, msg);
        self.flush(false);
    }

    /// Persist buffered progress/logs; failures here never stop the pipeline.
    pub fn flush(&mut self, force: bool) {
        if self.1.id.is_none() || !(force || self.1.should_flush()) {
            return;
        }
        let st = self.1.flush_statements();
        if let Err(e) = self.0.exec(&st) {
            eprintln!("warning: could not save progress: {e:#}");
        }
    }

    pub fn finish_run(&mut self, result: &Result<()>) {
        let Some(id) = self.1.id else { return };
        match result {
            Ok(()) => {
                self.end_step("done");
                self.log(
                    Level::Info,
                    &format!("run {id} finished ({} errors logged)", self.1.errors),
                );
            }
            Err(e) => {
                self.end_step("failed");
                self.log(Level::Error, &format!("run {id} failed: {e:#}"));
            }
        }
        self.flush(true);
        let (status, err) = match result {
            Ok(()) => ("succeeded", None),
            Err(e) => ("failed", Some(format!("{e:#}"))),
        };
        let ts = progress::now();
        if let Err(e) = self.0.exec(&[format!(
            "UPDATE pipeline_runs SET status = {}, finished_at = {}, updated_at = {}, error = {} WHERE run_id = {}",
            status.lit(),
            ts.lit(),
            ts.lit(),
            err.lit(),
            id
        )]) {
            eprintln!("warning: could not save run status: {e:#}");
        }
        self.1.id = None;
    }

    pub fn init(&mut self) -> Result<()> {
        // Columns added after a table was first created. SQLite has no
        // "ADD COLUMN IF NOT EXISTS", so run each on its own and ignore
        // "duplicate column" (already added) and "no such table" (new database:
        // the CREATE TABLE below already has the column).
        for m in migrations() {
            if let Err(e) = self.0.exec(&[m.to_string()]) {
                let msg = format!("{e:#}");
                if !msg.contains("duplicate column") && !msg.contains("no such table") {
                    return Err(e);
                }
            }
        }
        self.0.exec(&split_sql(SCHEMA))?;
        Ok(())
    }

    /// Filings that need no further processing: recorded as loaded or empty,
    /// failed too often, or (for data loaded before filings were tracked)
    /// already having trades.
    pub fn known_filings(&mut self, chamber: &str) -> Result<HashSet<String>> {
        Ok(self
            .0
            .query(&format!(
                "SELECT filing_id FROM filings WHERE chamber = {c}
                   AND (status IN ('loaded', 'empty')
                        OR (attempts >= {max} AND NOT ({transient})))
                 UNION SELECT DISTINCT filing_id FROM trades WHERE chamber = {c}",
                c = chamber.lit(),
                max = MAX_FILING_ATTEMPTS,
                transient = TRANSIENT_ERROR_SQL
            ))?
            .iter()
            .filter_map(|r| store::s(r, "filing_id"))
            .collect())
    }

    /// Save one processed filing: its trades and its outcome, in one round trip.
    pub fn save_filing(
        &mut self,
        chamber: &str,
        filing_id: &str,
        year: Option<i32>,
        name: &str,
        outcome: std::result::Result<&[Trade], String>,
    ) -> Result<()> {
        let mut st = match &outcome {
            Ok(trades) => insert_trades_sql(trades),
            Err(_) => vec![],
        };
        st.push(record_filing_sql(
            chamber,
            filing_id,
            year,
            name,
            outcome.map(|t| t.len()),
        ));
        self.0.exec(&st)?;
        Ok(())
    }

    /// Record the outcome of processing one filing (one row write).
    #[cfg(test)]
    pub fn record_filing(
        &mut self,
        chamber: &str,
        filing_id: &str,
        year: Option<i32>,
        name: &str,
        outcome: std::result::Result<usize, String>,
    ) -> Result<()> {
        self.0
            .exec(&[record_filing_sql(chamber, filing_id, year, name, outcome)])?;
        Ok(())
    }

    /// Insert trades; rows already loaded are skipped without writing.
    pub fn insert_trades(&mut self, trades: &[Trade]) -> Result<u64> {
        self.0.exec(&insert_trades_sql(trades))
    }

    pub fn save_committees(&mut self, d: &Dataset) -> Result<u64> {
        let mut st = Vec::new();
        let pols: Vec<String> = d
            .politicians
            .iter()
            .map(|p| {
                format!(
                    "({},{},{},{},{},{},{},{})",
                    p.bioguide_id.lit(),
                    p.full_name.lit(),
                    p.first_name.lit(),
                    p.last_name.lit(),
                    p.chamber.lit(),
                    p.state.lit(),
                    p.district.lit(),
                    p.party.lit()
                )
            })
            .collect();
        st.extend(multi_insert(
            "INSERT INTO politicians (bioguide_id, full_name, first_name, last_name, chamber, state, district, party)",
            &pols,
            &upsert_changed("bioguide_id", "politicians", &["full_name", "first_name", "last_name", "chamber", "state", "district", "party"]),
        ));
        let coms: Vec<String> = d
            .committees
            .iter()
            .map(|c| {
                format!(
                    "({},{},{},{})",
                    c.code.lit(),
                    c.name.lit(),
                    c.chamber.lit(),
                    c.parent_code.lit()
                )
            })
            .collect();
        st.extend(multi_insert(
            "INSERT INTO committees (code, name, chamber, parent_code)",
            &coms,
            &upsert_changed("code", "committees", &["name", "chamber", "parent_code"]),
        ));

        // Memberships: upsert current ones, delete only those that ended.
        let known: HashSet<&str> = d
            .politicians
            .iter()
            .map(|p| p.bioguide_id.as_str())
            .collect();
        let codes: HashSet<&str> = d.committees.iter().map(|c| c.code.as_str()).collect();
        let current: Vec<_> = d
            .memberships
            .iter()
            .filter(|m| {
                known.contains(m.bioguide_id.as_str()) && codes.contains(m.committee_code.as_str())
            })
            .collect();
        let keep: HashSet<(String, String)> = current
            .iter()
            .map(|m| (m.bioguide_id.clone(), m.committee_code.clone()))
            .collect();
        let rows: Vec<String> = current
            .iter()
            .map(|m| {
                format!(
                    "({},{},{},{},{},{},{})",
                    m.bioguide_id.lit(),
                    m.committee_code.lit(),
                    m.title.lit(),
                    m.rank.lit(),
                    m.party_side.lit(),
                    m.is_leader.lit(),
                    m.is_ranking.lit()
                )
            })
            .collect();
        st.extend(multi_insert(
            "INSERT INTO committee_memberships (bioguide_id, committee_code, title, rank, party_side, is_leader, is_ranking)",
            &rows,
            &upsert_changed("bioguide_id, committee_code", "committee_memberships", &["title", "rank", "party_side", "is_leader", "is_ranking"]),
        ));
        for r in self
            .0
            .query("SELECT bioguide_id, committee_code FROM committee_memberships")?
        {
            let key = (
                store::s(&r, "bioguide_id").unwrap_or_default(),
                store::s(&r, "committee_code").unwrap_or_default(),
            );
            if !keep.contains(&key) {
                st.push(format!(
                    "DELETE FROM committee_memberships WHERE bioguide_id = {} AND committee_code = {}",
                    key.0.lit(),
                    key.1.lit()
                ));
            }
        }
        self.0.exec(&st)
    }

    pub fn unlinked_trades(&mut self) -> Result<Vec<UnlinkedTrade>> {
        Ok(self
            .0
            .query("SELECT trade_id, chamber, politician_name, state_district FROM trades WHERE bioguide_id IS NULL")?
            .iter()
            .map(|r| {
                (
                    store::i(r, "trade_id").unwrap_or_default(),
                    store::s(r, "chamber").unwrap_or_default(),
                    store::s(r, "politician_name").unwrap_or_default(),
                    store::s(r, "state_district"),
                )
            })
            .collect())
    }

    /// Set `bioguide_id` on trades, grouped by politician.
    pub fn link_trades(&mut self, links: &[(i64, String)]) -> Result<u64> {
        let mut by_pol: HashMap<&str, Vec<i64>> = HashMap::new();
        for (id, b) in links {
            by_pol.entry(b.as_str()).or_default().push(*id);
        }
        let st: Vec<String> = by_pol
            .iter()
            .flat_map(|(b, ids)| {
                ids.chunks(500).map(move |c| {
                    format!(
                        "UPDATE trades SET bioguide_id = {} WHERE trade_id IN ({})",
                        b.lit(),
                        in_list(c)
                    )
                })
            })
            .collect();
        self.0.exec(&st)
    }

    pub fn traded_tickers(&mut self) -> Result<Vec<String>> {
        Ok(self
            .0
            .query("SELECT DISTINCT ticker FROM trades WHERE ticker IS NOT NULL ORDER BY ticker")?
            .iter()
            .filter_map(|r| store::s(r, "ticker"))
            .collect())
    }

    /// Stocks with prices but no look-back snapshots yet.
    pub fn tickers_without_lookbacks(&mut self) -> Result<Vec<String>> {
        Ok(self
            .0
            .query(
                "SELECT s.ticker FROM stocks s WHERE s.last_date IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM stock_price_lookbacks l WHERE l.ticker = s.ticker)",
            )?
            .iter()
            .filter_map(|r| store::s(r, "ticker"))
            .collect())
    }

    pub fn delisted_tickers(&mut self) -> Result<HashSet<String>> {
        Ok(self
            .0
            .query("SELECT ticker FROM stock_status WHERE status = 'delisted'")?
            .iter()
            .filter_map(|r| store::s(r, "ticker"))
            .collect())
    }

    /// Of `tickers`, those with no status or one older than `max_age_days`.
    pub fn tickers_needing_status(
        &mut self,
        tickers: &[String],
        max_age_days: i64,
    ) -> Result<Vec<String>> {
        let fresh: HashSet<String> = self
            .0
            .query(&format!(
                "SELECT ticker FROM stock_status WHERE checked_at >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{max_age_days} days')"
            ))?
            .iter()
            .filter_map(|r| store::s(r, "ticker"))
            .collect();
        Ok(tickers
            .iter()
            .filter(|t| !fresh.contains(*t))
            .cloned()
            .collect())
    }

    pub fn save_stock_status(
        &mut self,
        ticker: &str,
        d: &crate::edgar::Disappearance,
    ) -> Result<u64> {
        self.0.exec(&[format!(
            "INSERT INTO stock_status (ticker, status, delisted_date, reason_code, reason, issuer_name, successor_name, cik, source_url, checked_at)
             VALUES ({},{},{},{},{},{},{},{},{},{})
             ON CONFLICT (ticker) DO UPDATE SET status = excluded.status, delisted_date = excluded.delisted_date,
               reason_code = excluded.reason_code, reason = excluded.reason, issuer_name = excluded.issuer_name,
               successor_name = excluded.successor_name, cik = excluded.cik, source_url = excluded.source_url,
               checked_at = excluded.checked_at",
            ticker.lit(),
            d.status.lit(),
            d.delisted_date.lit(),
            d.reason_code.lit(),
            d.reason.lit(),
            d.issuer_name.lit(),
            d.successor_name.lit(),
            d.cik.lit(),
            d.source_url.lit(),
            progress::now().lit()
        )])
    }

    /// Latest stored trading day per ticker.
    pub fn last_price_dates(&mut self) -> Result<HashMap<String, NaiveDate>> {
        Ok(self
            .0
            .query("SELECT ticker, last_date FROM stocks WHERE last_date IS NOT NULL")?
            .iter()
            .filter_map(|r| Some((store::s(r, "ticker")?, store::date(r, "last_date")?)))
            .collect())
    }

    /// Save details and only the price rows on/after `since` (the last stored
    /// day, which may have been a partial intraday bar). Unchanged rows are not
    /// rewritten. Returns rows written.
    pub fn save_stock(
        &mut self,
        info: &StockInfo,
        prices: &[DailyPrice],
        since: Option<NaiveDate>,
    ) -> Result<u64> {
        let fresh: Vec<&DailyPrice> = prices
            .iter()
            .filter(|p| since.is_none_or(|s| p.date >= s))
            .collect();
        let last = prices.last();
        let mut st = vec![format!(
            "INSERT INTO stocks (ticker, name, exchange, currency, instrument_type, last_date, last_close)
             VALUES ({},{},{},{},{},{},{}) {}",
            info.ticker.lit(),
            info.name.lit(),
            info.exchange.lit(),
            info.currency.lit(),
            info.instrument_type.lit(),
            last.map(|p| p.date).lit(),
            last.map(|p| p.close).lit(),
            upsert_changed("ticker", "stocks", &["name", "exchange", "currency", "instrument_type", "last_date", "last_close"])
                .replace("SET name = excluded.name", "SET name = COALESCE(excluded.name, stocks.name)")
                .replace("(excluded.name,", "(COALESCE(excluded.name, stocks.name),")
        )];
        let rows: Vec<String> = fresh
            .iter()
            .map(|p| {
                format!(
                    "({},{},{},{},{},{},{},{})",
                    info.ticker.lit(),
                    p.date.lit(),
                    p.open.lit(),
                    p.high.lit(),
                    p.low.lit(),
                    p.close.lit(),
                    p.adj_close.lit(),
                    p.volume.lit()
                )
            })
            .collect();
        st.extend(multi_insert(
            "INSERT INTO stock_prices (ticker, date, open, high, low, close, adj_close, volume)",
            &rows,
            &upsert_changed(
                "ticker, date",
                "stock_prices",
                &["open", "high", "low", "close", "adj_close", "volume"],
            ),
        ));
        self.0.exec(&st)
    }

    /// Recompute look-back snapshots for these tickers from stored prices.
    pub fn refresh_lookbacks(&mut self, tickers: &[String]) -> Result<u64> {
        let periods: Vec<String> = stocks::periods()
            .iter()
            .map(|p| format!("({},{})", p.lit(), stocks::sqlite_modifier(p).lit()))
            .collect();
        let st: Vec<String> = tickers
            .chunks(200)
            .map(|chunk| {
                format!(
                    "WITH periods(period, modifier) AS (VALUES {}),
                     targets AS (
                       SELECT s.ticker, p.period, s.last_date, s.last_close, date(s.last_date, p.modifier) AS target,
                              (SELECT MIN(date) FROM stock_prices f WHERE f.ticker = s.ticker) AS first_date
                       FROM stocks s CROSS JOIN periods p
                       WHERE s.ticker IN ({}) AND s.last_date IS NOT NULL)
                     INSERT INTO stock_price_lookbacks (ticker, period, as_of, price_date, close, change_pct)
                     SELECT t.ticker, t.period, t.last_date, x.date, x.close,
                            CASE WHEN x.close > 0 THEN (t.last_close / x.close - 1) * 100 END
                     FROM targets t
                     LEFT JOIN stock_prices x ON x.ticker = t.ticker AND t.target >= t.first_date
                       AND x.date = (SELECT MAX(date) FROM stock_prices y WHERE y.ticker = t.ticker AND y.date <= t.target)
                     WHERE true
                     {}",
                    periods.join(","),
                    in_list(chunk),
                    upsert_changed("ticker, period", "stock_price_lookbacks", &["as_of", "price_date", "close", "change_pct"])
                )
            })
            .collect();
        self.0.exec(&st)
    }

    /// Fill in a missing stock name from the filings when Yahoo has none.
    pub fn backfill_stock_names(&mut self) -> Result<u64> {
        self.0.exec(&["UPDATE stocks SET name = (
               SELECT t.asset_name FROM trades t WHERE t.ticker = stocks.ticker AND t.asset_name IS NOT NULL
               ORDER BY t.disclosure_date DESC LIMIT 1)
             WHERE name IS NULL
               AND EXISTS (SELECT 1 FROM trades t WHERE t.ticker = stocks.ticker AND t.asset_name IS NOT NULL)"
            .to_string()])
    }

    /// Record the entry price (first close on/after disclosure) of trades that
    /// don't have one yet. ROI itself is a view, so it needs no daily writes.
    pub fn record_entry_prices(&mut self) -> Result<u64> {
        self.0.exec(&["INSERT INTO trade_entry_prices (trade_id, price_date, price)
             SELECT t.trade_id, p.date, p.close
             FROM trades t
             JOIN stock_prices p ON p.ticker = t.ticker AND p.date = (
               SELECT MIN(q.date) FROM stock_prices q
               WHERE q.ticker = t.ticker AND q.date >= COALESCE(t.disclosure_date, t.transaction_date))
             WHERE t.ticker IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM trade_entry_prices e WHERE e.trade_id = t.trade_id)
             ON CONFLICT (trade_id) DO NOTHING"
            .to_string()])
    }

    /// Rebuild the UI's pre-aggregated tables. Each upsert writes only rows
    /// whose values changed; rows that no longer apply are deleted.
    pub fn refresh_aggregates(&mut self) -> Result<u64> {
        let who = "COALESCE(h.bioguide_id, h.politician_name)";
        let weight = "COALESCE((t.amount_min + COALESCE(t.amount_max, t.amount_min)) / 2.0, 1.0)";
        let mut st = vec![
            format!(
                "INSERT INTO agg_tickers (ticker, holders, open_positions, avg_days_held, holding, previously_held)
                 SELECT h.ticker,
                        COUNT(DISTINCT CASE WHEN h.is_open THEN {who} END),
                        SUM(h.is_open),
                        CAST(ROUND(AVG(CASE WHEN h.is_open THEN h.days_held END)) AS INTEGER),
                        (SELECT json_group_array(DISTINCT x.politician_name) FROM holding_periods x WHERE x.ticker = h.ticker AND x.is_open),
                        (SELECT json_group_array(DISTINCT x.politician_name) FROM holding_periods x WHERE x.ticker = h.ticker AND NOT x.is_open)
                 FROM holdings_detail h WHERE h.ticker IS NOT NULL
                 GROUP BY h.ticker
                 {}",
                upsert_changed("ticker", "agg_tickers", &["holders", "open_positions", "avg_days_held", "holding", "previously_held"])
            ),
            "DELETE FROM agg_tickers WHERE ticker NOT IN (SELECT ticker FROM holding_periods WHERE ticker IS NOT NULL)".into(),
            format!(
                "INSERT INTO agg_committee_held (committee_code, ticker, holders, politicians)
                 SELECT m.committee_code, h.ticker, COUNT(DISTINCT h.bioguide_id), json_group_array(DISTINCT h.politician_name)
                 FROM committee_memberships m
                 JOIN holding_periods h ON h.bioguide_id = m.bioguide_id AND h.is_open
                 WHERE h.ticker IS NOT NULL
                 GROUP BY m.committee_code, h.ticker
                 {}",
                upsert_changed("committee_code, ticker", "agg_committee_held", &["holders", "politicians"])
            ),
            "DELETE FROM agg_committee_held WHERE (committee_code, ticker) NOT IN (
               SELECT DISTINCT m.committee_code, h.ticker FROM committee_memberships m
               JOIN holding_periods h ON h.bioguide_id = m.bioguide_id AND h.is_open WHERE h.ticker IS NOT NULL)"
                .into(),
            format!(
                "INSERT INTO agg_committees (code, chair, top_stocks, buys_90d, sells_90d)
                 SELECT c.code,
                        (SELECT p.full_name FROM committee_memberships m JOIN politicians p ON p.bioguide_id = m.bioguide_id
                          WHERE m.committee_code = c.code AND m.is_leader LIMIT 1),
                        (SELECT json_group_array(json_object('ticker', ticker, 'holders', holders)) FROM (
                           SELECT ticker, holders FROM agg_committee_held a WHERE a.committee_code = c.code
                           ORDER BY holders DESC, ticker LIMIT 5)),
                        (SELECT COUNT(*) FROM committee_memberships m JOIN trades t ON t.bioguide_id = m.bioguide_id
                          WHERE m.committee_code = c.code AND t.transaction_type = 'P' AND t.transaction_date >= date('now', '-90 days')),
                        (SELECT COUNT(*) FROM committee_memberships m JOIN trades t ON t.bioguide_id = m.bioguide_id
                          WHERE m.committee_code = c.code AND t.transaction_type = 'S' AND t.transaction_date >= date('now', '-90 days'))
                 FROM committees c WHERE true
                 {}",
                upsert_changed("code", "agg_committees", &["chair", "top_stocks", "buys_90d", "sells_90d"])
            ),
            "DELETE FROM agg_committees WHERE code NOT IN (SELECT code FROM committees)".into(),
        ];
        for (window, months) in [("6", Some(6)), ("12", Some(12)), ("all", None::<i32>)] {
            let since = months.map_or(String::new(), |m| {
                format!("AND t.disclosure_date >= date('now', '-{m} months')")
            });
            st.push(format!(
                "INSERT INTO agg_leaderboard (window, id, name, party, state, chamber, trades, avg_roi, weighted_roi, win_rate, volume)
                 SELECT {w}, COALESCE(t.bioguide_id, t.politician_name), MAX(COALESCE(p.full_name, t.politician_name)),
                        MAX(p.party), MAX(p.state), MAX(COALESCE(p.chamber, t.chamber)), COUNT(*),
                        AVG(r.directional_roi_pct),
                        SUM(r.directional_roi_pct * {weight}) / SUM({weight}),
                        CAST(SUM(r.directional_roi_pct > 0) AS REAL) / COUNT(*),
                        SUM({weight})
                 FROM trades t
                 JOIN trade_returns r ON r.trade_id = t.trade_id
                 LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
                 WHERE t.transaction_type IN ('P', 'S') {since}
                 GROUP BY COALESCE(t.bioguide_id, t.politician_name)
                 {}",
                upsert_changed("window, id", "agg_leaderboard", &["name", "party", "state", "chamber", "trades", "avg_roi", "weighted_roi", "win_rate", "volume"]),
                w = window.lit(),
            ));
            st.push(format!(
                "DELETE FROM agg_leaderboard WHERE window = {w} AND id NOT IN (
                   SELECT COALESCE(t.bioguide_id, t.politician_name) FROM trades t JOIN trade_returns r ON r.trade_id = t.trade_id
                   WHERE t.transaction_type IN ('P', 'S') {since})",
                w = window.lit()
            ));
        }
        self.0.exec(&st)
    }

    /// Rebuild the common-trades groups (same stock and direction, several
    /// politicians within `window_days`). Only new or changed groups are written.
    pub fn refresh_common_trades(&mut self, window_days: i64) -> Result<u64> {
        use crate::common::{group, TradeRef};
        let trades: Vec<TradeRef> = self
            .0
            .query(
                "SELECT t.trade_id, t.ticker, t.transaction_type, t.transaction_date,
                        COALESCE(t.bioguide_id, t.politician_name) AS who,
                        COALESCE(p.full_name, t.politician_name) AS name,
                        COALESCE((t.amount_min + COALESCE(t.amount_max, t.amount_min)) / 2.0, 0) AS amount
                 FROM trades t LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
                 WHERE t.ticker IS NOT NULL AND t.transaction_date IS NOT NULL AND t.transaction_type IN ('P', 'S')",
            )?
            .iter()
            .filter_map(|r| {
                Some(TradeRef {
                    trade_id: store::i(r, "trade_id")?,
                    ticker: store::s(r, "ticker")?,
                    tx_type: store::s(r, "transaction_type")?.chars().next()?,
                    date: store::date(r, "transaction_date")?,
                    who: store::s(r, "who")?,
                    name: store::s(r, "name")?,
                    amount: r.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.0),
                })
            })
            .collect();
        let groups = group(trades, window_days, 2);
        let existing: HashMap<String, String> = self
            .0
            .query("SELECT group_key, trade_ids, names FROM agg_common_trades")?
            .iter()
            .filter_map(|r| {
                Some((
                    store::s(r, "group_key")?,
                    format!("{}|{}", store::s(r, "trade_ids")?, store::s(r, "names")?),
                ))
            })
            .collect();
        let mut st = Vec::new();
        let mut rows = Vec::new();
        let mut keep = HashSet::new();
        for g in &groups {
            let ids = serde_json::to_string(&g.trade_ids)?;
            let names = serde_json::to_string(
                &g.politicians
                    .iter()
                    .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
                    .collect::<Vec<_>>(),
            )?;
            keep.insert(g.key.clone());
            if existing.get(&g.key) == Some(&format!("{ids}|{names}")) {
                continue; // unchanged
            }
            rows.push(format!(
                "({},{},{},{},{},{},{},{},{},{})",
                g.key.lit(),
                g.ticker.lit(),
                g.tx_type.lit(),
                g.start.lit(),
                g.end.lit(),
                (g.politicians.len() as i64).lit(),
                (g.trade_ids.len() as i64).lit(),
                g.volume.lit(),
                names.lit(),
                ids.lit()
            ));
            st.push(format!(
                "DELETE FROM agg_common_trade_members WHERE group_key = {}",
                g.key.lit()
            ));
            let members: Vec<String> = g
                .trade_ids
                .iter()
                .map(|id| format!("({},{id})", g.key.lit()))
                .collect();
            st.extend(multi_insert(
                "INSERT INTO agg_common_trade_members (group_key, trade_id)",
                &members,
                "",
            ));
        }
        let mut all = multi_insert(
            "INSERT INTO agg_common_trades (group_key, ticker, transaction_type, start_date, end_date, politicians, trades, volume, names, trade_ids)",
            &rows,
            &upsert_changed(
                "group_key",
                "agg_common_trades",
                &["ticker", "transaction_type", "start_date", "end_date", "politicians", "trades", "volume", "names", "trade_ids"],
            ),
        );
        all.extend(st);
        let stale: Vec<&String> = existing.keys().filter(|k| !keep.contains(*k)).collect();
        for c in stale.chunks(300) {
            all.push(format!(
                "DELETE FROM agg_common_trade_members WHERE group_key IN ({})",
                in_list(c)
            ));
            all.push(format!(
                "DELETE FROM agg_common_trades WHERE group_key IN ({})",
                in_list(c)
            ));
        }
        self.0.exec(&all)
    }

    pub fn holding_trades(&mut self) -> Result<Vec<HoldingTrade>> {
        Ok(self
            .0
            .query(
                "SELECT trade_id, COALESCE(bioguide_id, politician_name) AS who, COALESCE(owner, '') AS owner, ticker,
                        transaction_type, is_partial, transaction_date
                 FROM trades
                 WHERE ticker IS NOT NULL AND transaction_date IS NOT NULL AND transaction_type IN ('P', 'S')",
            )?
            .iter()
            .filter_map(|r| {
                Some(HoldingTrade {
                    trade_id: store::i(r, "trade_id")?,
                    key: (store::s(r, "who")?, store::s(r, "owner")?, store::s(r, "ticker")?),
                    tx_type: store::s(r, "transaction_type")?.chars().next()?,
                    is_partial: store::i(r, "is_partial") == Some(1),
                    date: store::date(r, "transaction_date")?,
                })
            })
            .collect())
    }

    /// Sync holding periods: insert new ones, update changed ones, delete
    /// ones that no longer exist. Unchanged rows are not touched.
    pub fn save_holdings(&mut self, holdings: &[Holding]) -> Result<u64> {
        let key = |h: &Holding| {
            format!(
                "{}:{}",
                h.purchase_trade_id
                    .map(|x| x.to_string())
                    .unwrap_or_default(),
                h.sale_trade_id.map(|x| x.to_string()).unwrap_or_default()
            )
        };
        let existing: HashMap<String, Row> = self
            .0
            .query("SELECT holding_key, purchase_date, sale_date, is_open FROM holding_periods")?
            .into_iter()
            .filter_map(|r| Some((store::s(&r, "holding_key")?, r)))
            .collect();
        let mut keep = HashSet::new();
        let mut rows = Vec::new();
        for h in holdings {
            let k = key(h);
            let unchanged = existing.get(&k).is_some_and(|r| {
                store::date(r, "purchase_date") == h.purchase_date
                    && store::date(r, "sale_date") == h.sale_date
                    && (store::i(r, "is_open") == Some(1)) == h.is_open
            });
            if !unchanged {
                // Ticker and politician come from the trade, in the same write.
                let tid = h.purchase_trade_id.or(h.sale_trade_id).unwrap_or(0);
                let from_trade =
                    |col: &str| format!("(SELECT {col} FROM trades WHERE trade_id = {tid})");
                rows.push(format!(
                    "({},{},{},{},{},{},{},{},{})",
                    k.lit(),
                    h.purchase_trade_id.lit(),
                    h.sale_trade_id.lit(),
                    h.purchase_date.lit(),
                    h.sale_date.lit(),
                    h.is_open.lit(),
                    from_trade("ticker"),
                    from_trade("bioguide_id"),
                    from_trade("politician_name")
                ));
            }
            keep.insert(k);
        }
        let mut st = multi_insert(
            "INSERT INTO holding_periods (holding_key, purchase_trade_id, sale_trade_id, purchase_date, sale_date, is_open,
               ticker, bioguide_id, politician_name)",
            &rows,
            &upsert_changed("holding_key", "holding_periods", &["purchase_trade_id", "sale_trade_id", "purchase_date", "sale_date", "is_open", "ticker", "bioguide_id", "politician_name"])
        );
        let stale: Vec<&String> = existing.keys().filter(|k| !keep.contains(*k)).collect();
        for c in stale.chunks(500) {
            st.push(format!(
                "DELETE FROM holding_periods WHERE holding_key IN ({})",
                in_list(c)
            ));
        }
        // Copy ticker and politician from the trade (only where they differ, e.g.
        // new rows, or a trade later linked to a bioguide id).
        st.push(
            "UPDATE holding_periods SET (ticker, bioguide_id, politician_name) = (
               SELECT t.ticker, t.bioguide_id, t.politician_name FROM trades t
               WHERE t.trade_id = COALESCE(holding_periods.purchase_trade_id, holding_periods.sale_trade_id))
             WHERE (ticker, bioguide_id, politician_name) IS NOT (
               SELECT t.ticker, t.bioguide_id, t.politician_name FROM trades t
               WHERE t.trade_id = COALESCE(holding_periods.purchase_trade_id, holding_periods.sale_trade_id))"
                .to_string(),
        );
        self.0.exec(&st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Chamber;

    fn db() -> Db {
        let mut d = Db::new(Backend::Sqlite(
            rusqlite::Connection::open_in_memory().unwrap(),
        ));
        d.init().unwrap();
        d.init().unwrap(); // idempotent
        d
    }

    fn trade(id: &str, ticker: &str, ty: char, date: &str) -> Trade {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok();
        Trade {
            chamber: Chamber::House,
            filing_id: id.into(),
            row_num: 1,
            filing_year: Some(2024),
            politician_name: "Jane O'Doe".into(),
            state_district: Some("CA11".into()),
            owner: None,
            ticker: Some(ticker.into()),
            asset_name: Some(format!("{ticker} Inc")),
            asset_type: None,
            transaction_type: Some(ty),
            is_partial: false,
            transaction_date: d,
            disclosure_date: d,
            amount_min: Some(1001.0),
            amount_max: Some(15000.0),
            comment: None,
        }
    }

    fn px(date: &str, close: f64) -> DailyPrice {
        DailyPrice {
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            open: None,
            high: None,
            low: None,
            close,
            adj_close: None,
            volume: Some(10),
        }
    }

    fn one(d: &mut Db, sql: &str) -> Row {
        d.0.query(sql).unwrap().remove(0)
    }

    #[test]
    fn trades_are_written_once() {
        let mut d = db();
        let t = vec![
            trade("1", "AAPL", 'P', "2024-01-02"),
            trade("2", "AAPL", 'S', "2024-03-01"),
        ];
        assert_eq!(d.insert_trades(&t).unwrap(), 2);
        assert_eq!(d.insert_trades(&t).unwrap(), 0);
        assert_eq!(d.known_filings("house").unwrap().len(), 2);
        assert_eq!(
            d.link_trades(&[(1, "B1".into()), (2, "B1".into())])
                .unwrap(),
            2
        );
        assert!(d.unlinked_trades().unwrap().is_empty());
    }

    #[test]
    fn prices_only_write_new_days_and_roi_is_a_view() {
        let mut d = db();
        d.insert_trades(&[
            trade("1", "AAPL", 'P', "2024-01-01"),
            trade("2", "AAPL", 'S', "2024-01-01"),
        ])
        .unwrap();
        let info = StockInfo {
            ticker: "AAPL".into(),
            name: Some("Apple Inc.".into()),
            ..Default::default()
        };
        let hist = vec![px("2024-01-02", 100.0), px("2024-01-03", 110.0)];
        // First load: 1 stock row + 2 prices.
        assert_eq!(d.save_stock(&info, &hist, None).unwrap(), 3);
        // Same data again: nothing written.
        let since = d.last_price_dates().unwrap().get("AAPL").copied();
        assert_eq!(d.save_stock(&info, &hist, since).unwrap(), 0);
        // Next day: one new price and the stock's latest close; older history
        // passed in is ignored.
        let mut hist2 = hist.clone();
        hist2.push(px("2024-01-04", 150.0));
        let since = d.last_price_dates().unwrap().get("AAPL").copied();
        assert_eq!(d.save_stock(&info, &hist2, since).unwrap(), 2);

        assert_eq!(d.record_entry_prices().unwrap(), 2);
        assert_eq!(d.record_entry_prices().unwrap(), 0);
        let r = one(
            &mut d,
            "SELECT roi_pct, directional_roi_pct FROM trade_returns WHERE trade_id = 1",
        );
        assert!((r["roi_pct"].as_f64().unwrap() - 50.0).abs() < 1e-9);
        let r = one(
            &mut d,
            "SELECT directional_roi_pct FROM trade_returns WHERE trade_id = 2",
        );
        assert!((r["directional_roi_pct"].as_f64().unwrap() + 50.0).abs() < 1e-9);
        let r = one(
            &mut d,
            "SELECT trade_count FROM stock_roi WHERE ticker = 'AAPL'",
        );
        assert_eq!(r["trade_count"], 2);
        // Name is kept when a later fetch has none.
        let unnamed = StockInfo {
            ticker: "AAPL".into(),
            ..Default::default()
        };
        d.save_stock(&unnamed, &hist2, since).unwrap();
        assert_eq!(one(&mut d, "SELECT name FROM stocks")["name"], "Apple Inc.");
    }

    #[test]
    fn lookbacks() {
        let mut d = db();
        let info = StockInfo {
            ticker: "X".into(),
            ..Default::default()
        };
        let hist = vec![
            px("2024-02-01", 50.0),
            px("2024-03-01", 80.0),
            px("2024-03-04", 100.0),
        ];
        d.save_stock(&info, &hist, None).unwrap();
        let tickers = vec!["X".to_string()];
        assert_eq!(d.refresh_lookbacks(&tickers).unwrap(), 25);
        assert_eq!(d.refresh_lookbacks(&tickers).unwrap(), 0);
        assert!(d.tickers_without_lookbacks().unwrap().is_empty());
        let get = |d: &mut Db, p: &str| {
            one(
                d,
                &format!("SELECT * FROM stock_price_lookbacks WHERE period = '{p}'"),
            )
        };
        // 1d back from Monday 2024-03-04 is Sunday -> Friday's close.
        let r = get(&mut d, "1d");
        assert_eq!(r["close"].as_f64(), Some(80.0));
        assert!((r["change_pct"].as_f64().unwrap() - 25.0).abs() < 1e-9);
        assert_eq!(get(&mut d, "1m")["close"].as_f64(), Some(50.0));
        assert_eq!(get(&mut d, "1y")["close"], serde_json::Value::Null);
    }

    #[test]
    fn holdings_sync_writes_only_changes() {
        let mut d = db();
        d.insert_trades(&[trade("1", "AAPL", 'P', "2024-01-01")])
            .unwrap();
        let h = crate::holdings::compute(
            d.holding_trades().unwrap(),
            NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(),
        );
        assert_eq!(d.save_holdings(&h).unwrap(), 1);
        // A day later nothing changed: no writes (days held is computed in the view).
        let h = crate::holdings::compute(
            d.holding_trades().unwrap(),
            NaiveDate::from_ymd_opt(2024, 6, 2).unwrap(),
        );
        assert_eq!(d.save_holdings(&h).unwrap(), 0);
        let r = one(&mut d, "SELECT is_open, days_held FROM holdings_detail");
        assert_eq!(r["is_open"], 1);
        assert!(r["days_held"].as_i64().unwrap() > 300);
        // A sale closes the lot: open row deleted, closed row inserted.
        d.insert_trades(&[trade("2", "AAPL", 'S', "2024-03-01")])
            .unwrap();
        let h = crate::holdings::compute(
            d.holding_trades().unwrap(),
            NaiveDate::from_ymd_opt(2024, 6, 3).unwrap(),
        );
        assert_eq!(d.save_holdings(&h).unwrap(), 2);
        let r = one(&mut d, "SELECT is_open, days_held FROM holdings_detail");
        assert_eq!(
            (r["is_open"].as_i64(), r["days_held"].as_i64()),
            (Some(0), Some(60))
        );
    }

    #[test]
    fn committees_sync() {
        use crate::committees::{Committee, Membership, Politician};
        let mut d = db();
        let mut data = Dataset {
            politicians: vec![Politician {
                bioguide_id: "B1".into(),
                full_name: "A B".into(),
                first_name: "A".into(),
                last_name: "B".into(),
                chamber: "house",
                state: "CA".into(),
                district: Some(1),
                party: None,
            }],
            committees: vec![
                Committee {
                    code: "HSAG".into(),
                    name: "Ag".into(),
                    chamber: "house".into(),
                    parent_code: None,
                },
                Committee {
                    code: "HSAS".into(),
                    name: "Armed".into(),
                    chamber: "house".into(),
                    parent_code: None,
                },
            ],
            memberships: vec![Membership {
                bioguide_id: "B1".into(),
                committee_code: "HSAG".into(),
                title: Some("Chairman".into()),
                rank: Some(1),
                party_side: None,
                is_leader: true,
                is_ranking: false,
            }],
        };
        assert_eq!(d.save_committees(&data).unwrap(), 4);
        assert_eq!(d.save_committees(&data).unwrap(), 0);
        data.memberships[0].committee_code = "HSAS".into();
        assert_eq!(d.save_committees(&data).unwrap(), 2); // one insert, one delete
    }

    #[test]
    fn run_tracking() {
        let mut d = db();
        let id = d.start_run("all").unwrap();
        d.step("house", 2);
        d.tick("2024: doc 1");
        d.log(Level::Error, "house 2: boom");
        d.add_total(1);
        d.tick("2024: doc 2");
        d.step("stocks", 5); // ends "house" as done
        d.tick("AAPL");
        d.finish_run(&Ok(()));
        let run = one(
            &mut d,
            &format!("SELECT * FROM pipeline_runs WHERE run_id = {id}"),
        );
        assert_eq!(run["status"], "succeeded");
        assert_eq!(run["errors"], 1);
        let steps =
            d.0.query("SELECT step, done, total, status FROM pipeline_steps ORDER BY position")
                .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(
            (steps[0]["done"].as_i64(), steps[0]["total"].as_i64()),
            (Some(3), Some(3))
        );
        assert_eq!(steps[1]["status"], "done");
        let logs =
            d.0.query("SELECT level, step, message FROM pipeline_logs ORDER BY log_id")
                .unwrap();
        assert!(logs
            .iter()
            .any(|l| l["level"] == "error" && l["step"] == "house"));
        assert!(logs.last().unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("finished"));

        let id2 = d.start_run("roi").unwrap();
        d.finish_run(&Err(anyhow::anyhow!("network down")));
        let run = one(
            &mut d,
            &format!("SELECT status, error FROM pipeline_runs WHERE run_id = {id2}"),
        );
        assert_eq!(
            (run["status"].as_str(), run["error"].as_str()),
            (Some("failed"), Some("network down"))
        );
    }

    #[test]
    fn filings_are_processed_once() {
        let mut d = db();
        d.record_filing("house", "A", Some(2020), "X", Ok(2))
            .unwrap();
        d.record_filing("house", "B", Some(2020), "X", Ok(0))
            .unwrap();
        d.record_filing("house", "C", Some(2020), "X", Err("timeout".into()))
            .unwrap();
        let known = d.known_filings("house").unwrap();
        assert!(known.contains("A") && known.contains("B"));
        assert!(!known.contains("C")); // failed once: retried next run
        d.record_filing("house", "C", Some(2020), "X", Err("timeout".into()))
            .unwrap();
        d.record_filing("house", "C", Some(2020), "X", Err("timeout".into()))
            .unwrap();
        assert!(d.known_filings("house").unwrap().contains("C")); // gave up after 3
                                                                  // Trades and outcome are saved together.
        let t = vec![trade("D", "AAPL", 'P', "2024-01-01")];
        d.save_filing("house", "D", Some(2024), "X", Ok(&t))
            .unwrap();
        assert!(d.known_filings("house").unwrap().contains("D"));
        assert_eq!(
            one(
                &mut d,
                "SELECT COUNT(*) AS n FROM trades WHERE filing_id = 'D'"
            )["n"],
            1
        );
        assert_eq!(
            one(&mut d, "SELECT trades FROM filings WHERE filing_id = 'D'")["trades"],
            1
        );
        for _ in 0..4 {
            d.record_filing(
                "senate",
                "S",
                None,
                "Y",
                Err("HTTP 403 Forbidden for https://efdsearch.senate.gov/x".into()),
            )
            .unwrap();
        }
        assert!(!d.known_filings("senate").unwrap().contains("S")); // site errors are always retried
    }

    #[test]
    fn stock_status_lifecycle() {
        let mut d = db();
        let t = vec!["DEACU".to_string(), "ZZZ".to_string()];
        assert_eq!(d.tickers_needing_status(&t, 30).unwrap(), t);
        let dis = crate::edgar::Disappearance {
            status: "delisted".into(),
            delisted_date: NaiveDate::from_ymd_opt(2020, 4, 23),
            reason_code: Some("spac_merger".into()),
            reason: "Delisted 2020-04-23: ...".into(),
            ..Default::default()
        };
        d.save_stock_status("DEACU", &dis).unwrap();
        assert_eq!(
            d.tickers_needing_status(&t, 30).unwrap(),
            vec!["ZZZ".to_string()]
        );
        assert!(d.delisted_tickers().unwrap().contains("DEACU"));
    }

    #[test]
    fn aggregates() {
        let mut d = db();
        let mut t1 = trade("1", "AAPL", 'P', "2024-01-01");
        t1.politician_name = "A B".into();
        d.insert_trades(&[t1, trade("2", "AAPL", 'P', "2024-01-02")])
            .unwrap();
        d.link_trades(&[(1, "B1".into())]).unwrap();
        d.0.exec(&[
            "INSERT INTO politicians VALUES ('B1','A B','A','B','house','CA',1,'Democrat')".into(),
            "INSERT INTO committees VALUES ('HSAG','Ag','house',NULL)".into(),
            "INSERT INTO committee_memberships VALUES ('B1','HSAG','Chairman',1,'majority',1,0)"
                .into(),
        ])
        .unwrap();
        let info = StockInfo {
            ticker: "AAPL".into(),
            name: Some("Apple".into()),
            ..Default::default()
        };
        d.save_stock(
            &info,
            &[px("2024-01-02", 100.0), px("2024-06-03", 150.0)],
            None,
        )
        .unwrap();
        d.record_entry_prices().unwrap();
        let h = crate::holdings::compute(
            d.holding_trades().unwrap(),
            NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(),
        );
        d.save_holdings(&h).unwrap();

        assert!(d.refresh_aggregates().unwrap() > 0);
        let t = one(&mut d, "SELECT * FROM agg_tickers WHERE ticker = 'AAPL'");
        assert_eq!(
            (t["holders"].as_i64(), t["open_positions"].as_i64()),
            (Some(2), Some(2))
        );
        let c = one(&mut d, "SELECT * FROM agg_committees WHERE code = 'HSAG'");
        assert_eq!(c["chair"], "A B");
        assert!(c["top_stocks"].as_str().unwrap().contains("AAPL"));
        assert_eq!(
            one(&mut d, "SELECT holders FROM agg_committee_held")["holders"],
            1
        );
        let l = one(
            &mut d,
            "SELECT * FROM agg_leaderboard WHERE window = 'all' AND id = 'B1'",
        );
        assert!((l["avg_roi"].as_f64().unwrap() - 50.0).abs() < 1e-9);
        // Nothing changed: nothing rewritten.
        assert_eq!(d.refresh_aggregates().unwrap(), 0);
        // A position that no longer exists is removed from the summaries.
        d.0.exec(&["DELETE FROM committee_memberships".into()])
            .unwrap();
        d.refresh_aggregates().unwrap();
        assert!(d
            .0
            .query("SELECT * FROM agg_committee_held")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn common_trades_sync() {
        let mut d = db();
        let mk = |id: &str, who: &str, day: &str| {
            let mut t = trade(id, "NVDA", 'P', day);
            t.politician_name = who.into();
            t
        };
        d.insert_trades(&[
            mk("1", "A", "2024-03-01"),
            mk("2", "B", "2024-03-03"),
            mk("3", "C", "2024-06-01"),
        ])
        .unwrap();
        assert!(d.refresh_common_trades(7).unwrap() > 0);
        let g = one(&mut d, "SELECT * FROM agg_common_trades");
        assert_eq!(
            (g["politicians"].as_i64(), g["trades"].as_i64()),
            (Some(2), Some(2))
        );
        assert_eq!(g["group_key"], "NVDA|P|2024-03-01");
        assert_eq!(
            one(&mut d, "SELECT COUNT(*) AS n FROM agg_common_trade_members")["n"],
            2
        );
        assert_eq!(d.refresh_common_trades(7).unwrap(), 0); // unchanged: nothing written
                                                            // A third politician joins the group: the group and its members are rewritten.
        d.insert_trades(&[mk("4", "D", "2024-03-05")]).unwrap();
        d.refresh_common_trades(7).unwrap();
        assert_eq!(
            one(&mut d, "SELECT politicians FROM agg_common_trades")["politicians"],
            3
        );
        assert_eq!(
            one(&mut d, "SELECT COUNT(*) AS n FROM agg_common_trade_members")["n"],
            3
        );
    }

    #[test]
    fn upgrades_a_database_created_before_the_holding_columns() {
        // The old holding_periods layout, plus data, then init (migrations + schema).
        let mut d = Db::new(Backend::Sqlite(
            rusqlite::Connection::open_in_memory().unwrap(),
        ));
        d.0.exec(&[
            "CREATE TABLE holding_periods (holding_key TEXT PRIMARY KEY, purchase_trade_id INTEGER, sale_trade_id INTEGER,
               purchase_date TEXT, sale_date TEXT, is_open INTEGER NOT NULL) WITHOUT ROWID"
                .into(),
            "INSERT INTO holding_periods VALUES ('1:', 1, NULL, '2024-01-01', NULL, 1)".into(),
        ])
        .unwrap();
        d.init().unwrap();
        d.init().unwrap();
        assert_eq!(migrations().count(), 3);
        let r = one(&mut d, "SELECT ticker, is_open FROM holdings_detail");
        assert_eq!(r["is_open"], 1);
    }

    #[test]
    fn schema_splits() {
        let st = split_sql(SCHEMA);
        assert!(st.iter().all(|s| !s.trim().is_empty()));
        assert!(st
            .iter()
            .any(|s| s.starts_with("CREATE VIEW holdings_detail")));
    }
}
