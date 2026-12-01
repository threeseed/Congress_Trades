//! SQL backends: a local SQLite file (development, tests) or Cloudflare D1
//! through its HTTP API. Both speak the same SQLite dialect.
//!
//! Values are inlined as escaped SQL literals rather than bound parameters:
//! D1 allows at most 100 bound parameters per statement, which would limit
//! bulk inserts to a handful of rows per request.

use anyhow::{anyhow, bail, Context, Result};
use chrono::NaiveDate;
use serde_json::{Map, Value};
use std::time::Duration;

pub type Row = Map<String, Value>;

/// Max size of one D1 request body; D1 caps a statement at 100 KB.
const MAX_BATCH_BYTES: usize = 90_000;
/// Max rows per multi-row INSERT.
const MAX_ROWS_PER_INSERT: usize = 400;

pub enum Backend {
    Sqlite(rusqlite::Connection),
    D1(D1),
}

pub struct D1 {
    client: reqwest::blocking::Client,
    url: String,
    token: String,
}

impl Backend {
    pub fn sqlite(path: &str) -> Result<Self> {
        let c = rusqlite::Connection::open(path).with_context(|| format!("open {path}"))?;
        c.busy_timeout(Duration::from_secs(30))?;
        Ok(Backend::Sqlite(c))
    }

    pub fn d1(account_id: &str, database_id: &str, token: &str) -> Result<Self> {
        Ok(Backend::D1(D1 {
            client: reqwest::blocking::Client::builder().timeout(Duration::from_secs(120)).build()?,
            url: format!("https://api.cloudflare.com/client/v4/accounts/{account_id}/d1/database/{database_id}/query"),
            token: token.to_string(),
        }))
    }

    /// Run a query and return its rows as JSON objects.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Row>> {
        match self {
            Backend::Sqlite(c) => sqlite_query(c, sql),
            Backend::D1(d) => Ok(d
                .run(sql)?
                .into_iter()
                .next()
                .map(|r| r.rows)
                .unwrap_or_default()),
        }
    }

    /// Execute statements, batching them into as few requests as possible.
    /// Returns the number of rows changed (written).
    pub fn exec(&mut self, statements: &[String]) -> Result<u64> {
        let mut changed = 0;
        match self {
            Backend::Sqlite(c) => {
                let tx = c.transaction()?;
                let timing = std::env::var_os("CT_SQL_TIMING").is_some();
                for s in statements {
                    let t0 = std::time::Instant::now();
                    tx.execute_batch(s).with_context(|| truncate(s))?;
                    changed += tx.changes();
                    if timing {
                        eprintln!(
                            "{:>7.0} ms  {}",
                            t0.elapsed().as_secs_f64() * 1e3,
                            truncate(s)
                                .split_whitespace()
                                .take(8)
                                .collect::<Vec<_>>()
                                .join(" ")
                        );
                    }
                }
                tx.commit()?;
            }
            Backend::D1(d) => {
                for chunk in chunk_statements(statements) {
                    changed += d.run(&chunk)?.iter().map(|r| r.changes).sum::<u64>();
                }
            }
        }
        Ok(changed)
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(300).collect()
}

fn sqlite_query(c: &rusqlite::Connection, sql: &str) -> Result<Vec<Row>> {
    let mut stmt = c.prepare(sql).with_context(|| truncate(sql))?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let rows = stmt.query_map([], |r| {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            use rusqlite::types::ValueRef::*;
            let v = match r.get_ref(i)? {
                Null => Value::Null,
                Integer(x) => Value::from(x),
                Real(x) => serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number),
                Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
                Blob(_) => Value::Null,
            };
            m.insert(n.clone(), v);
        }
        Ok(m)
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Join statements with `;` into request-sized chunks.
pub fn chunk_statements(statements: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for s in statements {
        if !cur.is_empty() && cur.len() + s.len() + 2 > MAX_BATCH_BYTES {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(s.trim().trim_end_matches(';'));
        cur.push_str(";\n");
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub struct StatementResult {
    pub rows: Vec<Row>,
    pub changes: u64,
}

impl D1 {
    fn run(&self, sql: &str) -> Result<Vec<StatementResult>> {
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=5 {
            let resp = self
                .client
                .post(&self.url)
                .bearer_auth(&self.token)
                .json(&serde_json::json!({ "sql": sql }))
                .send();
            match resp {
                Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                    if attempt == 5 {
                        bail!("D1 HTTP {}", r.status());
                    }
                }
                Ok(r) => {
                    let status = r.status();
                    let body: Value = r.json().context("D1 response")?;
                    if !status.is_success() || body["success"] == Value::Bool(false) {
                        bail!(
                            "D1 error ({status}): {} in: {}",
                            body["errors"],
                            truncate(sql)
                        );
                    }
                    return parse_d1_response(&body);
                }
                Err(e) if attempt == 5 => return Err(e.into()),
                Err(_) => {}
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
        unreachable!()
    }
}

pub fn parse_d1_response(body: &Value) -> Result<Vec<StatementResult>> {
    let results = body["result"]
        .as_array()
        .ok_or_else(|| anyhow!("D1 response has no result array"))?;
    results
        .iter()
        .map(|r| {
            if r["success"] == Value::Bool(false) {
                bail!("D1 statement failed: {}", r["error"]);
            }
            Ok(StatementResult {
                rows: r["results"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
                    .unwrap_or_default(),
                changes: r["meta"]["changes"].as_u64().unwrap_or(0),
            })
        })
        .collect()
}

// ----- SQL literal helpers -----

pub trait Lit {
    fn lit(&self) -> String;
}
impl Lit for str {
    fn lit(&self) -> String {
        format!("'{}'", self.replace('\'', "''").replace('\0', ""))
    }
}
impl Lit for String {
    fn lit(&self) -> String {
        self.as_str().lit()
    }
}
impl Lit for f64 {
    fn lit(&self) -> String {
        if self.is_finite() {
            format!("{self:?}")
        } else {
            "NULL".into()
        }
    }
}
impl Lit for i64 {
    fn lit(&self) -> String {
        self.to_string()
    }
}
impl Lit for i32 {
    fn lit(&self) -> String {
        self.to_string()
    }
}
impl Lit for bool {
    fn lit(&self) -> String {
        (if *self { "1" } else { "0" }).into()
    }
}
impl Lit for NaiveDate {
    fn lit(&self) -> String {
        self.format("%Y-%m-%d").to_string().lit()
    }
}
impl Lit for char {
    fn lit(&self) -> String {
        self.to_string().lit()
    }
}
impl<T: Lit + ?Sized> Lit for &T {
    fn lit(&self) -> String {
        (**self).lit()
    }
}
impl<T: Lit> Lit for Option<T> {
    fn lit(&self) -> String {
        self.as_ref().map_or_else(|| "NULL".into(), Lit::lit)
    }
}

/// Build multi-row `INSERT` statements: `{head} VALUES (..),(..) {tail}`.
pub fn multi_insert(head: &str, rows: &[String], tail: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut size = 0;
    for r in rows {
        if !cur.is_empty()
            && (cur.len() >= MAX_ROWS_PER_INSERT
                || size + r.len() > MAX_BATCH_BYTES - head.len() - tail.len() - 64)
        {
            out.push(format!("{head} VALUES {} {tail}", cur.join(",")));
            cur.clear();
            size = 0;
        }
        size += r.len() + 1;
        cur.push(r);
    }
    if !cur.is_empty() {
        out.push(format!("{head} VALUES {} {tail}", cur.join(",")));
    }
    out
}

/// Row accessors.
pub fn s(r: &Row, k: &str) -> Option<String> {
    r.get(k).and_then(|v| v.as_str()).map(str::to_string)
}
pub fn i(r: &Row, k: &str) -> Option<i64> {
    r.get(k)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}
pub fn date(r: &Row, k: &str) -> Option<NaiveDate> {
    s(r, k).and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals() {
        assert_eq!("O'Brien".lit(), "'O''Brien'");
        assert_eq!(Some(1.5f64).lit(), "1.5");
        assert_eq!(None::<f64>.lit(), "NULL");
        assert_eq!(f64::NAN.lit(), "NULL");
        assert_eq!(1e21f64.lit(), "1e21");
        assert_eq!(NaiveDate::from_ymd_opt(2024, 1, 2).lit(), "'2024-01-02'");
        assert_eq!(true.lit(), "1");
    }

    #[test]
    fn inserts_are_chunked() {
        let rows: Vec<String> = (0..1000).map(|n| format!("({n})")).collect();
        let st = multi_insert("INSERT INTO t (x)", &rows, "ON CONFLICT DO NOTHING");
        assert_eq!(st.len(), 3);
        assert!(st[0].starts_with("INSERT INTO t (x) VALUES (0),(1)"));
        assert!(st[2].ends_with("(999) ON CONFLICT DO NOTHING"));
        let mut c = Backend::Sqlite(rusqlite::Connection::open_in_memory().unwrap());
        c.exec(&["CREATE TABLE t (x INTEGER PRIMARY KEY)".into()])
            .unwrap();
        assert_eq!(c.exec(&st).unwrap(), 1000);
        assert_eq!(c.exec(&st).unwrap(), 0);
    }

    #[test]
    fn statement_chunks() {
        let big = "x".repeat(50_000);
        let c = chunk_statements(&[big.clone(), big.clone(), "SELECT 1".into()]);
        assert_eq!(c.len(), 2);
        assert!(c[1].ends_with("SELECT 1;\n"));
    }

    #[test]
    fn d1_response() {
        let body = serde_json::json!({"success": true, "errors": [], "result": [
            {"success": true, "results": [{"a": 1}], "meta": {"changes": 0}},
            {"success": true, "results": [], "meta": {"changes": 3}}]});
        let r = parse_d1_response(&body).unwrap();
        assert_eq!(r[0].rows[0]["a"], 1);
        assert_eq!(r[1].changes, 3);
        let bad = serde_json::json!({"result": [{"success": false, "error": "boom"}]});
        assert!(parse_d1_response(&bad).is_err());
    }
}
