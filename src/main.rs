//! Congress Trades: ETL for U.S. House and Senate stock trade disclosures.

mod committees;
mod db;
mod holdings;
mod house;
mod http;
mod model;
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
    let http = Http::new(cli.delay_ms)?;
    let db = || -> Result<Db> {
        Ok(Db(
            match (&cli.d1_account_id, &cli.d1_database_id, &cli.d1_api_token) {
                (Some(a), Some(d), Some(t)) => store::Backend::d1(a, d, t)?,
                _ => store::Backend::sqlite(&cli.sqlite)?,
            },
        ))
    };
    let today = Local::now().date_naive();
    match cli.cmd {
        Cmd::InitDb => db()?.init(),
        Cmd::Committees => run_committees(&http, &mut db()?),
        Cmd::House {
            from_year,
            to_year,
            print,
        } => {
            let mut db = if print { None } else { Some(db()?) };
            run_house(
                &http,
                db.as_mut(),
                from_year,
                to_year.unwrap_or(today.year()),
            )
        }
        Cmd::Senate { from, to, print } => {
            let mut db = if print { None } else { Some(db()?) };
            run_senate(&http, db.as_mut(), from, to.unwrap_or(today))
        }
        Cmd::Stocks { tickers } => run_stocks(&http, &mut db()?, tickers),
        Cmd::Holdings => run_holdings(&mut db()?, today),
        Cmd::Roi => run_roi(&mut db()?),
        Cmd::All { from_year } => {
            let mut db = db()?;
            db.init()?;
            run_committees(&http, &mut db)?;
            run_house(&http, Some(&mut db), from_year, today.year())?;
            let from = NaiveDate::from_ymd_opt(from_year, 1, 1).unwrap_or(today);
            run_senate(&http, Some(&mut db), from, today)?;
            run_committees(&http, &mut db)?;
            run_stocks(&http, &mut db, vec![])?;
            run_holdings(&mut db, today)?;
            run_roi(&mut db)
        }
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
        Some(db) => db.known_filings("house")?,
        None => Default::default(),
    };
    for year in from..=to {
        let index = match house::fetch_index(http, year) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("house {year}: index unavailable: {e:#}");
                continue;
            }
        };
        let todo: Vec<_> = index
            .iter()
            .filter(|e| !known.contains(&e.doc_id))
            .collect();
        eprintln!("house {year}: {} PTRs, {} new", index.len(), todo.len());
        for entry in todo {
            match house::fetch_filing(http, entry) {
                Ok(trades) => emit(db.as_deref_mut(), &trades)?,
                Err(e) => eprintln!("house {}: {e:#}", entry.doc_id),
            }
        }
    }
    Ok(())
}

fn run_senate(http: &Http, mut db: Option<&mut Db>, from: NaiveDate, to: NaiveDate) -> Result<()> {
    let known = match db.as_deref_mut() {
        Some(db) => db.known_filings("senate")?,
        None => Default::default(),
    };
    let s = senate::Senate::connect(http)?;
    let reports = s.search(from, to)?;
    let todo: Vec<_> = reports
        .iter()
        .filter(|r| !known.contains(&r.report_id))
        .collect();
    eprintln!(
        "senate: {} electronic PTRs, {} new",
        reports.len(),
        todo.len()
    );
    for r in todo {
        match s.fetch_report(r) {
            Ok(trades) => emit(db.as_deref_mut(), &trades)?,
            Err(e) => eprintln!("senate {}: {e:#}", r.report_id),
        }
    }
    Ok(())
}

fn run_committees(http: &Http, db: &mut Db) -> Result<()> {
    let data = committees::fetch(http)?;
    let written = db.save_committees(&data)?;
    let leaders = data.memberships.iter().filter(|m| m.is_leader).count();
    eprintln!(
        "committees: {} politicians, {} committees, {} memberships ({leaders} chairs); {written} rows written",
        data.politicians.len(),
        data.committees.len(),
        data.memberships.len()
    );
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
    eprintln!(
        "linked {}/{} trades to current legislators",
        links.len(),
        unlinked.len()
    );
    Ok(())
}

fn run_stocks(http: &Http, db: &mut Db, tickers: Vec<String>) -> Result<()> {
    let tickers = if tickers.is_empty() {
        db.traded_tickers()?
    } else {
        tickers
    };
    let last = db.last_price_dates()?;
    let (mut updated, mut failed, mut written) = (Vec::new(), 0, 0);
    for t in &tickers {
        let since = last.get(t).copied();
        match stocks::fetch(http, t, since) {
            Ok((info, prices)) => {
                written += db.save_stock(&info, &prices, since)?;
                updated.push(t.clone());
            }
            Err(e) => {
                eprintln!("stock {t}: {e:#}");
                failed += 1;
            }
        }
    }
    // Upserts only write look-backs whose values changed.
    let priced = db.priced_tickers()?;
    let lookbacks = db.refresh_lookbacks(&priced)?;
    let named = db.backfill_stock_names()?;
    eprintln!(
        "stocks: {} updated, {failed} failed; {written} price/detail rows, {lookbacks} look-back rows, {named} names written",
        updated.len()
    );
    Ok(())
}

fn run_holdings(db: &mut Db, today: NaiveDate) -> Result<()> {
    let h = holdings::compute(db.holding_trades()?, today);
    let written = db.save_holdings(&h)?;
    let open = h.iter().filter(|x| x.is_open).count();
    eprintln!(
        "holdings: {} periods ({open} still open); {written} rows written",
        h.len()
    );
    Ok(())
}

fn run_roi(db: &mut Db) -> Result<()> {
    let n = db.record_entry_prices()?;
    eprintln!("roi: entry prices recorded for {n} new trades");
    Ok(())
}
