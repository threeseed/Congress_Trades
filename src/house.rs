//! House of Representatives periodic transaction reports (PTRs).
//!
//! The clerk publishes a yearly ZIP index (`{year}FD.zip`) holding a tab-separated
//! file of every filing. Electronic PTRs (FilingType `P`, DocID starting with `2`)
//! are PDFs whose text we parse.

use crate::http::Http;
use crate::model::{clean_ticker, parse_amount_range, parse_us_date, Chamber, Trade};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use regex::Regex;
use std::io::Read;
use std::sync::LazyLock;

const BASE: &str = "https://disclosures-clerk.house.gov/public_disc";

/// One row of the yearly filing index.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub name: String,
    pub state_district: String,
    pub year: i32,
    pub filing_date: Option<NaiveDate>,
    pub doc_id: String,
}

pub fn fetch_index(http: &Http, year: i32) -> Result<Vec<IndexEntry>> {
    let bytes = http.get_bytes(&format!("{BASE}/financial-pdfs/{year}FD.zip"))?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).context("bad index zip")?;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        if f.name().ends_with(".txt") {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            return Ok(parse_index(&String::from_utf8_lossy(&buf)));
        }
    }
    anyhow::bail!("no .txt in {year}FD.zip")
}

/// Parse the tab-separated index, keeping only electronic PTRs.
pub fn parse_index(text: &str) -> Vec<IndexEntry> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return vec![];
    };
    let cols: Vec<&str> = header
        .trim_start_matches('\u{feff}')
        .split('\t')
        .map(str::trim)
        .collect();
    let idx = |n: &str| cols.iter().position(|c| c.eq_ignore_ascii_case(n));
    let (Some(first), Some(last), Some(ftype), Some(st), Some(year), Some(fdate), Some(doc)) = (
        idx("First"),
        idx("Last"),
        idx("FilingType"),
        idx("StateDst"),
        idx("Year"),
        idx("FilingDate"),
        idx("DocID"),
    ) else {
        return vec![];
    };
    lines
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').map(str::trim).collect();
            let get = |i: usize| f.get(i).copied().unwrap_or("");
            let doc_id = get(doc);
            if get(ftype) != "P" || !doc_id.starts_with('2') {
                return None;
            }
            Some(IndexEntry {
                name: format!("{} {}", get(first), get(last)).trim().to_string(),
                state_district: get(st).to_string(),
                year: get(year).parse().ok()?,
                filing_date: parse_us_date(get(fdate)),
                doc_id: doc_id.to_string(),
            })
        })
        .collect()
}

pub fn fetch_filing(http: &Http, entry: &IndexEntry) -> Result<Vec<Trade>> {
    let url = format!("{BASE}/ptr-pdfs/{}/{}.pdf", entry.year, entry.doc_id);
    let bytes = http.get_bytes(&url)?;
    // pdf-extract can panic on malformed PDFs; turn that into an error for this filing.
    let text = crate::progress::guard(|| {
        pdf_extract::extract_text_from_mem(&bytes).context("pdf text extraction")
    })?;
    Ok(parse_ptr_text(&text, entry))
}

static TICKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(([A-Za-z][A-Za-z0-9.\-]{0,9})\)").unwrap());
static TYPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b([PpSsEe])\b").unwrap());
static DATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{1,2}/\d{1,2}/\d{4}").unwrap());
static AMOUNT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:over\s+)?\$[\d,]+(?:\.\d{2})?(?:\s*-\s*\$[\d,]+(?:\.\d{2})?)?").unwrap()
});
static ASSET_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\[([A-Z]{2})\]").unwrap());

/// Remove page boilerplate so that the transaction rows run together.
pub fn clean_pdf_text(text: &str) -> String {
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        vec![
            (Regex::new(r"(?is)periodic.*?name:\n").unwrap(), ""),
            (
                Regex::new(r"(?is)\nstatus.*?\nstate/district:").unwrap(),
                "|",
            ),
            (
                Regex::new(r"(?is)\ntransactions.*?amount[ \t]*\n").unwrap(),
                " ",
            ),
            (Regex::new(r"\s+").unwrap(), " "),
            (Regex::new(r"(?is)^.*?name: ").unwrap(), ""),
            (Regex::new(r"(?i)\(partial\)").unwrap(), " PARTIALSALE "),
            (Regex::new(r"(?i)401\(k\)").unwrap(), ""),
            (Regex::new(r"\x00").unwrap(), ""),
        ]
    });
    RULES.iter().fold(text.to_string(), |acc, (re, rep)| {
        re.replace_all(&acc, *rep).into_owned()
    })
}

/// Parse the transactions in a PTR's extracted text.
pub fn parse_ptr_text(raw: &str, entry: &IndexEntry) -> Vec<Trade> {
    let text = clean_pdf_text(raw);
    let matches: Vec<_> = TICKER_RE.captures_iter(&text).collect();
    let mut out = Vec::new();
    let mut prev_end = 0;
    for (i, cap) in matches.iter().enumerate() {
        let whole = cap.get(0).unwrap();
        let next_start = matches
            .get(i + 1)
            .map_or(text.len(), |m| m.get(0).unwrap().start());
        let before = &text[prev_end..whole.start()];
        let details = &text[whole.end()..next_start];
        prev_end = whole.end();

        let Some(ticker) = clean_ticker(&cap[1]) else {
            continue;
        };
        let tx_type = TYPE_RE
            .captures(details)
            .and_then(|c| c[1].chars().next())
            .map(|c| c.to_ascii_uppercase());
        let dates: Vec<_> = DATE_RE
            .find_iter(details)
            .filter_map(|m| parse_us_date(m.as_str()))
            .collect();
        let (amount_min, amount_max) = AMOUNT_RE
            .find(details)
            .map_or((None, None), |m| parse_amount_range(m.as_str()));
        let (Some(transaction_date), Some(_)) = (dates.first().copied(), amount_min) else {
            continue;
        };

        out.push(Trade {
            chamber: Chamber::House,
            filing_id: entry.doc_id.clone(),
            row_num: out.len() as i32 + 1,
            filing_year: Some(entry.year),
            politician_name: entry.name.clone(),
            state_district: Some(entry.state_district.clone()).filter(|s| !s.is_empty()),
            owner: None,
            ticker: Some(ticker),
            asset_name: asset_name_from(before),
            asset_type: ASSET_TYPE_RE.captures(details).map(|c| c[1].to_string()),
            is_partial: details.contains("PARTIALSALE"),
            transaction_type: tx_type,
            transaction_date: Some(transaction_date),
            disclosure_date: dates.get(1).copied().or(entry.filing_date),
            amount_min,
            amount_max,
            comment: None,
        });
    }
    out
}

/// The asset name is the text immediately preceding `(TICKER)`, after the
/// previous row's amount and any owner code.
fn asset_name_from(before: &str) -> Option<String> {
    let tail = AMOUNT_RE
        .find_iter(before)
        .last()
        .map_or(before, |m| &before[m.end()..]);
    let tail = tail.rsplit('|').next().unwrap_or(tail);
    let mut words: Vec<&str> = tail.split_whitespace().collect();
    while words.first().is_some_and(|w| {
        matches!(*w, "SP" | "JT" | "DC")
            || (w.len() == 4
                && w.is_ascii()
                && w[..2].chars().all(|c| c.is_ascii_uppercase())
                && w[2..].chars().all(|c| c.is_ascii_digit()))
    }) {
        words.remove(0);
    }
    let name = words.join(" ");
    let name = name
        .trim_matches(|c: char| !c.is_alphanumeric() && c != ')')
        .to_string();
    (!name.is_empty() && name.len() <= 200).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> IndexEntry {
        IndexEntry {
            name: "Nancy Pelosi".into(),
            state_district: "CA11".into(),
            year: 2024,
            filing_date: NaiveDate::from_ymd_opt(2024, 1, 20),
            doc_id: "20024001".into(),
        }
    }

    #[test]
    fn index_parsing() {
        let txt = "Prefix\tLast\tFirst\tSuffix\tFilingType\tStateDst\tYear\tFilingDate\tDocID\n\
                   Hon.\tPelosi\tNancy\t\tP\tCA11\t2024\t1/20/2024\t20024001\n\
                   \tDoe\tJohn\t\tC\tTX01\t2024\t1/2/2024\t10055555\n\
                   \tRoe\tJane\t\tP\tNY02\t2024\t2/2/2024\t8221111\n";
        let v = parse_index(txt);
        assert_eq!(v, vec![entry()]);
    }

    #[test]
    fn ptr_parsing() {
        let raw = "Periodic Transaction Report\nClerk of the House\nName: Hon. Nancy Pelosi\nStatus: Member\nState/District: CA11\n\
                   Transactions\nID Owner Asset Transaction Type Date Notification Date Amount\n\
                   SP Apple Inc. - Common Stock (AAPL)\n[ST] P 01/02/2024 01/10/2024 $1,000,001 - $5,000,000\n\
                   SP NVIDIA Corporation (NVDA)\n[OP] S (partial) 12/15/2023 01/05/2024 $250,001 - $500,000\n\
                   Filing Status: New";
        let t = parse_ptr_text(raw, &entry());
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].ticker.as_deref(), Some("AAPL"));
        assert_eq!(
            t[0].asset_name.as_deref(),
            Some("Apple Inc. - Common Stock")
        );
        assert_eq!(t[0].asset_type.as_deref(), Some("ST"));
        assert_eq!(t[0].transaction_type, Some('P'));
        assert_eq!(t[0].transaction_date, NaiveDate::from_ymd_opt(2024, 1, 2));
        assert_eq!(t[0].disclosure_date, NaiveDate::from_ymd_opt(2024, 1, 10));
        assert_eq!(
            (t[0].amount_min, t[0].amount_max),
            (Some(1_000_001.0), Some(5_000_000.0))
        );
        assert_eq!(t[1].ticker.as_deref(), Some("NVDA"));
        assert_eq!(t[1].asset_name.as_deref(), Some("NVIDIA Corporation"));
        assert_eq!(t[1].transaction_type, Some('S'));
        assert_eq!(t[1].row_num, 2);
        assert!(t[1].is_partial && !t[0].is_partial);
    }

    #[test]
    fn multibyte_words_do_not_panic() {
        // "€12" and "–ab" are 4 bytes long but start with a 3-byte character.
        assert_eq!(
            asset_name_from("€12 Café Holdings"),
            Some("12 Café Holdings".into())
        );
        assert_eq!(asset_name_from("SP –ab Foo"), Some("ab Foo".into()));
        assert_eq!(asset_name_from("CA11 SP Apple"), Some("Apple".into()));
    }
}
