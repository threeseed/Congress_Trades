//! Congress Trades: ETL for U.S. House and Senate stock trade disclosures.

mod committees;
mod db;
mod holdings;
mod house;
mod http;
mod model;
mod roi;
mod senate;
mod stocks;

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
    /// PostgreSQL connection string, e.g. postgres://user:pass@localhost/congress
    #[arg(long, env = "DATABASE_URL", global = true)]
    database_url: Option<String>,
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
    /// Fetch names, 10 years of daily prices and look-back snapshots for every traded ticker.
    Stocks {
        /// Only these tickers (default: all tickers seen in trades).
        #[arg(long, value_delimiter = ',')]
        tickers: Vec<String>,
    },
    /// Compute how long each position was held (FIFO lot matching).
    Holdings,
    /// Compute ROI since disclosure for every trade.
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
        Db::connect(
            cli.database_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("set DATABASE_URL or --database-url"))?,
        )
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
            db.insert_trades(trades, &|_| None)?;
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
    db.save_committees(&data)?;
    let leaders = data.memberships.iter().filter(|m| m.is_leader).count();
    eprintln!(
        "committees: {} politicians, {} committees, {} memberships ({leaders} chairs)",
        data.politicians.len(),
        data.committees.len(),
        data.memberships.len()
    );
    link_politicians(db, &data.politicians)
}

fn link_politicians(db: &mut Db, pols: &[Politician]) -> Result<()> {
    let mut linked = 0;
    let unlinked = db.unlinked_trades()?;
    for (id, chamber, name, sd) in &unlinked {
        if let Some(p) = committees::match_politician(pols, chamber, name, sd.as_deref()) {
            db.link_trade(*id, &p.bioguide_id)?;
            linked += 1;
        }
    }
    eprintln!(
        "linked {linked}/{} trades to current legislators",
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
    let (mut ok, mut failed) = (0, 0);
    for t in &tickers {
        match stocks::fetch(http, t) {
            Ok((info, prices)) => {
                db.save_stock(&info, &prices, &stocks::lookbacks(&prices))?;
                ok += 1;
            }
            Err(e) => {
                eprintln!("stock {t}: {e:#}");
                failed += 1;
            }
        }
    }
    let named = db.backfill_stock_names()?;
    eprintln!("stocks: {ok} updated, {failed} failed, {named} names from filings");
    Ok(())
}

fn run_holdings(db: &mut Db, today: NaiveDate) -> Result<()> {
    let h = holdings::compute(db.holding_trades()?, today);
    db.save_holdings(&h, today)?;
    let open = h.iter().filter(|x| x.is_open).count();
    eprintln!("holdings: {} periods ({open} still open)", h.len());
    Ok(())
}

fn run_roi(db: &mut Db) -> Result<()> {
    let trades = db.trades_for_roi()?;
    let (mut done, mut current, mut prices) = (0, String::new(), Vec::new());
    for (id, ticker, date, tx) in &trades {
        if *ticker != current {
            prices = db.prices(ticker)?;
            current.clone_from(ticker);
        }
        if let Some(r) = roi::compute(&prices, *date, *tx) {
            db.save_return(*id, &r)?;
            done += 1;
        }
    }
    eprintln!("roi: computed for {done}/{} trades", trades.len());
    Ok(())
}
