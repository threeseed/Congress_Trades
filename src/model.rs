//! Shared data types and parsing helpers.

use chrono::NaiveDate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chamber {
    House,
    Senate,
}

impl Chamber {
    pub fn as_str(self) -> &'static str {
        match self {
            Chamber::House => "house",
            Chamber::Senate => "senate",
        }
    }
}

/// A single disclosed transaction, from either chamber.
#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub chamber: Chamber,
    pub filing_id: String,
    pub row_num: i32,
    pub filing_year: Option<i32>,
    pub politician_name: String,
    pub state_district: Option<String>,
    pub owner: Option<String>,
    pub ticker: Option<String>,
    pub asset_name: Option<String>,
    pub asset_type: Option<String>,
    pub transaction_type: Option<char>,
    /// Sale of only part of the position.
    pub is_partial: bool,
    pub transaction_date: Option<NaiveDate>,
    pub disclosure_date: Option<NaiveDate>,
    pub amount_min: Option<f64>,
    pub amount_max: Option<f64>,
    pub comment: Option<String>,
}

/// Parse `MM/DD/YYYY` (month/day may be one digit).
pub fn parse_us_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%m/%d/%Y").ok()
}

/// Parse a disclosure amount such as `$1,001 - $15,000`, `Over $50,000,000`
/// or `$15,001 -`. Returns (min, max).
pub fn parse_amount_range(s: &str) -> (Option<f64>, Option<f64>) {
    let nums: Vec<f64> = s
        .split('$')
        .skip(1)
        .filter_map(|part| {
            let digits: String = part
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '.')
                .filter(|c| *c != ',')
                .collect();
            digits.trim_end_matches('.').parse().ok()
        })
        .collect();
    match nums.as_slice() {
        [] => (None, None),
        [one] if s.to_lowercase().contains("over") => (Some(*one), None),
        [one] => (Some(*one), Some(*one)),
        [a, b, ..] => (Some(*a), Some(*b)),
    }
}

/// Normalise a transaction type description to P / S / E.
pub fn normalise_tx_type(s: &str) -> Option<char> {
    let l = s.trim().to_lowercase();
    if l.starts_with('p') {
        Some('P')
    } else if l.starts_with('s') {
        Some('S')
    } else if l.starts_with('e') {
        Some('E')
    } else {
        None
    }
}

/// A ticker is usable if it is short and looks like a symbol.
pub fn clean_ticker(raw: &str) -> Option<String> {
    let t = raw.trim().to_uppercase();
    if t.is_empty() || t.len() > 10 || t == "--" || t == "N/A" || t == "PARTIAL" {
        return None;
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '^')
    {
        return None;
    }
    if !t.chars().any(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts() {
        assert_eq!(
            parse_amount_range("$1,001 - $15,000"),
            (Some(1001.0), Some(15000.0))
        );
        assert_eq!(
            parse_amount_range("Over $50,000,000"),
            (Some(50_000_000.0), None)
        );
        assert_eq!(parse_amount_range("$250.00"), (Some(250.0), Some(250.0)));
        assert_eq!(parse_amount_range("none"), (None, None));
    }

    #[test]
    fn tx_types() {
        assert_eq!(normalise_tx_type("Sale (Full)"), Some('S'));
        assert_eq!(normalise_tx_type("Purchase"), Some('P'));
        assert_eq!(normalise_tx_type("Exchange"), Some('E'));
        assert_eq!(normalise_tx_type("x"), None);
    }

    #[test]
    fn tickers() {
        assert_eq!(clean_ticker(" brk.b "), Some("BRK.B".into()));
        assert_eq!(clean_ticker("--"), None);
        assert_eq!(clean_ticker("MERRILL LYNCH"), None);
        assert_eq!(clean_ticker("401"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(
            parse_us_date("1/5/2024"),
            NaiveDate::from_ymd_opt(2024, 1, 5)
        );
        assert_eq!(parse_us_date("bad"), None);
    }
}
