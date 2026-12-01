//! Stock details and daily price history from Yahoo Finance's chart API,
//! plus look-back price snapshots.

use crate::http::Http;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Days, NaiveDate};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StockInfo {
    pub ticker: String,
    pub name: Option<String>,
    pub exchange: Option<String>,
    pub currency: Option<String>,
    pub instrument_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DailyPrice {
    pub date: NaiveDate,
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: f64,
    pub adj_close: Option<f64>,
    pub volume: Option<i64>,
}

#[derive(Deserialize)]
struct ChartResp {
    chart: Chart,
}
#[derive(Deserialize)]
struct Chart {
    result: Option<Vec<ChartResult>>,
    error: Option<serde_json::Value>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChartResult {
    meta: Meta,
    #[serde(default)]
    timestamp: Vec<i64>,
    indicators: Indicators,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    long_name: Option<String>,
    short_name: Option<String>,
    full_exchange_name: Option<String>,
    exchange_name: Option<String>,
    currency: Option<String>,
    instrument_type: Option<String>,
    exchange_timezone_name: Option<String>,
    gmtoffset: Option<i64>,
}
#[derive(Deserialize)]
struct Indicators {
    quote: Vec<Quote>,
    adjclose: Option<Vec<AdjClose>>,
}
#[derive(Deserialize)]
struct Quote {
    open: Option<Vec<Option<f64>>>,
    high: Option<Vec<Option<f64>>>,
    low: Option<Vec<Option<f64>>>,
    close: Option<Vec<Option<f64>>>,
    volume: Option<Vec<Option<i64>>>,
}
#[derive(Deserialize)]
struct AdjClose {
    adjclose: Option<Vec<Option<f64>>>,
}

/// Yahoo uses `-` for share classes (BRK.B -> BRK-B).
pub fn yahoo_symbol(ticker: &str) -> String {
    ticker.replace('.', "-")
}

/// Fetch details and daily prices: the full 10 years for a new ticker, or
/// only the days since `since` (minus a small overlap) for one already stored.
pub fn fetch(
    http: &Http,
    ticker: &str,
    since: Option<NaiveDate>,
) -> Result<(StockInfo, Vec<DailyPrice>)> {
    let range = match since.and_then(|d| d.checked_sub_days(Days::new(5))) {
        Some(from) => format!(
            "period1={}&period2={}",
            from.and_hms_opt(0, 0, 0)
                .map_or(0, |t| t.and_utc().timestamp()),
            chrono::Utc::now().timestamp()
        ),
        None => "range=10y".to_string(),
    };
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{}?{range}&interval=1d&includeAdjustedClose=true",
        yahoo_symbol(ticker)
    );
    parse_chart(ticker, &http.get_text(&url)?)
}

pub fn parse_chart(ticker: &str, json: &str) -> Result<(StockInfo, Vec<DailyPrice>)> {
    let resp: ChartResp = serde_json::from_str(json)?;
    if let Some(e) = resp.chart.error.filter(|e| !e.is_null()) {
        return Err(anyhow!("yahoo error for {ticker}: {e}"));
    }
    let r = resp
        .chart
        .result
        .and_then(|v| v.into_iter().next())
        .ok_or_else(|| anyhow!("no chart for {ticker}"))?;
    let m = &r.meta;
    let info = StockInfo {
        ticker: ticker.to_string(),
        name: m.long_name.clone().or(m.short_name.clone()),
        exchange: m.full_exchange_name.clone().or(m.exchange_name.clone()),
        currency: m.currency.clone(),
        instrument_type: m.instrument_type.clone(),
    };
    let _ = &m.exchange_timezone_name;
    let offset = m.gmtoffset.unwrap_or(0);
    let q = r.indicators.quote.first();
    let col = |v: Option<&Option<Vec<Option<f64>>>>, i: usize| {
        v.and_then(|o| o.as_ref())
            .and_then(|c| c.get(i).copied().flatten())
    };
    let adj = r
        .indicators
        .adjclose
        .as_ref()
        .and_then(|a| a.first())
        .and_then(|a| a.adjclose.as_ref());
    let mut prices = Vec::new();
    for (i, ts) in r.timestamp.iter().enumerate() {
        let Some(close) = col(q.map(|q| &q.close), i) else {
            continue;
        };
        let Some(dt) = DateTime::from_timestamp(ts + offset, 0) else {
            continue;
        };
        let date = dt.date_naive();
        let p = DailyPrice {
            date,
            open: col(q.map(|q| &q.open), i),
            high: col(q.map(|q| &q.high), i),
            low: col(q.map(|q| &q.low), i),
            close,
            adj_close: adj.and_then(|a| a.get(i).copied().flatten()),
            volume: q
                .and_then(|q| q.volume.as_ref())
                .and_then(|v| v.get(i).copied().flatten()),
        };
        // Yahoo sometimes repeats the last bar intraday; keep the latest.
        if prices.last().is_some_and(|l: &DailyPrice| l.date == date) {
            prices.pop();
        }
        prices.push(p);
    }
    Ok((info, prices))
}

/// Look-back periods: 1d, 1w, 2w, 1m..12m, 1y..10y.
pub fn periods() -> Vec<String> {
    let mut v = vec!["1d".to_string(), "1w".into(), "2w".into()];
    v.extend((1..=12).map(|m| format!("{m}m")));
    v.extend((1..=10).map(|y| format!("{y}y")));
    v
}

/// SQLite `date()` modifier for a look-back period (e.g. `3m` -> `-3 months`).
pub fn sqlite_modifier(period: &str) -> String {
    let (n, unit) = period.split_at(period.len() - 1);
    let n: u32 = n.parse().unwrap_or(0);
    match unit {
        "d" => format!("-{n} days"),
        "w" => format!("-{} days", 7 * n),
        "m" => format!("-{n} months"),
        _ => format!("-{n} years"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_parsing() {
        let json = r#"{"chart":{"result":[{"meta":{"currency":"USD","symbol":"AAPL","exchangeName":"NMS","fullExchangeName":"NasdaqGS","instrumentType":"EQUITY","gmtoffset":-18000,"longName":"Apple Inc.","shortName":"Apple Inc."},
          "timestamp":[1704205800,1704292200,1704378600],
          "indicators":{"quote":[{"open":[187.1,184.2,182.1],"high":[188.4,185.8,183.0],"low":[183.8,183.4,180.8],"close":[185.6,184.2,null],"volume":[82488700,58414500,71983600]}],
          "adjclose":[{"adjclose":[184.9,183.5,null]}]}}],"error":null}}"#;
        let (info, p) = parse_chart("AAPL", json).unwrap();
        assert_eq!(info.name.as_deref(), Some("Apple Inc."));
        assert_eq!(info.exchange.as_deref(), Some("NasdaqGS"));
        assert_eq!(info.instrument_type.as_deref(), Some("EQUITY"));
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].date, NaiveDate::from_ymd_opt(2024, 1, 2).unwrap());
        assert_eq!(p[1].close, 184.2);
        assert_eq!(p[1].volume, Some(58414500));
    }

    #[test]
    fn chart_error() {
        let json = r#"{"chart":{"result":null,"error":{"code":"Not Found","description":"No data found"}}}"#;
        assert!(parse_chart("ZZZZ", json).is_err());
    }

    #[test]
    fn period_list() {
        let p = periods();
        assert_eq!(p.len(), 25);
        assert_eq!(p[0], "1d");
        assert_eq!(p[14], "12m");
        assert_eq!(p[24], "10y");
    }

    #[test]
    fn modifiers() {
        assert_eq!(sqlite_modifier("1d"), "-1 days");
        assert_eq!(sqlite_modifier("2w"), "-14 days");
        assert_eq!(sqlite_modifier("12m"), "-12 months");
        assert_eq!(sqlite_modifier("10y"), "-10 years");
    }

    #[test]
    fn symbols() {
        assert_eq!(yahoo_symbol("BRK.B"), "BRK-B");
    }
}
