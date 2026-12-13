use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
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
    /// Restricted (offline corpus) client refused a fetch
    /// whose origin is not the one allowed fixture origin.
    /// The target URL is deliberately not carried: it is
    /// page-controlled text.
    #[error("fetch blocked: origin is not the allowed fixture origin")]
    OriginNotAllowed,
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
    last_activity: Arc<StdMutex<Instant>>,
    /// Offline-corpus guard (ADR-0074, Dot #90 loop 1
    /// P2-01): when set, every fetch — initial URL and
    /// every redirect hop — must stay on this exact
    /// loopback origin. This is the runtime backstop
    /// behind the corpus sanitizer: encoded, entity-
    /// escaped, or JS-constructed external URLs that a
    /// substring scan cannot see still cannot leave the
    /// fixture origin, because the check runs on the
    /// parsed URL at fetch time.
    allowed_origin: Option<String>,
}

/// RAII in-flight tracker (issue #63): increments on creation,
/// decrements and stamps activity on drop — so tracking covers
/// the whole response body and cleans up on error or
/// cancellation (future dropped) alike.
struct InFlightGuard {
    in_flight: Arc<AtomicU32>,
    last_activity: Arc<StdMutex<Instant>>,
}

impl InFlightGuard {
    fn new(client: &TabNetworkClient) -> Self {
        client.in_flight.fetch_add(1, Ordering::SeqCst);
        Self::stamp(&client.last_activity);
        Self {
            in_flight: Arc::clone(&client.in_flight),
            last_activity: Arc::clone(&client.last_activity),
        }
    }

    fn stamp(last_activity: &StdMutex<Instant>) {
        let mut slot = last_activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Instant::now();
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Stamp BEFORE decrementing (Gemini pre-push P2): a
        // concurrent wait_for_idle observing active == 0 must
        // never read the stale pre-request timestamp and skip
        // the quiet window.
        Self::stamp(&self.last_activity);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TabNetworkClient {
    pub fn new(user_agent: &str) -> Result<Self, NetError> {
        Self::build(user_agent, None)
    }

    /// Restricted client for the offline corpus benchmark:
    /// outbound fetches may only reach `allowed_origin`,
    /// which must itself be a loopback http origin
    /// (`http://127.0.0.1:<port>` or `http://[::1]:<port>`).
    /// A non-loopback or malformed origin is refused at
    /// construction — the guard fails closed, never
    /// silently unrestricted. Redirects are followed only
    /// within the allowed origin, and environment proxies
    /// are disabled so a proxy cannot route the fixture
    /// origin elsewhere.
    pub fn new_restricted(user_agent: &str, allowed_origin: &str) -> Result<Self, NetError> {
        let parsed = Url::parse(allowed_origin)?;
        let loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "::1" | "localhost"));
        if parsed.scheme() != "http"
            || !loopback
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(NetError::OriginNotAllowed);
        }
        Self::build(user_agent, Some(parsed.origin().ascii_serialization()))
    }

    fn build(user_agent: &str, allowed_origin: Option<String>) -> Result<Self, NetError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(20));
        if let Some(allowed) = &allowed_origin {
            let allowed = allowed.clone();
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                    if attempt.previous().len() >= 5 {
                        attempt.error("too many redirects")
                    } else if attempt.url().origin().ascii_serialization() == allowed
                        && attempt.url().username().is_empty()
                        && attempt.url().password().is_none()
                    {
                        attempt.follow()
                    } else {
                        attempt.error("redirect leaves the allowed fixture origin")
                    }
                }));
        }
        let http = builder.build()?;
        Ok(Self {
            http,
            cookies: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(AtomicU32::new(0)),
            last_activity: Arc::new(StdMutex::new(Instant::now())),
            allowed_origin,
        })
    }

    /// True when this client carries the offline-corpus
    /// origin guard.
    pub fn is_restricted(&self) -> bool {
        self.allowed_origin.is_some()
    }

    fn check_allowed(&self, parsed: &Url) -> Result<(), NetError> {
        if let Some(allowed) = &self.allowed_origin {
            if parsed.origin().ascii_serialization() != *allowed
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(NetError::OriginNotAllowed);
            }
        }
        Ok(())
    }

    pub fn in_flight_count(&self) -> u32 {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub async fn fetch_document(&self, raw_url: &str) -> Result<FetchResponse, NetError> {
        let parsed = Url::parse(raw_url)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(NetError::UnsupportedScheme(parsed.scheme().to_string()));
        }
        // Offline-corpus guard on the parsed URL, before
        // any socket opens: percent/entity/JS-constructed
        // spellings all normalize to the same origin here.
        self.check_allowed(&parsed)?;

        // Held until the body is fully read (or the future is
        // dropped): headers alone do not end tracking (#63).
        let _in_flight = InFlightGuard::new(self);

        let host = parsed.host_str().unwrap_or_default().to_string();
        let cookie_header = self.cookies.lock().await.get(&host).cloned();

        let mut req = self.http.get(parsed);
        if let Some(cookie) = cookie_header {
            req = req.header("Cookie", cookie);
        }

        let resp = req.send().await?;
        // Defense in depth: the redirect policy already
        // refuses hops off the allowed origin, but the
        // final URL is re-checked before its body is read.
        self.check_allowed(resp.url())?;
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
            let elapsed_since_activity = self
                .last_activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .elapsed();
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn in_flight_tracking_covers_delayed_response_body() {
        // Bug #63: headers arriving must not end in-flight
        // tracking; idle only after body completion + quiet.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (headers_tx, headers_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                      Content-Length: 11\r\nConnection: close\r\n\r\nhello",
                )
                .await
                .expect("write headers+partial");
            socket.flush().await.expect("flush");
            let _ = headers_tx.send(());
            // Hold the body open until the test releases it:
            // deterministic, no fixed sleep.
            let _ = release_rx.await;
            socket.write_all(b" world").await.expect("write rest");
            socket.flush().await.expect("flush rest");
        });

        let client = Arc::new(TabNetworkClient::new("AiBrowser-Test/0.1").expect("client"));
        let fetch_client = Arc::clone(&client);
        let fetch = tokio::spawn(async move {
            fetch_client
                .fetch_document(&format!("http://127.0.0.1:{port}/slow"))
                .await
        });
        headers_rx.await.expect("headers sent");
        // Body still streaming for ~500ms: still in flight, and
        // a short idle wait must time out, not report idle.
        assert_eq!(
            client.in_flight_count(),
            1,
            "request must stay in flight while body downloads"
        );
        let (timed_out, active) = client.wait_for_idle(50, 150).await;
        assert!(timed_out, "idle wait must time out mid-body");
        assert_eq!(active, 1, "one request still active mid-body");
        let _ = release_tx.send(());

        let resp = fetch.await.expect("fetch task").expect("fetch ok");
        assert_eq!(resp.body, "hello world");
        assert_eq!(client.in_flight_count(), 0, "done after body");
        let (timed_out, active) = client.wait_for_idle(50, 2_000).await;
        assert!(!timed_out, "idle after body + quiet window");
        assert_eq!(active, 0);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn restricted_client_blocks_off_origin_and_redirect_escape() {
        // Dot #90 loop 1 P2-01: the corpus runtime guard
        // must refuse parsed URLs off the fixture origin —
        // other loopback ports, https, userinfo confusion —
        // and a redirect hop off the origin, while the
        // fixture origin itself still fetches.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let origin = format!("http://127.0.0.1:{port}");
        let server = tokio::spawn(async move {
            // Two requests: the allowed page, then the
            // redirector. Blocked fetches never connect.
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let response: &[u8] = if request.contains("/redirect") {
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/escape\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                };
                let _ = socket.write_all(response).await;
                let _ = socket.shutdown().await;
            }
        });

        let client = TabNetworkClient::new_restricted("AiBrowser-Test/0.1", &origin)
            .expect("restricted client");
        assert!(client.is_restricted());
        let resp = client
            .fetch_document(&format!("{origin}/page.html"))
            .await
            .expect("fixture origin fetches");
        assert_eq!(resp.body, "hello");

        for blocked in [
            "http://127.0.0.1:9/partner".to_string(),
            format!("https://127.0.0.1:{port}/page.html"),
            format!("http://user@127.0.0.1:{port}/page.html"),
            "http://example.com/page.html".to_string(),
        ] {
            let err = client
                .fetch_document(&blocked)
                .await
                .expect_err("off-origin fetch must refuse");
            assert!(
                matches!(err, NetError::OriginNotAllowed),
                "{blocked}: {err:?}"
            );
        }

        let err = client
            .fetch_document(&format!("{origin}/redirect"))
            .await
            .expect_err("redirect off the fixture origin must refuse");
        assert!(
            !matches!(err, NetError::OriginNotAllowed),
            "redirect refusal surfaces as an HTTP error: {err:?}"
        );
        server.await.expect("server task");

        // Construction fails closed on a non-loopback or
        // credentialed allowed origin.
        assert!(TabNetworkClient::new_restricted("t", "http://example.com").is_err());
        assert!(TabNetworkClient::new_restricted("t", "https://127.0.0.1:8443").is_err());
        assert!(TabNetworkClient::new_restricted("t", "not a url").is_err());
    }
}
