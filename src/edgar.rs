//! Why a stock disappeared: delisting, merger, bankruptcy... from SEC EDGAR.
//!
//! Used when the price source has no data for a ticker. EDGAR full-text
//! search finds the exchange's Form 25 (notice of removal from listing) by
//! ticker; the issuer's filing history then shows what happened around that
//! date (8-K items 2.01 merger/acquisition, 1.03 bankruptcy, 3.01 listing
//! failure, Form 15 deregistration) and whether the company was renamed.
//!
//! SEC fair-access rules require a User-Agent with a contact email
//! (`SEC_USER_AGENT`, e.g. "Congress Trades you@example.com") and at most
//! 10 requests per second.

use crate::http::Http;
use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Disappearance {
    /// delisted | listed | unknown
    pub status: String,
    pub delisted_date: Option<NaiveDate>,
    /// merger | spac_merger | bankruptcy | listing_failure | deregistered | delisted
    pub reason_code: Option<String>,
    /// Human-readable explanation.
    pub reason: String,
    pub issuer_name: Option<String>,
    pub successor_name: Option<String>,
    pub cik: Option<String>,
    pub source_url: Option<String>,
}

pub struct Edgar<'a> {
    http: &'a Http,
    user_agent: String,
}

/// One hit from EDGAR full-text search.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub file: String,
    pub form: String,
    pub date: Option<NaiveDate>,
    pub accession: String,
    pub issuer_cik: Option<String>,
    pub issuer_name: Option<String>,
}

fn is_exchange(display_name: &str) -> bool {
    let n = display_name.to_lowercase();
    [
        "stock market",
        "stock exchange",
        "nyse",
        "exchange llc",
        "exchange, inc",
        "cboe",
        "bats ",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// "Diamond Eagle Acquisition Corp. \ DE  (CIK 0001772757)" -> name, cik.
fn split_display_name(s: &str) -> (String, Option<String>) {
    let cik = s
        .rsplit_once("(CIK ")
        .map(|(_, c)| c.trim_end_matches(')').trim().to_string());
    let name = s.split(" (CIK").next().unwrap_or(s);
    let name = name.split(" \\ ").next().unwrap_or(name).trim().to_string();
    (name, cik)
}

pub fn parse_search(body: &Value) -> Vec<Hit> {
    body["hits"]["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|h| {
                    let src = &h["_source"];
                    let names: Vec<&str> = src["display_names"]
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .collect();
                    let issuer = names
                        .iter()
                        .find(|n| !is_exchange(n))
                        .map(|n| split_display_name(n));
                    Some(Hit {
                        file: h["_id"].as_str()?.to_string(),
                        form: src["form"]
                            .as_str()
                            .or_else(|| src["root_forms"][0].as_str())?
                            .to_string(),
                        date: src["file_date"]
                            .as_str()
                            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()),
                        accession: src["adsh"].as_str().unwrap_or_default().to_string(),
                        issuer_name: issuer.as_ref().map(|(n, _)| n.clone()),
                        issuer_cik: issuer.and_then(|(_, c)| c),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The delisting notice for `ticker`: a Form 25 whose file name mentions the
/// ticker (e.g. `deacu-form25.txt`), else the first Form 25 hit.
pub fn pick_delisting<'h>(hits: &'h [Hit], ticker: &str) -> Option<&'h Hit> {
    let t = ticker.to_lowercase().replace(['.', '-'], "");
    let form25: Vec<&Hit> = hits.iter().filter(|h| h.form.starts_with("25")).collect();
    form25
        .iter()
        .find(|h| {
            h.file
                .rsplit(':')
                .next()
                .unwrap_or("")
                .to_lowercase()
                .contains(&t)
        })
        .or_else(|| form25.first())
        .copied()
}

/// A filing from the issuer's history.
#[derive(Debug, Clone, PartialEq)]
pub struct Filing {
    pub form: String,
    pub date: NaiveDate,
    pub items: Vec<String>,
}

pub struct Company {
    pub name: String,
    pub sic: Option<String>,
    pub former_names: Vec<(String, Option<NaiveDate>, Option<NaiveDate>)>,
    pub filings: Vec<Filing>,
}

fn date_prefix(v: &Value) -> Option<NaiveDate> {
    v.as_str()
        .and_then(|s| NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok())
}

pub fn parse_filings(recent: &Value) -> Vec<Filing> {
    let col = |k: &str| recent[k].as_array().cloned().unwrap_or_default();
    let (forms, dates, items) = (col("form"), col("filingDate"), col("items"));
    forms
        .iter()
        .zip(dates.iter())
        .enumerate()
        .filter_map(|(i, (f, d))| {
            Some(Filing {
                form: f.as_str()?.to_string(),
                date: date_prefix(d)?,
                items: items
                    .get(i)
                    .and_then(Value::as_str)
                    .map(|s| {
                        s.split(',')
                            .map(|x| x.trim().to_string())
                            .filter(|x| !x.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

pub fn parse_company(sub: &Value) -> Company {
    Company {
        name: sub["name"].as_str().unwrap_or_default().to_string(),
        sic: sub["sic"].as_str().map(str::to_string),
        former_names: sub["formerNames"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| {
                        Some((
                            n["name"].as_str()?.to_string(),
                            date_prefix(&n["from"]),
                            date_prefix(&n["to"]),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        filings: parse_filings(&sub["filings"]["recent"]),
    }
}

fn clean_name(n: &str) -> String {
    n.split(" \\ ").next().unwrap_or(n).trim().to_string()
}

/// Name the company used on `date`, and the name it took afterwards.
fn names_around(c: &Company, date: NaiveDate) -> (Option<String>, Option<String>) {
    let at = c
        .former_names
        .iter()
        .find(|(_, from, to)| from.is_none_or(|f| f <= date) && to.is_none_or(|t| t >= date))
        .map(|(n, _, _)| clean_name(n));
    let after = c
        .former_names
        .iter()
        .filter(|(_, from, _)| from.is_some_and(|f| f > date))
        .min_by_key(|(_, from, _)| *from)
        .map(|(n, _, _)| clean_name(n))
        .or_else(|| Some(clean_name(&c.name)));
    let successor = after.filter(|s| Some(s) != at.as_ref());
    (at, successor)
}

/// Explain a delisting on `date` from the issuer's filings around that date.
pub fn classify(
    c: &Company,
    date: NaiveDate,
    form25_name: Option<&str>,
) -> (String, String, Option<String>, Option<String>) {
    let near = |f: &&Filing| (f.date - date).num_days().abs() <= 45;
    let eight_ks: Vec<&Filing> = c
        .filings
        .iter()
        .filter(|f| f.form.starts_with("8-K"))
        .filter(near)
        .collect();
    let has = |item: &str| eight_ks.iter().any(|f| f.items.iter().any(|i| i == item));
    let (at, successor) = names_around(c, date);
    let issuer = at
        .clone()
        .or(form25_name.map(str::to_string))
        .unwrap_or_else(|| clean_name(&c.name));
    let spac = c.sic.as_deref() == Some("6770")
        || has("5.06")
        || issuer.to_lowercase().contains("acquisition corp");
    let deregistered = c
        .filings
        .iter()
        .any(|f| f.form.starts_with("15-") && f.date >= date && (f.date - date).num_days() <= 120);
    let then = successor
        .as_ref()
        .map(|s| format!("; it now files as {s}"))
        .unwrap_or_default();
    let (code, text) = if has("1.03") {
        (
            "bankruptcy",
            format!("{issuer} filed for bankruptcy (8-K item 1.03) and was delisted"),
        )
    } else if has("2.01") && spac {
        ("spac_merger", format!("{issuer} (a SPAC) completed its business combination (8-K items 2.01/5.06) and the ticker was retired{then}"))
    } else if has("2.01") {
        ("merger", format!("{issuer} was acquired or merged (8-K item 2.01, completion of acquisition) and delisted{then}"))
    } else if has("3.01") {
        (
            "listing_failure",
            format!("{issuer} received a delisting or listing-rule notice (8-K item 3.01){then}"),
        )
    } else if deregistered {
        (
            "deregistered",
            format!("{issuer} was delisted and deregistered its securities (Form 15){then}"),
        )
    } else {
        (
            "delisted",
            format!("{issuer} was removed from its exchange (Form 25){then}"),
        )
    };
    (
        code.to_string(),
        format!(
            "Delisted {date}: {}",
            if text.ends_with('.') {
                text
            } else {
                format!("{text}.")
            }
        ),
        Some(issuer),
        successor,
    )
}

impl<'a> Edgar<'a> {
    pub fn new(http: &'a Http, user_agent: &str) -> Self {
        Self {
            http,
            user_agent: user_agent.to_string(),
        }
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        // SEC allows up to 10 requests/second; the shared client already waits
        // between requests, this adds a floor for when that delay is 0.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let r = self.http.send(|c| {
            c.get(url)
                .header("User-Agent", &self.user_agent)
                .header("Accept", "application/json")
        })?;
        r.json().with_context(|| format!("EDGAR JSON from {url}"))
    }

    fn search(&self, query: &str, forms: Option<&str>) -> Result<Vec<Hit>> {
        let mut url = format!("https://efts.sec.gov/LATEST/search-index?q=%22{}%22", query);
        if let Some(f) = forms {
            url.push_str("&forms=");
            url.push_str(f);
        }
        Ok(parse_search(&self.get_json(&url)?))
    }

    fn company(&self, cik: &str) -> Result<Company> {
        let cik10 = format!("{:0>10}", cik.trim_start_matches('0'));
        let sub = self.get_json(&format!("https://data.sec.gov/submissions/CIK{cik10}.json"))?;
        let mut c = parse_company(&sub);
        // Older filings live in extra pages.
        for f in sub["filings"]["files"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            if let Some(name) = f["name"].as_str() {
                let page = self.get_json(&format!("https://data.sec.gov/submissions/{name}"))?;
                c.filings.extend(parse_filings(&page));
            }
        }
        Ok(c)
    }

    /// Find out why `ticker` has no price data.
    pub fn explain(&self, ticker: &str) -> Result<Disappearance> {
        let q = ticker.replace('.', "-");
        let hits = self.search(&q, Some("25-NSE,25"))?;
        let Some(hit) = pick_delisting(&hits, ticker) else {
            return Ok(Disappearance {
                status: "unknown".into(),
                reason: format!("No SEC delisting notice (Form 25) mentions {ticker}; the price source has no data for it."),
                ..Default::default()
            });
        };
        let date = hit.date;
        let base = Disappearance {
            status: "delisted".into(),
            delisted_date: date,
            reason_code: Some("delisted".into()),
            reason: format!(
                "Delisted{}: removed from its exchange (Form {}).",
                date.map(|d| format!(" {d}")).unwrap_or_default(),
                hit.form
            ),
            issuer_name: hit.issuer_name.clone(),
            cik: hit.issuer_cik.clone(),
            source_url: Some(filing_url(hit)),
            ..Default::default()
        };
        let (Some(cik), Some(date)) = (hit.issuer_cik.as_deref(), date) else {
            return Ok(base);
        };
        match self.company(cik) {
            Ok(c) => {
                let (code, reason, issuer, successor) =
                    classify(&c, date, hit.issuer_name.as_deref());
                Ok(Disappearance {
                    reason_code: Some(code),
                    reason,
                    issuer_name: issuer,
                    successor_name: successor,
                    ..base
                })
            }
            Err(_) => Ok(base),
        }
    }
}

/// Link to the filing index on EDGAR.
pub fn filing_url(hit: &Hit) -> String {
    let cik = hit
        .issuer_cik
        .as_deref()
        .unwrap_or("")
        .trim_start_matches('0');
    let acc = hit.accession.replace('-', "");
    format!(
        "https://www.sec.gov/Archives/edgar/data/{cik}/{acc}/{}-index.htm",
        hit.accession
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn finds_form25_for_ticker() {
        let hits = parse_search(&fixture("efts_deacu.json"));
        let h = pick_delisting(&hits, "DEACU").unwrap();
        assert_eq!(h.form, "25-NSE");
        assert_eq!(h.date, NaiveDate::from_ymd_opt(2020, 4, 23));
        assert_eq!(h.issuer_cik.as_deref(), Some("0001772757"));
        assert_eq!(
            h.issuer_name.as_deref(),
            Some("Diamond Eagle Acquisition Corp.")
        );
        assert_eq!(
            filing_url(h),
            "https://www.sec.gov/Archives/edgar/data/1772757/000135445720000158/0001354457-20-000158-index.htm"
        );
    }

    #[test]
    fn explains_spac_merger() {
        let c = parse_company(&fixture("submissions_deacu.json"));
        let (code, reason, issuer, successor) = classify(
            &c,
            NaiveDate::from_ymd_opt(2020, 4, 23).unwrap(),
            Some("Diamond Eagle Acquisition Corp."),
        );
        assert_eq!(code, "spac_merger");
        assert_eq!(issuer.as_deref(), Some("Diamond Eagle Acquisition Corp."));
        assert_eq!(successor.as_deref(), Some("DraftKings Inc."));
        assert!(
            reason.starts_with(
                "Delisted 2020-04-23: Diamond Eagle Acquisition Corp. (a SPAC) completed"
            ),
            "{reason}"
        );
        assert!(reason.ends_with("now files as DraftKings Inc."), "{reason}");
    }

    #[test]
    fn classifies_other_events() {
        let d = NaiveDate::from_ymd_opt(2021, 6, 1).unwrap();
        let mk = |form: &str, days: i64, items: &[&str]| Filing {
            form: form.into(),
            date: d + chrono::Days::new(days as u64),
            items: items.iter().map(|s| s.to_string()).collect(),
        };
        let company = |filings| Company {
            name: "Acme Inc".into(),
            sic: Some("3711".into()),
            former_names: vec![],
            filings,
        };
        assert_eq!(
            classify(&company(vec![mk("8-K", 3, &["1.03"])]), d, None).0,
            "bankruptcy"
        );
        assert_eq!(
            classify(&company(vec![mk("8-K", 1, &["2.01", "9.01"])]), d, None).0,
            "merger"
        );
        assert_eq!(
            classify(&company(vec![mk("8-K", 0, &["3.01"])]), d, None).0,
            "listing_failure"
        );
        assert_eq!(
            classify(&company(vec![mk("15-12B", 30, &[])]), d, None).0,
            "deregistered"
        );
        assert_eq!(
            classify(&company(vec![mk("8-K", 200, &["2.01"])]), d, None).0,
            "delisted"
        ); // too far away
    }

    #[test]
    fn exchange_names() {
        assert!(is_exchange("The Nasdaq Stock Market LLC  (CIK 0001354457)"));
        assert!(is_exchange("New York Stock Exchange LLC (CIK 0000876661)"));
        assert!(!is_exchange(
            "Diamond Eagle Acquisition Corp. \\ DE  (CIK 0001772757)"
        ));
    }
}
