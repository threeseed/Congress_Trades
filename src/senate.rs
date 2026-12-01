//! Senate periodic transaction reports from the eFD search site
//! (https://efdsearch.senate.gov). Access requires accepting the usage
//! agreement, which sets a session cookie, and a CSRF token for the search API.

use crate::http::Http;
use crate::model::{
    clean_ticker, normalise_tx_type, parse_amount_range, parse_us_date, Chamber, Trade,
};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{Datelike, NaiveDate};
use reqwest::cookie::CookieStore;
use scraper::{Html, Selector};

const ROOT: &str = "https://efdsearch.senate.gov";
const PAGE: usize = 100;

/// A filed electronic PTR found via search.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub first_name: String,
    pub last_name: String,
    pub report_id: String,
    pub date_received: Option<NaiveDate>,
}

pub struct Senate<'a> {
    http: &'a Http,
    csrf: String,
}

impl<'a> Senate<'a> {
    /// Accept the prohibition agreement and obtain a CSRF token.
    pub fn connect(http: &'a Http) -> Result<Self> {
        let home = format!("{ROOT}/search/home/");
        let html = http.get_text(&home)?;
        let token = form_csrf(&html).ok_or_else(|| anyhow!("no CSRF token on eFD home page"))?;
        http.send(|c| {
            c.post(&home).header("Referer", &home).form(&[
                ("prohibition_agreement", "1"),
                ("csrfmiddlewaretoken", token.as_str()),
            ])
        })?;
        let url: reqwest::Url = ROOT.parse()?;
        let cookies = http
            .jar
            .cookies(&url)
            .map(|h| h.to_str().unwrap_or("").to_string())
            .unwrap_or_default();
        let csrf = cookie_value(&cookies, "csrftoken").unwrap_or(token);
        Ok(Self { http, csrf })
    }

    /// List electronic PTRs received between `from` and `to` (inclusive).
    pub fn search(&self, from: NaiveDate, to: NaiveDate) -> Result<Vec<Report>> {
        let referer = format!("{ROOT}/search/");
        let start_s = format!(
            "{:02}/{:02}/{} 00:00:00",
            from.month(),
            from.day(),
            from.year()
        );
        let end_s = format!("{:02}/{:02}/{} 23:59:59", to.month(), to.day(), to.year());
        let mut out = Vec::new();
        let mut start = 0;
        loop {
            let start_str = start.to_string();
            let page_str = PAGE.to_string();
            let form = [
                ("start", start_str.as_str()),
                ("length", page_str.as_str()),
                ("report_types", "[11]"),
                ("filer_types", "[]"),
                ("submitted_start_date", start_s.as_str()),
                ("submitted_end_date", end_s.as_str()),
                ("candidate_state", ""),
                ("senator_state", ""),
                ("office_id", ""),
                ("first_name", ""),
                ("last_name", ""),
                ("csrfmiddlewaretoken", self.csrf.as_str()),
            ];
            let resp: serde_json::Value = self
                .http
                .send(|c| {
                    c.post(format!("{ROOT}/search/report/data/"))
                        .header("Referer", &referer)
                        .header("X-CSRFToken", &self.csrf)
                        .form(&form)
                })?
                .json()
                .context("eFD search JSON")?;
            let rows = resp["data"].as_array().cloned().unwrap_or_default();
            let total = resp["recordsFiltered"]
                .as_u64()
                .or(resp["recordsTotal"].as_u64())
                .unwrap_or(0) as usize;
            out.extend(rows.iter().filter_map(parse_search_row));
            start += PAGE;
            if rows.is_empty() || start >= total {
                break;
            }
        }
        Ok(out)
    }

    /// Fetch one PTR page. eFD sessions expire during long runs: the site then
    /// answers 403, or redirects to the usage-agreement page. In both cases
    /// accept the agreement again and retry once.
    pub fn fetch_report(&mut self, r: &Report) -> Result<Vec<Trade>> {
        let url = format!("{ROOT}/search/view/ptr/{}/", r.report_id);
        for attempt in 0..2 {
            match self.get_report_page(&url) {
                Ok(Some(html)) => return Ok(parse_ptr_html(&html, r)),
                Ok(None) | Err(_) if attempt == 0 => {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    *self = Senate::connect(self.http).context("renewing eFD session")?;
                }
                Ok(None) => bail!("eFD kept returning the usage-agreement page for {url}"),
                Err(e) => {
                    return Err(e.context("eFD refused the request even after renewing the session"))
                }
            }
        }
        unreachable!()
    }

    /// Ok(None) when the session expired (403 or the agreement page came back).
    fn get_report_page(&self, url: &str) -> Result<Option<String>> {
        self.http.pause("efdsearch.senate.gov");
        let resp = self
            .http
            .client
            .get(url)
            .header("Referer", format!("{ROOT}/search/"))
            .send()?;
        if resp.status().as_u16() == 403 {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let html = resp.text()?;
        if is_agreement_page(&html) {
            return Ok(None);
        }
        Ok(Some(html))
    }
}

/// The usage-agreement page served when the session is not (or no longer) accepted.
fn is_agreement_page(html: &str) -> bool {
    html.contains("prohibition_agreement")
}

fn form_csrf(html: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("input[name=csrfmiddlewaretoken]").unwrap();
    doc.select(&sel)
        .next()?
        .value()
        .attr("value")
        .map(str::to_string)
}

fn cookie_value(header: &str, name: &str) -> Option<String> {
    header.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// Search rows are `[first, last, filer type, link html, date received]`.
/// Paper filings (scanned images) link to `/view/paper/` and are skipped.
pub fn parse_search_row(row: &serde_json::Value) -> Option<Report> {
    let cell = |i: usize| {
        row.get(i)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let link = cell(3);
    let id = link
        .split("/search/view/ptr/")
        .nth(1)?
        .split('/')
        .next()?
        .to_string();
    Some(Report {
        first_name: cell(0),
        last_name: cell(1),
        report_id: id,
        date_received: parse_us_date(&cell(4)),
    })
}

/// Parse the transaction table: #, Transaction Date, Owner, Ticker, Asset Name,
/// Asset Type, Type, Amount, Comment.
pub fn parse_ptr_html(html: &str, r: &Report) -> Vec<Trade> {
    let doc = Html::parse_document(html);
    let row_sel = Selector::parse("table tbody tr").unwrap();
    let td_sel = Selector::parse("td").unwrap();
    let mut out = Vec::new();
    for tr in doc.select(&row_sel) {
        let cells: Vec<String> = tr
            .select(&td_sel)
            .map(|td| {
                td.text()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        if cells.len() < 8 {
            continue;
        }
        let opt = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty() && s != "--");
        let (amount_min, amount_max) = parse_amount_range(&cells[7]);
        out.push(Trade {
            chamber: Chamber::Senate,
            filing_id: r.report_id.clone(),
            row_num: cells[0].parse().unwrap_or(out.len() as i32 + 1),
            filing_year: r.date_received.map(|d| d.year()),
            politician_name: format!("{} {}", r.first_name, r.last_name)
                .trim()
                .to_string(),
            state_district: None,
            owner: opt(&cells[2]),
            ticker: clean_ticker(&cells[3]),
            asset_name: opt(&cells[4]),
            asset_type: opt(&cells[5]),
            transaction_type: normalise_tx_type(&cells[6]),
            is_partial: cells[6].to_lowercase().contains("partial"),
            transaction_date: parse_us_date(&cells[1]),
            disclosure_date: r.date_received,
            amount_min,
            amount_max,
            comment: cells.get(8).and_then(|c| opt(c)),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        Report {
            first_name: "Tommy".into(),
            last_name: "Tuberville".into(),
            report_id: "abc-123".into(),
            date_received: NaiveDate::from_ymd_opt(2024, 3, 1),
        }
    }

    #[test]
    fn search_row() {
        let row = serde_json::json!([
            "Tommy", "Tuberville", "Senator",
            "<a href=\"/search/view/ptr/abc-123/\" target=\"_blank\">Periodic Transaction Report for 03/01/2024</a>",
            "03/01/2024"
        ]);
        assert_eq!(parse_search_row(&row), Some(report()));
        let paper = serde_json::json!([
            "A",
            "B",
            "Senator",
            "<a href=\"/search/view/paper/xyz/\">x</a>",
            "01/01/2020"
        ]);
        assert_eq!(parse_search_row(&paper), None);
    }

    #[test]
    fn ptr_table() {
        let html = r#"<html><body><table class="table table-striped"><thead><tr><th>#</th></tr></thead><tbody>
          <tr><td>1</td><td>02/15/2024</td><td>Spouse</td><td><a href="https://finance.yahoo.com/q?s=MSFT">MSFT</a></td>
              <td>Microsoft Corporation</td><td>Stock</td><td>Sale (Full)</td><td>$15,001 - $50,000</td><td>--</td></tr>
          <tr><td>2</td><td>02/16/2024</td><td>Self</td><td>--</td>
              <td>US Treasury Bill</td><td>Other Securities</td><td>Purchase</td><td>$1,001 - $15,000</td><td>note</td></tr>
        </tbody></table></body></html>"#;
        let t = parse_ptr_html(html, &report());
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].ticker.as_deref(), Some("MSFT"));
        assert_eq!(t[0].owner.as_deref(), Some("Spouse"));
        assert_eq!(t[0].transaction_type, Some('S'));
        assert_eq!(t[0].amount_max, Some(50_000.0));
        assert_eq!(t[0].comment, None);
        assert!(!t[0].is_partial);
        assert_eq!(t[0].politician_name, "Tommy Tuberville");
        assert_eq!(t[1].ticker, None);
        assert_eq!(t[1].comment.as_deref(), Some("note"));
    }

    #[test]
    fn agreement_page_detected() {
        assert!(is_agreement_page(
            r#"<input type="checkbox" name="prohibition_agreement" value="1">"#
        ));
        assert!(!is_agreement_page("<table><tbody></tbody></table>"));
    }

    #[test]
    fn cookies() {
        assert_eq!(
            cookie_value("a=1; csrftoken=XYZ; b=2", "csrftoken"),
            Some("XYZ".into())
        );
    }
}
