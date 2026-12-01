//! Thin blocking HTTP client with retries and polite rate limiting.

use anyhow::{bail, Result};
use reqwest::blocking::{Client, RequestBuilder, Response};
use std::sync::Arc;
use std::time::Duration;

pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

pub struct Http {
    pub client: Client,
    pub jar: Arc<reqwest::cookie::Jar>,
    delay: Duration,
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
        })
    }

    /// Send with up to 4 attempts and exponential backoff on network errors,
    /// 429s and 5xx responses.
    pub fn send(&self, make: impl Fn(&Client) -> RequestBuilder) -> Result<Response> {
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=4 {
            std::thread::sleep(self.delay);
            match make(&self.client).send() {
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

    /// Wait the configured delay between requests (for requests not made via `send`).
    pub fn pause(&self) {
        std::thread::sleep(self.delay);
    }

    pub fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        Ok(self.send(|c| c.get(url))?.bytes()?.to_vec())
    }

    pub fn get_text(&self, url: &str) -> Result<String> {
        Ok(self.send(|c| c.get(url))?.text()?)
    }
}
