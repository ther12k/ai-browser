use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use ipc_proto::messages::NavigationGate;
use ipc_proto::types::TaintedText;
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
    /// A redirect hop was refused by the navigation
    /// gate (ADR-0084) or the hop bound was exceeded.
    /// No URL rides this error: hop targets are
    /// page/server-controlled text.
    #[error("redirect hop refused by navigation gate")]
    RedirectRefused,
    #[error("navigation deadline exceeded")]
    DeadlineExceeded,
    /// Encoded POST body over the hard cap
    /// (ADR-0085). Refused before any socket opens;
    /// the body itself never rides the error.
    #[error("form POST body exceeds the size cap")]
    FormBodyTooLarge,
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

/// Per-tab network client with idle tracking. Deliberately NO cookie
/// jar: custody stays owner-side (ADR-0095/0096), so the renderer
/// neither stores `Set-Cookie` nor attaches `Cookie`/`Authorization`.
/// Owner-mediated credential attachment arrives with #141.
pub struct TabNetworkClient {
    http: reqwest::Client,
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
    fetch_deadline: Duration,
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

    /// Owner-declared single-origin client for GUI/headless synthetic
    /// synthetic profile: fetches and redirect hops may only reach
    /// this exact http/https origin. No unrestricted fallback.
    pub fn new_allowed_origin(user_agent: &str, allowed_origin: &str) -> Result<Self, NetError> {
        let parsed = Url::parse(allowed_origin)?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(NetError::OriginNotAllowed);
        }
        Self::build(user_agent, Some(parsed.origin().ascii_serialization()))
    }

    fn build(user_agent: &str, allowed_origin: Option<String>) -> Result<Self, NetError> {
        // Redirects are followed manually in
        // fetch_document_gated so every hop can be
        // re-validated against the navigation gate
        // (ADR-0084); reqwest must never follow one
        // itself, in restricted or normal sessions.
        // No environment proxy ever: a proxy would route around
        // the OS egress profile (Dot #165 loop2 P1).
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(Self::NAVIGATION_DEADLINE)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        let http = builder.build()?;
        Ok(Self {
            http,
            in_flight: Arc::new(AtomicU32::new(0)),
            last_activity: Arc::new(StdMutex::new(Instant::now())),
            allowed_origin,
            fetch_deadline: Self::NAVIGATION_DEADLINE,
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

    /// Maximum redirect hops followed for one
    /// document fetch (ADR-0084). The restricted
    /// corpus client already used 5; normal sessions
    /// now share the same bound instead of reqwest's
    /// silent default of 10.
    pub const MAX_REDIRECT_HOPS: usize = 5;

    /// One deadline for a whole navigation: every
    /// redirect hop and the final body read share it,
    /// so a slow chain cannot restart a per-request
    /// timeout per hop and commit after the caller's
    /// RPC timeout (10s) already fired (Dot #112).
    pub const NAVIGATION_DEADLINE: Duration = Duration::from_secs(8);

    pub fn with_fetch_deadline(mut self, deadline: Duration) -> Self {
        self.fetch_deadline = deadline;
        self
    }

    /// Validate one redirect hop against the gate
    /// (ADR-0084). `initial_origin` is the origin of
    /// the policy-approved destination that started
    /// the chain; hops may stay there or land on an
    /// approved origin, never on a blocked one.
    fn check_redirect_hop(
        &self,
        gate: &NavigationGate,
        initial_origin: &str,
        hop: &Url,
    ) -> Result<(), NetError> {
        if !matches!(hop.scheme(), "http" | "https")
            || !hop.username().is_empty()
            || hop.password().is_some()
        {
            return Err(NetError::RedirectRefused);
        }
        // Restricted client guard applies to every hop
        // exactly as to the initial URL.
        self.check_allowed(hop)
            .map_err(|_| NetError::RedirectRefused)?;
        let origin = hop.origin().ascii_serialization();
        if gate.blocked_origins.contains(&origin) {
            return Err(NetError::RedirectRefused);
        }
        if let Some(restricted) = &gate.restricted_origin {
            if origin != *restricted {
                return Err(NetError::RedirectRefused);
            }
        }
        if origin != initial_origin && !gate.approved_origins.contains(&origin) {
            return Err(NetError::RedirectRefused);
        }
        // Long-query exfiltration: a hop leaving the
        // origin the navigation started from may not
        // carry an unconfirmed long query, even when
        // the hop origin itself is approved.
        let cross_from = gate.from_origin.as_deref() != Some(origin.as_str());
        if cross_from {
            if let Some(query) = hop.query() {
                if query.len() > gate.max_unconfirmed_query_len {
                    return Err(NetError::RedirectRefused);
                }
            }
        }
        Ok(())
    }

    pub async fn fetch_document(&self, raw_url: &str) -> Result<FetchResponse, NetError> {
        self.fetch_document_gated(raw_url, &NavigationGate::same_origin_only())
            .await
    }

    /// Fetch a document, following redirects manually
    /// and re-validating every hop against `gate`
    /// before the hop request is sent (ADR-0084). A
    /// refused hop is an error, never a partial
    /// document: the caller keeps its current
    /// document/history/epoch untouched.
    pub async fn fetch_document_gated(
        &self,
        raw_url: &str,
        gate: &NavigationGate,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_gated(raw_url, None, gate).await
    }

    /// POST an `application/x-www-form-urlencoded`
    /// body to a document URL (ADR-0085), with the
    /// same manual redirect following and per-hop
    /// gate re-validation as a GET fetch. Redirect
    /// semantics are explicit: 303 converts to GET
    /// without the body, 301/302 do the same
    /// (historical browser behaviour for POST), and
    /// 307/308 preserve method and body — but only
    /// through the same gate, so the body can never
    /// be re-sent to a blocked, restricted-escape,
    /// or unapproved origin. An over-cap body is
    /// refused before any socket opens.
    pub async fn post_document_gated(
        &self,
        raw_url: &str,
        body: String,
        gate: &NavigationGate,
    ) -> Result<FetchResponse, NetError> {
        if body.len() > ipc_proto::types::MAX_FORM_POST_BODY_BYTES {
            return Err(NetError::FormBodyTooLarge);
        }
        self.fetch_gated(raw_url, Some(body), gate).await
    }

    async fn fetch_gated(
        &self,
        raw_url: &str,
        post_body: Option<String>,
        gate: &NavigationGate,
    ) -> Result<FetchResponse, NetError> {
        let mut parsed = Url::parse(raw_url)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(NetError::UnsupportedScheme(parsed.scheme().to_string()));
        }
        // Userinfo credentials never reach the wire from
        // the renderer client (ADR-0095 custody, ADR-0118):
        // refuse before any socket opens, on every client,
        // not only restricted ones. The URL is not carried
        // in the error.
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(NetError::OriginNotAllowed);
        }
        // Offline-corpus guard on the parsed URL, before
        // any socket opens: percent/entity/JS-constructed
        // spellings all normalize to the same origin here.
        self.check_allowed(&parsed)?;
        let initial_origin = parsed.origin().ascii_serialization();

        // Held until the body is fully read (or the future is
        // dropped): headers alone do not end tracking (#63).
        let _in_flight = InFlightGuard::new(self);

        let deadline = tokio::time::Instant::now() + self.fetch_deadline;
        let mut hops = 0usize;
        // Current request body: `Some` only while the
        // chain is still a POST (ADR-0085 redirect
        // conversion below clears it).
        let mut body = post_body;
        loop {
            let req = match &body {
                Some(body) => self
                    .http
                    .post(parsed.clone())
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(body.clone()),
                None => self.http.get(parsed.clone()),
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(NetError::DeadlineExceeded);
            }
            let resp = tokio::time::timeout_at(deadline, req.timeout(remaining).send())
                .await
                .map_err(|_| NetError::DeadlineExceeded)?
                .map_err(|e| {
                    if e.is_timeout() {
                        NetError::DeadlineExceeded
                    } else {
                        NetError::Http(e)
                    }
                })?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let location = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                if let Some(location) = location {
                    hops += 1;
                    if hops > Self::MAX_REDIRECT_HOPS {
                        return Err(NetError::RedirectRefused);
                    }
                    let mut hop = parsed
                        .join(&location)
                        .map_err(|_| NetError::RedirectRefused)?;
                    // Fragment inheritance: a Location
                    // without a fragment keeps the
                    // fragment of the URL it redirects
                    // from (client-side only, never sent).
                    if hop.fragment().is_none() {
                        hop.set_fragment(parsed.fragment());
                    }
                    self.check_redirect_hop(gate, &initial_origin, &hop)?;
                    // ADR-0085: 303 always converts to
                    // GET without the body; 301/302 do
                    // the same for POST (historical
                    // browser behaviour); 307/308
                    // preserve method and body through
                    // the gate checked above.
                    if matches!(status.as_u16(), 301..=303) {
                        body = None;
                    }
                    parsed = hop;
                    continue;
                }
                // 3xx without a usable Location is a
                // final response, as browsers treat it.
            }
            // Defense in depth: final URL re-checked
            // before its body is read.
            self.check_allowed(resp.url())?;
            // Fragments are client-side only: reqwest can strip them
            // from its response URL. Keep the fragment of the final
            // approved hop for the document identity and anchor reveal.
            let mut final_url = resp.url().clone();
            final_url.set_fragment(parsed.fragment());
            let final_url = final_url.to_string();
            let status = status.as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/html")
                .to_string();
            // Set-Cookie is dropped on the floor: no renderer-side
            // credential storage (ADR-0095/0096, Dot #165 P1).
            let body = tokio::time::timeout_at(deadline, resp.text())
                .await
                .map_err(|_| NetError::DeadlineExceeded)?
                .map_err(|e| {
                    if e.is_timeout() {
                        NetError::DeadlineExceeded
                    } else {
                        NetError::Http(e)
                    }
                })?;
            let json_api_preview = if content_type.contains("application/json") {
                let preview: String = body.chars().take(2048).collect();
                Some(TaintedText::from_untrusted(preview))
            } else {
                None
            };
            return Ok(FetchResponse {
                final_url,
                status,
                content_type,
                body,
                json_api_preview,
            });
        }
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
    async fn plain_client_refuses_userinfo_before_any_socket() {
        // ADR-0118: URL credentials must never become an
        // Authorization header from the renderer client,
        // even unrestricted. Port 9 discard: refusal must
        // happen before connecting, so no server is needed.
        let client = TabNetworkClient::new("test").expect("client");
        let err = client
            .fetch_document("http://synthetic-user:synthetic-pass@127.0.0.1:9/plain")
            .await
            .expect_err("userinfo refused");
        assert!(matches!(err, NetError::OriginNotAllowed));
    }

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
            matches!(err, NetError::RedirectRefused),
            "redirect refusal is a gate refusal: {err:?}"
        );
        server.await.expect("server task");

        // Construction fails closed on a non-loopback or
        // credentialed allowed origin.
        assert!(TabNetworkClient::new_restricted("t", "http://example.com").is_err());
        assert!(TabNetworkClient::new_restricted("t", "https://127.0.0.1:8443").is_err());
        assert!(TabNetworkClient::new_restricted("t", "not a url").is_err());
    }

    #[tokio::test]
    async fn redirect_hops_regated_against_navigation_gate() {
        // ADR-0084: unrestricted client, shell-issued
        // gate. Same-origin hop follows; blocked,
        // unapproved cross-origin, userinfo, and
        // long-query hops refuse before connecting to
        // the hop target; approved cross-origin follows;
        // a redirect loop stops at the hop bound.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let origin = format!("http://127.0.0.1:{port}");
        let other = TcpListener::bind("127.0.0.1:0").await.expect("bind other");
        let other_port = other.local_addr().expect("addr").port();
        let other_origin = format!("http://127.0.0.1:{other_port}");
        let long_query = "q".repeat(300);
        let server_other_origin = other_origin.clone();
        let server = tokio::spawn(async move {
            let other_origin = server_other_origin;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let response = if path.starts_with("/samefrag") {
                    "HTTP/1.1 302 Found\r\nLocation: /landing#hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if path.starts_with("/same") {
                    "HTTP/1.1 302 Found\r\nLocation: /landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if path.starts_with("/cross") {
                    format!("HTTP/1.1 302 Found\r\nLocation: {other_origin}/landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                } else if path.starts_with("/userinfo") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://user@127.0.0.1:{port}/landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                } else if path.starts_with("/longquery") {
                    format!("HTTP/1.1 302 Found\r\nLocation: {other_origin}/landing?{long_query}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                } else if path.starts_with("/multiple") {
                    "HTTP/1.1 300 Multiple Choices\r\nLocation: /landing\r\nContent-Length: 6\r\nConnection: close\r\n\r\nchoice".to_string()
                } else if path.starts_with("/notmodified") {
                    "HTTP/1.1 304 Not Modified\r\nLocation: /landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if path.starts_with("/loop") {
                    "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let other_server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = other.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nother")
                    .await;
                let _ = socket.shutdown().await;
            }
        });

        let client = TabNetworkClient::new("AiBrowser-Test/0.1").expect("client");
        let gate = NavigationGate {
            from_origin: Some(origin.clone()),
            approved_origins: vec![origin.clone()],
            max_unconfirmed_query_len: 256,
            ..NavigationGate::default()
        };
        let resp = client
            .fetch_document_gated(&format!("{origin}/same"), &gate)
            .await
            .expect("same-origin hop follows");
        assert_eq!(resp.body, "hello");
        assert!(resp.final_url.ends_with("/landing"));

        // Fragment inheritance (ADR-0092): a Location
        // without a fragment keeps the original; a
        // Location fragment replaces it. The fragment
        // is never sent to the server either way.
        let resp = client
            .fetch_document_gated(&format!("{origin}/same#kept"), &gate)
            .await
            .expect("same-origin hop follows");
        assert!(
            resp.final_url.ends_with("/landing#kept"),
            "{}",
            resp.final_url
        );
        let resp = client
            .fetch_document_gated(&format!("{origin}/samefrag#kept"), &gate)
            .await
            .expect("same-origin hop follows");
        assert!(
            resp.final_url.ends_with("/landing#hop"),
            "{}",
            resp.final_url
        );

        for refused in ["/cross", "/userinfo", "/loop"] {
            let err = client
                .fetch_document_gated(&format!("{origin}{refused}"), &gate)
                .await
                .expect_err("hop must refuse");
            assert!(
                matches!(err, NetError::RedirectRefused),
                "{refused}: {err:?}"
            );
        }

        // Approved cross-origin follows, but a blocked
        // origin hard-denies even when approved, and a
        // long query refuses even to an approved origin.
        let mut approved = gate.clone();
        approved.approved_origins.push(other_origin.clone());
        let resp = client
            .fetch_document_gated(&format!("{origin}/cross"), &approved)
            .await
            .expect("approved cross-origin hop follows");
        assert_eq!(resp.body, "other");
        let err = client
            .fetch_document_gated(&format!("{origin}/longquery"), &approved)
            .await
            .expect_err("long-query hop must refuse");
        assert!(matches!(err, NetError::RedirectRefused), "{err:?}");
        approved.blocked_origins.push(other_origin.clone());
        let err = client
            .fetch_document_gated(&format!("{origin}/cross"), &approved)
            .await
            .expect_err("blocked hop must refuse");
        assert!(matches!(err, NetError::RedirectRefused), "{err:?}");
        // Non-redirect 3xx with Location is final:
        // no follow-up request to /landing.
        let resp = client
            .fetch_document_gated(&format!("{origin}/multiple"), &gate)
            .await
            .expect("300 is final");
        assert_eq!((resp.status, resp.body.as_str()), (300, "choice"));
        let resp = client
            .fetch_document_gated(&format!("{origin}/notmodified"), &gate)
            .await
            .expect("304 is final");
        assert_eq!(resp.status, 304);
        server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn slow_redirect_chain_shares_one_deadline_no_late_success() {
        // Each hop delays 150ms; a 200ms whole-
        // navigation deadline must expire mid-chain
        // instead of restarting per hop (Dot #112).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                let _ = socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /slow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                let _ = socket.shutdown().await;
            }
        });
        let client = TabNetworkClient::new("AiBrowser-Test/0.1")
            .expect("client")
            .with_fetch_deadline(Duration::from_millis(200));
        let started = Instant::now();
        let err = client
            .fetch_document(&format!("http://127.0.0.1:{port}/slow"))
            .await
            .expect_err("deadline must expire");
        assert!(matches!(err, NetError::DeadlineExceeded), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_millis(450),
            "{:?}",
            started.elapsed()
        );
        server.abort();
    }

    #[tokio::test]
    async fn form_post_body_and_redirect_method_semantics_gated() {
        // ADR-0085: POST sends the exact urlencoded
        // body with its content type; 303/301 convert
        // to a bodyless GET; 307 preserves method+body
        // same-origin and to an approved origin, and
        // refuses before connecting to an unapproved
        // or blocked origin; an over-cap body never
        // connects at all.
        use std::sync::atomic::AtomicUsize;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let origin = format!("http://127.0.0.1:{port}");
        let other = TcpListener::bind("127.0.0.1:0").await.expect("bind other");
        let other_port = other.local_addr().expect("addr").port();
        let other_origin = format!("http://127.0.0.1:{other_port}");
        let seen = Arc::new(StdMutex::new(Vec::<(String, String, String, String)>::new()));
        let other_seen = Arc::new(StdMutex::new(Vec::<(String, String, String)>::new()));
        let other_hits = Arc::new(AtomicUsize::new(0));

        async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
            let mut raw: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let read = socket.read(&mut buf).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let content_length = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= head_end + 4 + content_length {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&raw).into_owned()
        }

        let server = {
            let seen = Arc::clone(&seen);
            let other_origin = other_origin.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let request = read_request(&mut socket).await;
                    let (head, body) = request
                        .split_once("\r\n\r\n")
                        .map(|(h, b)| (h.to_string(), b.to_string()))
                        .unwrap_or((request.clone(), String::new()));
                    let mut parts = head.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let content_type = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-type")
                                .then(|| value.trim().to_string())
                        })
                        .unwrap_or_default();
                    seen.lock().expect("seen lock").push((
                        method,
                        path.clone(),
                        content_type,
                        body,
                    ));
                    let response = match path.as_str() {
                        "/see-other" => "HTTP/1.1 303 See Other\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/moved" => "HTTP/1.1 301 Moved Permanently\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/preserve" => "HTTP/1.1 307 Temporary Redirect\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/preserve-cross" => format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {other_origin}/echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        _ => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string(),
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            })
        };
        let other_server = {
            let other_seen = Arc::clone(&other_seen);
            let other_hits = Arc::clone(&other_hits);
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = other.accept().await else {
                        return;
                    };
                    other_hits.fetch_add(1, Ordering::SeqCst);
                    let request = read_request(&mut socket).await;
                    let (head, body) = request
                        .split_once("\r\n\r\n")
                        .map(|(h, b)| (h.to_string(), b.to_string()))
                        .unwrap_or((request.clone(), String::new()));
                    let mut parts = head.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    other_seen
                        .lock()
                        .expect("other lock")
                        .push((method, path, body));
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nother")
                        .await;
                    let _ = socket.shutdown().await;
                }
            })
        };

        let client = TabNetworkClient::new("AiBrowser-Test/0.1").expect("client");
        let gate = NavigationGate {
            from_origin: Some(origin.clone()),
            approved_origins: vec![origin.clone()],
            max_unconfirmed_query_len: 256,
            ..NavigationGate::default()
        };
        let body = "q=a+b%26c&empty=".to_string();

        // Direct POST: exact body + content type.
        let resp = client
            .post_document_gated(&format!("{origin}/echo"), body.clone(), &gate)
            .await
            .expect("direct POST");
        assert_eq!(resp.body, "hello");
        // 303 and 301: follow-up is a bodyless GET.
        for path in ["/see-other", "/moved"] {
            let resp = client
                .post_document_gated(&format!("{origin}{path}"), body.clone(), &gate)
                .await
                .expect("converting redirect");
            assert!(
                resp.final_url.ends_with("/echo"),
                "{path}: {}",
                resp.final_url
            );
        }
        // 307 same-origin: method and body preserved.
        client
            .post_document_gated(&format!("{origin}/preserve"), body.clone(), &gate)
            .await
            .expect("307 same-origin");
        {
            let seen = seen.lock().expect("seen lock");
            assert_eq!(
                seen[0],
                (
                    "POST".to_string(),
                    "/echo".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                    body.clone()
                ),
                "direct POST wire shape"
            );
            let get_echoes: Vec<_> = seen
                .iter()
                .filter(|(method, path, _, _)| method == "GET" && path == "/echo")
                .collect();
            assert_eq!(get_echoes.len(), 2, "303+301 both convert to GET: {seen:?}");
            assert!(
                get_echoes.iter().all(|(_, _, _, b)| b.is_empty()),
                "converted GETs carry no body: {seen:?}"
            );
            let post_echoes: Vec<_> = seen
                .iter()
                .filter(|(method, path, _, _)| method == "POST" && path == "/echo")
                .collect();
            assert_eq!(
                post_echoes.len(),
                2,
                "direct + 307-preserved POST reach /echo: {seen:?}"
            );
            assert!(post_echoes.iter().all(|(_, _, _, b)| *b == body));
        }
        // 307 cross-origin unapproved: refused, the
        // other origin is never connected to.
        let err = client
            .post_document_gated(&format!("{origin}/preserve-cross"), body.clone(), &gate)
            .await
            .expect_err("unapproved 307 hop must refuse");
        assert!(matches!(err, NetError::RedirectRefused), "{err:?}");
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "body never sent cross-origin"
        );
        // Approved cross-origin 307 preserves the body;
        // blocked hard-denies even when approved.
        let mut approved = gate.clone();
        approved.approved_origins.push(other_origin.clone());
        let resp = client
            .post_document_gated(&format!("{origin}/preserve-cross"), body.clone(), &approved)
            .await
            .expect("approved 307 hop");
        assert_eq!(resp.body, "other");
        assert_eq!(
            other_seen.lock().expect("other lock").as_slice(),
            [("POST".to_string(), "/echo".to_string(), body.clone())]
        );
        approved.blocked_origins.push(other_origin.clone());
        let err = client
            .post_document_gated(&format!("{origin}/preserve-cross"), body.clone(), &approved)
            .await
            .expect_err("blocked 307 hop must refuse");
        assert!(matches!(err, NetError::RedirectRefused), "{err:?}");
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            1,
            "blocked hop never connects"
        );
        // Over-cap body refuses before connecting.
        let hits_before = seen.lock().expect("seen lock").len();
        let err = client
            .post_document_gated(
                &format!("{origin}/echo"),
                "x".repeat(ipc_proto::types::MAX_FORM_POST_BODY_BYTES + 1),
                &gate,
            )
            .await
            .expect_err("over-cap body must refuse");
        assert!(matches!(err, NetError::FormBodyTooLarge), "{err:?}");
        assert_eq!(seen.lock().expect("seen lock").len(), hits_before);
        server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn set_cookie_is_neither_stored_nor_attached() {
        // Dot #165 P1: renderer fetch must be credential-free. The
        // server ledger proves the second request carries no Cookie
        // header after the first response set one.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (seen_tx, seen_rx) = oneshot::channel::<Vec<String>>();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                requests.push(String::from_utf8_lossy(&buf[..read]).to_lowercase());
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                          Set-Cookie: session=secret; Path=/\r\n\
                          Content-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .expect("write");
                let _ = socket.shutdown().await;
            }
            let _ = seen_tx.send(requests);
        });
        let client = TabNetworkClient::new("AiBrowser-Test/0.1").expect("client");
        for _ in 0..2 {
            client
                .fetch_document(&format!("http://127.0.0.1:{port}/page"))
                .await
                .expect("fetch ok");
        }
        let requests = seen_rx.await.expect("ledger");
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert!(
                !request.contains("cookie:"),
                "renderer attached a cookie: {request}"
            );
            assert!(!request.contains("authorization:"));
        }
        server.await.expect("server task");
    }
}
