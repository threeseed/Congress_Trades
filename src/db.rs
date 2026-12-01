//! PostgreSQL persistence.

use crate::committees::Dataset;
use crate::holdings::{Holding, HoldingTrade};
use crate::model::Trade;
use crate::roi::TradeReturn;
use crate::stocks::{DailyPrice, Lookback, StockInfo};
use anyhow::Result;
use chrono::NaiveDate;
use postgres::{Client, NoTls};
use std::collections::HashSet;
use std::sync::Arc;

pub const SCHEMA: &str = include_str!("../schema/schema.sql");

pub struct Db(pub Client);

/// libpq's `verify-full` / `verify-ca` (used by PlanetScale connection strings)
/// are not understood by the Rust driver; certificates are always verified
/// against the Mozilla roots here, so map them to `require`.
pub fn normalise_sslmode(url: &str) -> String {
    url.replace("sslmode=verify-full", "sslmode=require")
        .replace("sslmode=verify-ca", "sslmode=require")
}

/// (trade_id, chamber, politician name, state/district)
pub type UnlinkedTrade = (i64, String, String, Option<String>);
/// (trade_id, ticker, disclosure or trade date, transaction type)
pub type RoiInput = (i64, String, NaiveDate, Option<char>);

impl Db {
    /// Connect with TLS (verified against the Mozilla root store) unless the
    /// URL says `sslmode=disable`.
    pub fn connect(url: &str) -> Result<Self> {
        let url = &normalise_sslmode(url);
        if url.contains("sslmode=disable") {
            return Ok(Self(Client::connect(url, NoTls)?));
        }
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let tls = tokio_postgres_rustls::MakeRustlsConnect::new(config);
        Ok(Self(Client::connect(url, tls)?))
    }

    pub fn init(&mut self) -> Result<()> {
        self.0.batch_execute(SCHEMA)?;
        Ok(())
    }

    pub fn known_filings(&mut self, chamber: &str) -> Result<HashSet<String>> {
        Ok(self
            .0
            .query(
                "SELECT DISTINCT filing_id FROM trades WHERE chamber = $1",
                &[&chamber],
            )?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }

    /// Insert trades; re-imports of the same filing row are ignored.
    pub fn insert_trades(
        &mut self,
        trades: &[Trade],
        bioguide: &dyn Fn(&Trade) -> Option<String>,
    ) -> Result<u64> {
        let mut tx = self.0.transaction()?;
        let stmt = tx.prepare(
            "INSERT INTO trades (chamber, filing_id, row_num, filing_year, politician_name, bioguide_id, state_district,
                owner, ticker, asset_name, asset_type, transaction_type, transaction_date, disclosure_date,
                amount_min, amount_max, comment, is_partial)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15::float8,$16::float8,$17,$18)
             ON CONFLICT (chamber, filing_id, row_num) DO NOTHING",
        )?;
        let mut n = 0;
        for t in trades {
            let tx_type = t.transaction_type.map(String::from);
            n += tx.execute(
                &stmt,
                &[
                    &t.chamber.as_str(),
                    &t.filing_id,
                    &t.row_num,
                    &t.filing_year,
                    &t.politician_name,
                    &bioguide(t),
                    &t.state_district,
                    &t.owner,
                    &t.ticker,
                    &t.asset_name,
                    &t.asset_type,
                    &tx_type,
                    &t.transaction_date,
                    &t.disclosure_date,
                    &t.amount_min,
                    &t.amount_max,
                    &t.comment,
                    &t.is_partial,
                ],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn save_committees(&mut self, d: &Dataset) -> Result<()> {
        let mut tx = self.0.transaction()?;
        for p in &d.politicians {
            tx.execute(
                "INSERT INTO politicians (bioguide_id, full_name, first_name, last_name, chamber, state, district, party)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
                 ON CONFLICT (bioguide_id) DO UPDATE SET full_name=EXCLUDED.full_name, first_name=EXCLUDED.first_name,
                   last_name=EXCLUDED.last_name, chamber=EXCLUDED.chamber, state=EXCLUDED.state,
                   district=EXCLUDED.district, party=EXCLUDED.party",
                &[&p.bioguide_id, &p.full_name, &p.first_name, &p.last_name, &p.chamber, &p.state, &p.district, &p.party],
            )?;
        }
        for c in &d.committees {
            tx.execute(
                "INSERT INTO committees (code, name, chamber, parent_code) VALUES ($1,$2,$3,$4)
                 ON CONFLICT (code) DO UPDATE SET name=EXCLUDED.name, chamber=EXCLUDED.chamber, parent_code=EXCLUDED.parent_code",
                &[&c.code, &c.name, &c.chamber, &c.parent_code],
            )?;
        }
        // Memberships are a current snapshot: replace wholesale.
        tx.execute("DELETE FROM committee_memberships", &[])?;
        let known: HashSet<&str> = d
            .politicians
            .iter()
            .map(|p| p.bioguide_id.as_str())
            .collect();
        let codes: HashSet<&str> = d.committees.iter().map(|c| c.code.as_str()).collect();
        for m in &d.memberships {
            if !known.contains(m.bioguide_id.as_str()) || !codes.contains(m.committee_code.as_str())
            {
                continue;
            }
            tx.execute(
                "INSERT INTO committee_memberships (bioguide_id, committee_code, title, rank, party_side, is_leader, is_ranking)
                 VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
                &[&m.bioguide_id, &m.committee_code, &m.title, &m.rank, &m.party_side, &m.is_leader, &m.is_ranking],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Trades without a linked politician: (trade_id, chamber, name, state_district).
    pub fn unlinked_trades(&mut self) -> Result<Vec<UnlinkedTrade>> {
        Ok(self
            .0
            .query("SELECT trade_id, chamber, politician_name, state_district FROM trades WHERE bioguide_id IS NULL", &[])?
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect())
    }

    pub fn link_trade(&mut self, trade_id: i64, bioguide: &str) -> Result<()> {
        self.0.execute(
            "UPDATE trades SET bioguide_id = $1 WHERE trade_id = $2",
            &[&bioguide, &trade_id],
        )?;
        Ok(())
    }

    pub fn traded_tickers(&mut self) -> Result<Vec<String>> {
        Ok(self
            .0
            .query(
                "SELECT DISTINCT ticker FROM trades WHERE ticker IS NOT NULL ORDER BY ticker",
                &[],
            )?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }

    pub fn save_stock(
        &mut self,
        info: &StockInfo,
        prices: &[DailyPrice],
        lookbacks: &[Lookback],
    ) -> Result<()> {
        let mut tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO stocks (ticker, name, exchange, currency, instrument_type, updated_at)
             VALUES ($1,$2,$3,$4,$5,now())
             ON CONFLICT (ticker) DO UPDATE SET name=COALESCE(EXCLUDED.name, stocks.name), exchange=EXCLUDED.exchange,
               currency=EXCLUDED.currency, instrument_type=EXCLUDED.instrument_type, updated_at=now()",
            &[&info.ticker, &info.name, &info.exchange, &info.currency, &info.instrument_type],
        )?;
        let stmt = tx.prepare(
            "INSERT INTO stock_prices (ticker, date, open, high, low, close, adj_close, volume)
             VALUES ($1,$2,$3::float8,$4::float8,$5::float8,$6::float8,$7::float8,$8)
             ON CONFLICT (ticker, date) DO UPDATE SET open=EXCLUDED.open, high=EXCLUDED.high, low=EXCLUDED.low,
               close=EXCLUDED.close, adj_close=EXCLUDED.adj_close, volume=EXCLUDED.volume",
        )?;
        for p in prices {
            tx.execute(
                &stmt,
                &[
                    &info.ticker,
                    &p.date,
                    &p.open,
                    &p.high,
                    &p.low,
                    &p.close,
                    &p.adj_close,
                    &p.volume,
                ],
            )?;
        }
        for l in lookbacks {
            tx.execute(
                "INSERT INTO stock_price_lookbacks (ticker, period, as_of, price_date, close, change_pct)
                 VALUES ($1,$2,$3,$4,$5::float8,$6::float8)
                 ON CONFLICT (ticker, period) DO UPDATE SET as_of=EXCLUDED.as_of, price_date=EXCLUDED.price_date,
                   close=EXCLUDED.close, change_pct=EXCLUDED.change_pct",
                &[&info.ticker, &l.period, &l.as_of, &l.price_date, &l.close, &l.change_pct],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Fill in a missing asset name from the filings when Yahoo has none.
    pub fn backfill_stock_names(&mut self) -> Result<u64> {
        Ok(self.0.execute(
            "UPDATE stocks s SET name = t.asset_name
             FROM (SELECT DISTINCT ON (ticker) ticker, asset_name FROM trades
                   WHERE asset_name IS NOT NULL ORDER BY ticker, disclosure_date DESC NULLS LAST) t
             WHERE s.ticker = t.ticker AND s.name IS NULL",
            &[],
        )?)
    }

    pub fn prices(&mut self, ticker: &str) -> Result<Vec<DailyPrice>> {
        Ok(self
            .0
            .query(
                "SELECT date, open::float8, high::float8, low::float8, close::float8, adj_close::float8, volume
                 FROM stock_prices WHERE ticker = $1 ORDER BY date",
                &[&ticker],
            )?
            .iter()
            .map(|r| DailyPrice {
                date: r.get(0),
                open: r.get(1),
                high: r.get(2),
                low: r.get(3),
                close: r.get(4),
                adj_close: r.get(5),
                volume: r.get(6),
            })
            .collect())
    }

    /// Trades with a ticker: (trade_id, ticker, disclosure date or trade date, tx type).
    pub fn trades_for_roi(&mut self) -> Result<Vec<RoiInput>> {
        Ok(self
            .0
            .query(
                "SELECT trade_id, ticker, COALESCE(disclosure_date, transaction_date), transaction_type::text
                 FROM trades WHERE ticker IS NOT NULL AND COALESCE(disclosure_date, transaction_date) IS NOT NULL
                 ORDER BY ticker",
                &[],
            )?
            .iter()
            .map(|r| {
                let t: Option<String> = r.get(3);
                (r.get(0), r.get(1), r.get(2), t.and_then(|s| s.chars().next()))
            })
            .collect())
    }

    pub fn holding_trades(&mut self) -> Result<Vec<HoldingTrade>> {
        Ok(self
            .0
            .query(
                "SELECT trade_id, COALESCE(bioguide_id, politician_name), COALESCE(owner, ''), ticker,
                        transaction_type::text, is_partial, transaction_date
                 FROM trades
                 WHERE ticker IS NOT NULL AND transaction_date IS NOT NULL AND transaction_type IN ('P', 'S')",
                &[],
            )?
            .iter()
            .map(|r| {
                let ty: String = r.get(4);
                HoldingTrade {
                    trade_id: r.get(0),
                    key: (r.get(1), r.get(2), r.get(3)),
                    tx_type: ty.chars().next().unwrap_or(' '),
                    is_partial: r.get(5),
                    date: r.get(6),
                }
            })
            .collect())
    }

    /// Replace all holding periods (they are recomputed from scratch).
    pub fn save_holdings(&mut self, holdings: &[Holding], as_of: NaiveDate) -> Result<()> {
        let mut tx = self.0.transaction()?;
        tx.execute("DELETE FROM holding_periods", &[])?;
        let stmt = tx.prepare(
            "INSERT INTO holding_periods (purchase_trade_id, sale_trade_id, purchase_date, sale_date, days_held, is_open, computed_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )?;
        for h in holdings {
            let days = h.days_held.map(|d| d as i32);
            tx.execute(
                &stmt,
                &[
                    &h.purchase_trade_id,
                    &h.sale_trade_id,
                    &h.purchase_date,
                    &h.sale_date,
                    &days,
                    &h.is_open,
                    &as_of,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn save_return(&mut self, trade_id: i64, r: &TradeReturn) -> Result<()> {
        self.0.execute(
            "INSERT INTO trade_returns (trade_id, disclosure_price_date, disclosure_price, latest_price_date, latest_price,
                roi_pct, directional_roi_pct, computed_at)
             VALUES ($1,$2,$3::float8,$4,$5::float8,$6::float8,$7::float8,now())
             ON CONFLICT (trade_id) DO UPDATE SET disclosure_price_date=EXCLUDED.disclosure_price_date,
               disclosure_price=EXCLUDED.disclosure_price, latest_price_date=EXCLUDED.latest_price_date,
               latest_price=EXCLUDED.latest_price, roi_pct=EXCLUDED.roi_pct,
               directional_roi_pct=EXCLUDED.directional_roi_pct, computed_at=now()",
            &[
                &trade_id,
                &r.disclosure_price_date,
                &r.disclosure_price,
                &r.latest_price_date,
                &r.latest_price,
                &r.roi_pct,
                &r.directional_roi_pct,
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sslmode() {
        assert_eq!(
            super::normalise_sslmode(
                "postgresql://u:p@h.horizon.psdb.cloud:5432/postgres?sslmode=verify-full"
            ),
            "postgresql://u:p@h.horizon.psdb.cloud:5432/postgres?sslmode=require"
        );
        assert!("postgresql://u:p@h:5432/postgres?sslmode=require"
            .parse::<postgres::Config>()
            .is_ok());
    }
}
