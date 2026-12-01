//! Congress Trades: ETL for U.S. House and Senate stock trade disclosures.

mod committees;
mod common;
mod db;
mod edgar;
mod holdings;
mod house;
mod http;
mod model;
mod progress;
mod senate;
mod stocks;
mod store;

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate};
use clap::{Parser, Subcommand};
use committees::Politician;
use db::Db;
use http::Http;
use model::Trade;
use progress::Level;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Local SQLite database file (development). Ignored when D1 is configured.
    #[arg(
        long,
        env = "SQLITE_PATH",
        global = true,
        default_value = "congress_trades.sqlite"
    )]
    sqlite: String,
    /// Cloudflare account id for D1.
    #[arg(long, env = "D1_ACCOUNT_ID", global = true)]
    d1_account_id: Option<String>,
    /// D1 database id. With an account id and token, data goes to D1.
    #[arg(long, env = "D1_DATABASE_ID", global = true)]
    d1_database_id: Option<String>,
    /// Cloudflare API token with D1 edit permission.
    #[arg(long, env = "D1_API_TOKEN", global = true, hide_env_values = true)]
    d1_api_token: Option<String>,
    /// User-Agent for SEC EDGAR with a contact email (SEC fair-access policy),
    /// e.g. "Congress Trades you@example.com". Without it, delisting reasons are not looked up.
    #[arg(long, env = "SEC_USER_AGENT", global = true)]
    sec_user_agent: Option<String>,
    /// Delay between HTTP requests, in milliseconds.
    #[arg(long, default_value_t = 500, global = true)]
    delay_ms: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create tables and views.
    InitDb,
    /// Load current legislators and committee assignments; link trades to politicians.
    Committees,
    /// Scrape House PTRs for a range of years (skips filings already loaded).
    House {
        #[arg(long, default_value_t = 2014)]
        from_year: i32,
        #[arg(long)]
        to_year: Option<i32>,
        /// Print trades as JSON lines instead of writing to the database.
        #[arg(long)]
        print: bool,
    },
    /// Scrape Senate electronic PTRs received in a date range (YYYY-MM-DD).
    Senate {
        #[arg(long, default_value = "2014-01-01")]
        from: NaiveDate,
        #[arg(long)]
        to: Option<NaiveDate>,
        #[arg(long)]
        print: bool,
    },
    /// Fetch names and daily prices (10 years for new tickers, only new days
    /// otherwise) and refresh look-back snapshots for every traded ticker.
    Stocks {
        /// Only these tickers (default: all tickers seen in trades).
        #[arg(long, value_delimiter = ',')]
        tickers: Vec<String>,
    },
    /// Compute how long each position was held (FIFO lot matching).
    Holdings,
    /// Rebuild the pre-aggregated tables the UI reads (run at the end of `all`).
    Aggregate,
    /// Record entry prices for new trades (ROI since disclosure is computed in the `trade_returns` view).
    Roi,
    /// Run the full pipeline: init-db, committees, house, senate, committees (link), stocks, holdings, roi.
    All {
        #[arg(long, default_value_t = 2014)]
        from_year: i32,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    progress::install_signal_handler();
    let http = Http::new(cli.delay_ms)?;
    let db = || -> Result<Db> {
        Ok(Db::new(
            match (&cli.d1_account_id, &cli.d1_database_id, &cli.d1_api_token) {
                (Some(a), Some(d), Some(t)) => store::Backend::d1(a, d, t)?,
                _ => store::Backend::sqlite(&cli.sqlite)?,
            },
        ))
    };
    let today = Local::now().date_naive();
    let command = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    // Commands that write to the database are tracked as runs (progress + logs).
    let tracked = |f: &dyn Fn(&mut Db) -> Result<()>| -> Result<()> {
        let mut db = db()?;
        db.start_run(&command)?;
        let result = progress::guard(|| f(&mut db));
        db.finish_run(&result);
        result
    };
    match cli.cmd {
        Cmd::InitDb => db()?.init(),
        Cmd::Committees => tracked(&|db| run_committees(&http, db, "committees")),
        Cmd::House {
            from_year,
            to_year,
            print: true,
        } => run_house(&http, None, from_year, to_year.unwrap_or(today.year())),
        Cmd::House {
            from_year,
            to_year,
            print: false,
        } => tracked(&|db| run_house(&http, Some(db), from_year, to_year.unwrap_or(today.year()))),
        Cmd::Senate {
            from,
            to,
            print: true,
        } => run_senate(&http, None, from, to.unwrap_or(today)),
        Cmd::Senate {
            from,
            to,
            print: false,
        } => tracked(&|db| run_senate(&http, Some(db), from, to.unwrap_or(today))),
        Cmd::Stocks { tickers } => {
            tracked(&|db| run_stocks(&http, db, tickers.clone(), cli.sec_user_agent.as_deref()))
        }
        Cmd::Holdings => tracked(&|db| run_holdings(db, today)),
        Cmd::Roi => tracked(&|db| run_roi(db)),
        Cmd::Aggregate => tracked(&|db| run_aggregate(db)),
        Cmd::All { from_year } => tracked(&|db| {
            // Each step runs even if an earlier one failed; the run reports all failures.
            let from = NaiveDate::from_ymd_opt(from_year, 1, 1).unwrap_or(today);
            let mut failed = Vec::new();
            let mut attempt = |db: &mut Db, name: &str, r: Result<()>| {
                if let Err(e) = r {
                    db.end_step(if progress::stopping() {
                        "interrupted"
                    } else {
                        "failed"
                    });
                    db.log(Level::Error, &format!("{name} failed: {e:#}"));
                    failed.push(name.to_string());
                }
            };
            let r = progress::guard(|| run_committees(&http, db, "committees"));
            attempt(db, "committees", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_house(&http, Some(db), from_year, today.year()));
            attempt(db, "house", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_senate(&http, Some(db), from, today));
            attempt(db, "senate", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_committees(&http, db, "link politicians"));
            attempt(db, "link politicians", r);
            progress::check_stop()?;
            let r =
                progress::guard(|| run_stocks(&http, db, vec![], cli.sec_user_agent.as_deref()));
            attempt(db, "stocks", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_holdings(db, today));
            attempt(db, "holdings", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_roi(db));
            attempt(db, "roi", r);
            progress::check_stop()?;
            let r = progress::guard(|| run_aggregate(db));
            attempt(db, "aggregate", r);
            progress::check_stop()?;
            db.end_step("done"); // the last step succeeded unless `attempt` marked it failed
            if failed.is_empty() {
                Ok(())
            } else {
                anyhow::bail!("{} step(s) failed: {}", failed.len(), failed.join(", "))
            }
        }),
    }
}

/// Log to the tracked run when there is one, else just stderr.
fn note(db: &mut Option<&mut Db>, level: Level, msg: &str) {
    match db.as_deref_mut() {
        Some(d) => d.log(level, msg),
        None => eprintln!("{msg}"),
    }
}

fn emit(db: Option<&mut Db>, trades: &[Trade]) -> Result<()> {
    match db {
        Some(db) => {
            db.insert_trades(trades)?;
        }
        None => {
            for t in trades {
                println!(
                    "{}",
                    serde_json::json!({
                        "chamber": t.chamber.as_str(), "filing_id": t.filing_id, "row": t.row_num,
                        "politician": t.politician_name, "state_district": t.state_district, "owner": t.owner,
                        "ticker": t.ticker, "asset_name": t.asset_name, "asset_type": t.asset_type,
                        "type": t.transaction_type.map(String::from),
                        "transaction_date": t.transaction_date.map(|d| d.to_string()),
                        "disclosure_date": t.disclosure_date.map(|d| d.to_string()),
                        "partial": t.is_partial, "amount_min": t.amount_min, "amount_max": t.amount_max, "comment": t.comment,
                    })
                );
            }
        }
    }
    Ok(())
}

fn run_house(http: &Http, mut db: Option<&mut Db>, from: i32, to: i32) -> Result<()> {
    let known = match db.as_deref_mut() {
        Some(db) => {
            db.step("house", 0);
            db.known_filings("house")?
        }
        None => Default::default(),
    };
    let (mut loaded, mut empty, mut trades_found, mut failed) = (0, 0, 0, 0);
    for year in from..=to {
        let index = match house::fetch_index(http, year) {
            Ok(i) => i,
            Err(e) => {
                note(
                    &mut db,
                    Level::Warn,
                    &format!("house {year}: index unavailable: {e:#}"),
                );
                continue;
            }
        };
        let todo: Vec<_> = index
            .iter()
            .filter(|e| !known.contains(&e.doc_id))
            .collect();
        if let Some(d) = db.as_deref_mut() {
            d.add_total(todo.len() as u64);
        }
        note(
            &mut db,
            Level::Info,
            &format!("house {year}: {} PTRs, {} new", index.len(), todo.len()),
        );
        for entry in todo {
            progress::check_stop()?;
            let outcome = match progress::guard(|| house::fetch_filing(http, entry)) {
                Ok(trades) => {
                    trades_found += trades.len();
                    if trades.is_empty() {
                        empty += 1;
                    } else {
                        loaded += 1;
                    }
                    Ok(trades)
                }
                Err(e) => {
                    failed += 1;
                    note(
                        &mut db,
                        Level::Error,
                        &format!("house {} ({}): {e:#}", entry.doc_id, entry.name),
                    );
                    Err(format!("{e:#}"))
                }
            };
            match db.as_deref_mut() {
                Some(d) => d.save_filing(
                    "house",
                    &entry.doc_id,
                    Some(entry.year),
                    &entry.name,
                    outcome.as_deref().map_err(Clone::clone),
                )?,
                None => emit(None, outcome.as_deref().unwrap_or_default())?,
            }
            if let Some(d) = db.as_deref_mut() {
                d.tick(&format!("{year} · {} · {}", entry.name, entry.doc_id));
            }
        }
    }
    note(
        &mut db,
        Level::Info,
        &format!("house: {loaded} filings loaded ({trades_found} trades), {empty} with no stock trades, {failed} failed"),
    );
    Ok(())
}

fn run_senate(http: &Http, mut db: Option<&mut Db>, from: NaiveDate, to: NaiveDate) -> Result<()> {
    let known = match db.as_deref_mut() {
        Some(db) => {
            db.step("senate", 0);
            db.known_filings("senate")?
        }
        None => Default::default(),
    };
    let mut s = senate::Senate::connect(http)?;
    let reports = s.search(from, to)?;
    let todo: Vec<_> = reports
        .iter()
        .filter(|r| !known.contains(&r.report_id))
        .collect();
    if let Some(d) = db.as_deref_mut() {
        d.add_total(todo.len() as u64);
    }
    note(
        &mut db,
        Level::Info,
        &format!(
            "senate: {} electronic PTRs, {} new",
            reports.len(),
            todo.len()
        ),
    );
    let (mut trades_found, mut failed) = (0, 0);
    for r in todo {
        progress::check_stop()?;
        let outcome = match progress::guard(|| s.fetch_report(r)) {
            Ok(trades) => {
                trades_found += trades.len();
                Ok(trades)
            }
            Err(e) => {
                failed += 1;
                note(
                    &mut db,
                    Level::Error,
                    &format!(
                        "senate {} ({} {}): {e:#}",
                        r.report_id, r.first_name, r.last_name
                    ),
                );
                Err(format!("{e:#}"))
            }
        };
        match db.as_deref_mut() {
            Some(d) => {
                let name = format!("{} {}", r.first_name, r.last_name);
                let year = r.date_received.map(|d| chrono::Datelike::year(&d));
                d.save_filing(
                    "senate",
                    &r.report_id,
                    year,
                    &name,
                    outcome.as_deref().map_err(Clone::clone),
                )?;
            }
            None => emit(None, outcome.as_deref().unwrap_or_default())?,
        }
        if let Some(d) = db.as_deref_mut() {
            let when = r.date_received.map(|d| d.to_string()).unwrap_or_default();
            d.tick(&format!("{when} · {} {}", r.first_name, r.last_name));
        }
    }
    note(
        &mut db,
        Level::Info,
        &format!("senate: {trades_found} trades loaded, {failed} reports failed"),
    );
    Ok(())
}

fn run_committees(http: &Http, db: &mut Db, step: &str) -> Result<()> {
    db.step(step, 2);
    db.tick("downloading legislators and committees");
    let data = committees::fetch(http)?;
    let written = db.save_committees(&data)?;
    let leaders = data.memberships.iter().filter(|m| m.is_leader).count();
    db.log(
        Level::Info,
        &format!(
            "committees: {} politicians, {} committees, {} memberships ({leaders} chairs); {written} rows written",
            data.politicians.len(),
            data.committees.len(),
            data.memberships.len()
        ),
    );
    db.tick("linking trades to politicians");
    link_politicians(db, &data.politicians)
}

fn link_politicians(db: &mut Db, pols: &[Politician]) -> Result<()> {
    let unlinked = db.unlinked_trades()?;
    let links: Vec<(i64, String)> = unlinked
        .iter()
        .filter_map(|(id, chamber, name, sd)| {
            committees::match_politician(pols, chamber, name, sd.as_deref())
                .map(|p| (*id, p.bioguide_id.clone()))
        })
        .collect();
    db.link_trades(&links)?;
    db.log(
        Level::Info,
        &format!(
            "linked {}/{} trades to current legislators",
            links.len(),
            unlinked.len()
        ),
    );
    Ok(())
}

fn run_stocks(
    http: &Http,
    db: &mut Db,
    tickers: Vec<String>,
    sec_user_agent: Option<&str>,
) -> Result<()> {
    let explicit = !tickers.is_empty();
    let tickers = if explicit {
        tickers
    } else {
        db.traded_tickers()?
    };
    // Tickers known to be delisted are not requested from Yahoo every day.
    let delisted = db.delisted_tickers()?;
    let tickers: Vec<String> = tickers
        .into_iter()
        .filter(|t| explicit || !delisted.contains(t))
        .collect();
    db.step("stocks", tickers.len() as u64 + 1);
    let last = db.last_price_dates()?;
    let (mut updated, mut failed, mut written) = (0, 0, 0);
    let mut missing = Vec::new();
    let mut changed = Vec::new();
    for t in &tickers {
        progress::check_stop()?;
        let since = last.get(t).copied();
        match progress::guard(|| stocks::fetch(http, t, since)) {
            Ok((info, prices)) => {
                let n = db.save_stock(&info, &prices, since)?;
                if n > 0 {
                    changed.push(t.clone());
                }
                written += n;
                updated += 1;
            }
            Err(e) => {
                db.log(Level::Warn, &format!("stock {t}: {e:#}"));
                failed += 1;
                missing.push(t.clone());
            }
        }
        db.tick(&format!(
            "{t} ({})",
            if since.is_some() {
                "new days"
            } else {
                "10-year history"
            }
        ));
    }
    explain_missing(http, db, &missing, sec_user_agent)?;
    // Look-backs only move when a stock's prices do: refresh those, plus any
    // stock that has none yet.
    changed.extend(db.tickers_without_lookbacks()?);
    changed.sort();
    changed.dedup();
    let lookbacks = db.refresh_lookbacks(&changed)?;
    let named = db.backfill_stock_names()?;
    db.tick("look-back snapshots");
    db.log(
        Level::Info,
        &format!("stocks: {updated} updated, {failed} failed; {written} price/detail rows, {lookbacks} look-back rows, {named} names written"),
    );
    Ok(())
}

/// Look up on SEC EDGAR why tickers have no price data (checked at most monthly).
fn explain_missing(
    http: &Http,
    db: &mut Db,
    missing: &[String],
    sec_user_agent: Option<&str>,
) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let Some(ua) = sec_user_agent.filter(|u| u.contains('@')) else {
        db.log(
            Level::Warn,
            &format!("{} tickers have no price data; set SEC_USER_AGENT (with a contact email) to look up why on SEC EDGAR", missing.len()),
        );
        return Ok(());
    };
    let todo = db.tickers_needing_status(missing, 30)?;
    db.add_total(todo.len() as u64);
    let edgar = edgar::Edgar::new(http, ua);
    let mut found = 0;
    for t in &todo {
        progress::check_stop()?;
        match progress::guard(|| edgar.explain(t)) {
            Ok(d) => {
                if d.status == "delisted" {
                    found += 1;
                }
                db.log(Level::Info, &format!("stock {t}: {}", d.reason));
                db.save_stock_status(t, &d)?;
            }
            Err(e) => db.log(
                Level::Warn,
                &format!("stock {t}: EDGAR lookup failed: {e:#}"),
            ),
        }
        db.tick(&format!("{t} (SEC EDGAR)"));
    }
    db.log(
        Level::Info,
        &format!(
            "edgar: {found}/{} missing tickers explained as delisted",
            todo.len()
        ),
    );
    Ok(())
}

fn run_holdings(db: &mut Db, today: NaiveDate) -> Result<()> {
    db.step("holdings", 1);
    let h = holdings::compute(db.holding_trades()?, today);
    let written = db.save_holdings(&h)?;
    let open = h.iter().filter(|x| x.is_open).count();
    db.tick("holding periods");
    db.log(
        Level::Info,
        &format!(
            "holdings: {} periods ({open} still open); {written} rows written",
            h.len()
        ),
    );
    Ok(())
}

/// Trades of the same stock by different politicians this many days apart
/// (or less) count as made at the same time.
const COMMON_TRADE_WINDOW_DAYS: i64 = 7;

fn run_aggregate(db: &mut Db) -> Result<()> {
    db.step("aggregate", 1);
    let n = db.refresh_aggregates()? + db.refresh_common_trades(COMMON_TRADE_WINDOW_DAYS)?;
    db.tick("summary tables");
    db.log(Level::Info, &format!("aggregate: {n} summary rows written"));
    Ok(())
}

fn run_roi(db: &mut Db) -> Result<()> {
    db.step("roi", 1);
    let n = db.record_entry_prices()?;
    db.tick("entry prices");
    db.log(
        Level::Info,
        &format!("roi: entry prices recorded for {n} new trades"),
    );
    Ok(())
}
