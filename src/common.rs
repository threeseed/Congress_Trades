//! Common trades: the same stock bought (or sold) by several politicians at
//! about the same time.
//!
//! Trades of one ticker and direction are sorted by date and chained into a
//! group while each trade is within `window_days` of the previous one; groups
//! with at least `min_politicians` distinct politicians are kept.

use chrono::NaiveDate;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq)]
pub struct TradeRef {
    pub trade_id: i64,
    pub ticker: String,
    pub tx_type: char,
    pub date: NaiveDate,
    /// Politician key: bioguide id, else the filed name.
    pub who: String,
    pub name: String,
    pub amount: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub key: String,
    pub ticker: String,
    pub tx_type: char,
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// (key, display name) of each distinct politician, in order of first trade.
    pub politicians: Vec<(String, String)>,
    pub trade_ids: Vec<i64>,
    pub volume: f64,
}

pub fn group(mut trades: Vec<TradeRef>, window_days: i64, min_politicians: usize) -> Vec<Group> {
    trades.sort_by(|a, b| {
        (&a.ticker, a.tx_type, a.date, a.trade_id).cmp(&(&b.ticker, b.tx_type, b.date, b.trade_id))
    });
    let mut by_series: BTreeMap<(String, char), Vec<TradeRef>> = BTreeMap::new();
    for t in trades {
        by_series
            .entry((t.ticker.clone(), t.tx_type))
            .or_default()
            .push(t);
    }
    let mut out = Vec::new();
    for ((ticker, tx_type), series) in by_series {
        let mut chunk: Vec<&TradeRef> = Vec::new();
        let mut flush = |chunk: &mut Vec<&TradeRef>| {
            let mut seen = BTreeSet::new();
            let politicians: Vec<(String, String)> = chunk
                .iter()
                .filter(|t| seen.insert(t.who.clone()))
                .map(|t| (t.who.clone(), t.name.clone()))
                .collect();
            if politicians.len() >= min_politicians {
                let start = chunk[0].date;
                out.push(Group {
                    key: format!("{ticker}|{tx_type}|{start}"),
                    ticker: ticker.clone(),
                    tx_type,
                    start,
                    end: chunk[chunk.len() - 1].date,
                    politicians,
                    trade_ids: chunk.iter().map(|t| t.trade_id).collect(),
                    volume: chunk.iter().map(|t| t.amount).sum(),
                });
            }
            chunk.clear();
        };
        for t in &series {
            if chunk
                .last()
                .is_some_and(|p| (t.date - p.date).num_days() > window_days)
            {
                flush(&mut chunk);
            }
            chunk.push(t);
        }
        if !chunk.is_empty() {
            flush(&mut chunk);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: i64, ticker: &str, ty: char, day: u32, who: &str) -> TradeRef {
        TradeRef {
            trade_id: id,
            ticker: ticker.into(),
            tx_type: ty,
            date: NaiveDate::from_ymd_opt(2024, 3, day).unwrap(),
            who: who.into(),
            name: format!("Name {who}"),
            amount: 1000.0,
        }
    }

    #[test]
    fn groups_close_trades_by_different_politicians() {
        let g = group(
            vec![
                t(1, "NVDA", 'P', 1, "A"),
                t(2, "NVDA", 'P', 4, "B"),
                t(3, "NVDA", 'P', 9, "C"), // chained: within 7 days of the previous trade
                t(4, "NVDA", 'P', 28, "D"), // too far: starts a new (single-person) group
                t(5, "NVDA", 'S', 2, "E"), // a sale is a different series
                t(6, "AAPL", 'P', 1, "A"),
                t(7, "AAPL", 'P', 2, "A"), // same politician twice: not common
            ],
            7,
            2,
        );
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].key, "NVDA|P|2024-03-01");
        assert_eq!(g[0].end, NaiveDate::from_ymd_opt(2024, 3, 9).unwrap());
        assert_eq!(g[0].politicians.len(), 3);
        assert_eq!(g[0].trade_ids, vec![1, 2, 3]);
        assert_eq!(g[0].volume, 3000.0);
    }

    #[test]
    fn same_day_only() {
        let g = group(vec![t(1, "X", 'P', 1, "A"), t(2, "X", 'P', 2, "B")], 0, 2);
        assert!(g.is_empty());
        let g = group(vec![t(1, "X", 'P', 1, "A"), t(2, "X", 'P', 1, "B")], 0, 2);
        assert_eq!(g.len(), 1);
    }
}
