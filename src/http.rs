//! Thin blocking HTTP client with retries and polite rate limiting.

use anyhow::{bail, Result};
use reqwest::blocking::{Client, RequestBuilder, Response};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

pub struct Http {
    pub client: Client,
    pub jar: Arc<reqwest::cookie::Jar>,
    /// Minimum gap between requests to the same host (government sites).
    delay: Duration,
    /// Shorter gap for Yahoo's price API.
    fast_delay: Duration,
    /// When each host was last requested.
    last: Mutex<HashMap<String, Instant>>,
}

/// Hosts that tolerate a faster request rate.
fn is_fast_host(host: &str) -> bool {
    host.ends_with("finance.yahoo.com")
}

impl Http {
    pub fn new(delay_ms: u64) -> Result<Self> {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .cookie_provider(jar.clone())
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            client,
            jar,
            delay: Duration::from_millis(delay_ms),
            fast_delay: Duration::from_millis(delay_ms.min(150)),
            last: Mutex::new(HashMap::new()),
        })
    }

    /// Wait until `host` may be requested again. The gap counts from the
    /// previous request to that host, so time spent parsing or writing in
    /// between is not added on top.
    fn wait_turn(&self, host: &str) {
        let gap = if is_fast_host(host) {
            self.fast_delay
        } else {
            self.delay
        };
        let wait = {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let ready = last.get(host).map_or(now, |t| (*t + gap).max(now));
            last.insert(host.to_string(), ready);
            ready - now
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    /// Send with up to 4 attempts and exponential backoff on network errors,
    /// 429s and 5xx responses.
    pub fn send(&self, make: impl Fn(&Client) -> RequestBuilder) -> Result<Response> {
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=4 {
            let req = make(&self.client).build()?;
            self.wait_turn(req.url().host_str().unwrap_or(""));
            match self.client.execute(req) {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                    if attempt == 4 {
                        bail!("HTTP {} for {}", r.status(), r.url());
                    }
                }
                Ok(r) => bail!("HTTP {} for {}", r.status(), r.url()),
                Err(e) if attempt == 4 => return Err(e.into()),
                Err(_) => {}
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
        unreachable!()
    }

    /// Wait for `host`'s turn (for requests not made via `send`).
    pub fn pause(&self, host: &str) {
        self.wait_turn(host);
    }

    pub fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        Ok(self.send(|c| c.get(url))?.bytes()?.to_vec())
    }

    pub fn get_text(&self, url: &str) -> Result<String> {
        Ok(self.send(|c| c.get(url))?.text()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_host_spacing() {
        let h = Http::new(200).unwrap();
        let t0 = Instant::now();
        h.wait_turn("a.gov"); // first request: no wait
        assert!(t0.elapsed() < Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(120)); // "work" between requests
        h.wait_turn("a.gov"); // only the remaining ~80 ms
        let e = t0.elapsed();
        assert!(
            e >= Duration::from_millis(195) && e < Duration::from_millis(320),
            "{e:?}"
        );
        let t1 = Instant::now();
        h.wait_turn("b.gov"); // other host: no wait
        assert!(t1.elapsed() < Duration::from_millis(50));
        h.wait_turn("query1.finance.yahoo.com");
        let t2 = Instant::now();
        h.wait_turn("query1.finance.yahoo.com"); // fast host: 150 ms
        let e = t2.elapsed();
        assert!(
            e >= Duration::from_millis(140) && e < Duration::from_millis(250),
            "{e:?}"
        );
    }
}
