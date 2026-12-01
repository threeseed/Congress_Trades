//! Holding periods: how long a politician held a stock.
//!
//! Disclosures give amount ranges, not share counts, so positions are matched
//! by lot, first-in first-out, per (politician, owner, ticker):
//! - a purchase opens a lot;
//! - a partial sale is paired with the oldest open lot, which stays open;
//! - a full sale is paired with every open lot and closes them all;
//! - a sale with no earlier purchase on record has an unknown start;
//! - lots never sold are open and measured up to `as_of`.

use chrono::NaiveDate;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct HoldingTrade {
    pub trade_id: i64,
    /// Politician key (bioguide id, else the filed name), owner and ticker.
    pub key: (String, String, String),
    pub tx_type: char,
    pub is_partial: bool,
    pub date: NaiveDate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Holding {
    pub purchase_trade_id: Option<i64>,
    pub sale_trade_id: Option<i64>,
    pub purchase_date: Option<NaiveDate>,
    pub sale_date: Option<NaiveDate>,
    /// Days from purchase to sale (or to `as_of` while open); None if the purchase is unknown.
    pub days_held: Option<i64>,
    pub is_open: bool,
}

pub fn compute(mut trades: Vec<HoldingTrade>, as_of: NaiveDate) -> Vec<Holding> {
    trades.sort_by(|a, b| {
        (&a.key, a.date, a.tx_type != 'P', a.trade_id).cmp(&(
            &b.key,
            b.date,
            b.tx_type != 'P',
            b.trade_id,
        ))
    });
    let mut groups: BTreeMap<&(String, String, String), Vec<&HoldingTrade>> = BTreeMap::new();
    for t in &trades {
        groups.entry(&t.key).or_default().push(t);
    }
    let mut out = Vec::new();
    for group in groups.values() {
        let mut open: Vec<&HoldingTrade> = Vec::new();
        for t in group {
            match t.tx_type {
                'P' => open.push(t),
                'S' => {
                    let closing: Vec<&HoldingTrade> = if open.is_empty() {
                        vec![]
                    } else if t.is_partial {
                        vec![open[0]]
                    } else {
                        std::mem::take(&mut open)
                    };
                    if closing.is_empty() {
                        out.push(Holding {
                            purchase_trade_id: None,
                            sale_trade_id: Some(t.trade_id),
                            purchase_date: None,
                            sale_date: Some(t.date),
                            days_held: None,
                            is_open: false,
                        });
                    }
                    for p in closing {
                        out.push(Holding {
                            purchase_trade_id: Some(p.trade_id),
                            sale_trade_id: Some(t.trade_id),
                            purchase_date: Some(p.date),
                            sale_date: Some(t.date),
                            days_held: Some((t.date - p.date).num_days()),
                            is_open: false,
                        });
                    }
                }
                _ => {}
            }
        }
        for p in open {
            out.push(Holding {
                purchase_trade_id: Some(p.trade_id),
                sale_trade_id: None,
                purchase_date: Some(p.date),
                sale_date: None,
                days_held: Some((as_of - p.date).num_days().max(0)),
                is_open: true,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2024, m, day).unwrap()
    }
    fn t(id: i64, ticker: &str, ty: char, partial: bool, date: NaiveDate) -> HoldingTrade {
        HoldingTrade {
            trade_id: id,
            key: ("P1".into(), "Self".into(), ticker.into()),
            tx_type: ty,
            is_partial: partial,
            date,
        }
    }

    #[test]
    fn fifo_matching() {
        let h = compute(
            vec![
                t(1, "AAPL", 'P', false, d(1, 1)),
                t(2, "AAPL", 'P', false, d(2, 1)),
                t(3, "AAPL", 'S', true, d(3, 1)), // partial: pairs with lot 1, which stays open
                t(4, "AAPL", 'S', false, d(4, 1)), // full: closes lots 1 and 2
                t(5, "AAPL", 'P', false, d(5, 1)), // still open
                t(6, "MSFT", 'S', false, d(1, 10)), // no purchase on record
            ],
            d(6, 1),
        );
        let find = |p: Option<i64>, s: Option<i64>| {
            h.iter()
                .find(|x| x.purchase_trade_id == p && x.sale_trade_id == s)
                .unwrap()
        };
        assert_eq!(h.len(), 5);
        assert_eq!(find(Some(1), Some(3)).days_held, Some(60));
        assert_eq!(find(Some(1), Some(4)).days_held, Some(91));
        assert_eq!(find(Some(2), Some(4)).days_held, Some(60));
        let open = find(Some(5), None);
        assert!(open.is_open);
        assert_eq!(open.days_held, Some(31));
        assert_eq!(find(None, Some(6)).days_held, None);
    }

    #[test]
    fn same_day_buy_then_sell() {
        let h = compute(
            vec![
                t(2, "X", 'S', false, d(1, 1)),
                t(1, "X", 'P', false, d(1, 1)),
            ],
            d(2, 1),
        );
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].days_held, Some(0));
    }
}
