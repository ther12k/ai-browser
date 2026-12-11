use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ipc_proto::types::TaintedText;
use tokio::sync::Mutex;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("unsupported scheme: {0}")]
    UnsupportedScheme(String),
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: String,
    /// Present when the response is structured JSON suitable for zero-scrape AI reading.
    pub json_api_preview: Option<TaintedText>,
}

/// Per-tab network client with isolated in-memory cookie jar and idle tracking.
pub struct TabNetworkClient {
    http: reqwest::Client,
    cookies: Arc<Mutex<HashMap<String, String>>>,
    in_flight: Arc<AtomicU32>,
    last_activity: Arc<Mutex<Instant>>,
}

impl TabNetworkClient {
    pub fn new(user_agent: &str) -> Result<Self, NetError> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            cookies: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(AtomicU32::new(0)),
            last_activity: Arc::new(Mutex::new(Instant::now())),
        })
    }

    pub fn in_flight_count(&self) -> u32 {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub async fn fetch_document(&self, raw_url: &str) -> Result<FetchResponse, NetError> {
        let parsed = Url::parse(raw_url)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(NetError::UnsupportedScheme(parsed.scheme().to_string()));
        }

        self.in_flight.fetch_add(1, Ordering::SeqCst);
        *self.last_activity.lock().await = Instant::now();

        let host = parsed.host_str().unwrap_or_default().to_string();
        let cookie_header = self.cookies.lock().await.get(&host).cloned();

        let mut req = self.http.get(parsed);
        if let Some(cookie) = cookie_header {
            req = req.header("Cookie", cookie);
        }

        let res = req.send().await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        *self.last_activity.lock().await = Instant::now();

        let resp = res?;
        let final_url = resp.url().to_string();
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_string();

        if let Some(set_cookie) = resp
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(pair) = set_cookie.split(';').next() {
                self.cookies.lock().await.insert(host, pair.to_string());
            }
        }

        let body = resp.text().await?;
        let json_api_preview = if content_type.contains("application/json") {
            let preview: String = body.chars().take(2048).collect();
            Some(TaintedText::from_untrusted(preview))
        } else {
            None
        };

        Ok(FetchResponse {
            final_url,
            status,
            content_type,
            body,
            json_api_preview,
        })
    }

    /// Waits until zero requests are in-flight for `quiet_window_ms` or `timeout_ms` elapses.
    pub async fn wait_for_idle(&self, quiet_window_ms: u32, timeout_ms: u32) -> (bool, u32) {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let quiet = Duration::from_millis(u64::from(quiet_window_ms));

        loop {
            let active = self.in_flight.load(Ordering::SeqCst);
            let elapsed_since_activity = self.last_activity.lock().await.elapsed();
            if active == 0 && elapsed_since_activity >= quiet {
                return (false, 0);
            }
            if Instant::now() >= deadline {
                return (true, active);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}
