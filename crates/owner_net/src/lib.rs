//! Owner-side cookie jar + credentialed fetch (#141, ADR-0100).
//!
//! Custody boundary (ADR-0095): this crate is linked only into
//! `browser_shell` (the privileged owner). `tab_renderer` must never
//! depend on it — the renderer keeps its credential-free client and
//! never possesses a jar, a cookie value, or an `Authorization`
//! secret. There is no `document.cookie` surface and no API that
//! enumerates cookie values; the only way a value leaves the jar is
//! inside a `Cookie` header the owner itself attaches to a request
//! it makes. `Debug` output is redacted.
//!
//! Scope is synthetic-only until G-REAL: in-memory jar plus
//! encrypted persistent jars (#147, ADR-0105, in
//! [`encrypted_jar`]; shell wiring deferred), no real accounts.
//! Attachment is stricter than browsers on redirects: once a chain
//! leaves its initial origin, neither `Cookie` nor `Authorization`
//! is attached for the rest of the chain, even where cookie domain
//! rules (which ignore ports) would otherwise match.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

pub mod encrypted_jar;

pub const MAX_COOKIES: usize = 256;
pub const MAX_COOKIE_PAIR_BYTES: usize = 4096;
pub const MAX_SET_COOKIE_BYTES: usize = 8192;
const MAX_REDIRECT_HOPS: usize = 5;
pub const MAX_RESPONSE_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

/// How a request relates to the site that set the cookie, for
/// SameSite evaluation. The owner declares this; page content
/// cannot upgrade it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestContext {
    /// Top-level navigation, same-site.
    TopLevelSameSite,
    /// Top-level navigation arriving cross-site (e.g. a link).
    /// `safe_method` is true for GET/HEAD.
    TopLevelCrossSite { safe_method: bool },
    /// Subresource / fetch. Credential-free by default at the
    /// client layer; SameSite is still evaluated if the owner
    /// explicitly opts in.
    Subresource { same_site: bool },
}

#[derive(Clone)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
    /// Unix seconds; `None` = session cookie.
    expires_at: Option<u64>,
    creation_seq: u64,
}

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .finish_non_exhaustive()
    }
}

/// In-memory owner-side jar. One instance = one future partition
/// (#146 binds instances to partitions; this slice does not claim
/// partition isolation).
#[derive(Default)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
    next_seq: u64,
}

impl std::fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieJar")
            .field("count", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if let Some(rest) = request_path.strip_prefix(cookie_path) {
        return cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

fn default_path(request_path: &str) -> String {
    if !request_path.starts_with('/') {
        return "/".into();
    }
    match request_path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(idx) => request_path[..idx].to_string(),
    }
}

/// Parse an `Expires` IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`)
/// to unix seconds. Deliberately narrow: unparseable dates make the
/// attribute ignored, per RFC 6265bis.
fn parse_expires(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day: u64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    // Bound remotely supplied components before any arithmetic:
    // out-of-range dates are ignored, never wrapped or panicking.
    if !(1601..=9999).contains(&year) || day == 0 || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 31,
    };
    if day > days_in_month {
        return None;
    }
    // Days since epoch via civil calendar arithmetic.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        // Valid pre-epoch date: already expired (expiry-only
        // deletion), not an ignored attribute.
        return Some(0);
    }
    Some(days as u64 * 86_400 + hour * 3600 + min * 60 + sec)
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Drop every cookie that would be sent to `host` — exact
    /// host-only cookies and parent-domain cookies alike
    /// (owner-initiated logout / partition teardown primitive).
    pub fn clear_host(&mut self, host: &str) {
        let host = host.to_ascii_lowercase();
        self.cookies
            .retain(|c| !(domain_matches(&host, &c.domain) && (!c.host_only || c.domain == host)));
    }

    pub fn clear_all(&mut self) {
        self.cookies.clear();
    }

    /// Store one `Set-Cookie` header value received from `url`.
    /// Returns true if stored (or if it deleted an existing cookie).
    /// Rejected cookies are dropped silently — a server cannot
    /// establish state outside its own domain/path scope, and no
    /// error detail (which would echo server text) is returned.
    pub fn store_set_cookie(&mut self, url: &Url, header: &str) -> bool {
        self.store_set_cookie_at(url, header, now_unix())
    }

    pub fn store_set_cookie_at(&mut self, url: &Url, header: &str, now: u64) -> bool {
        if header.len() > MAX_SET_COOKIE_BYTES {
            return false;
        }
        let Some(host) = url.host_str().map(|h| h.to_ascii_lowercase()) else {
            return false;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let mut segments = header.split(';');
        let Some(pair) = segments.next() else {
            return false;
        };
        let Some((name, value)) = pair.trim().split_once('=') else {
            return false;
        };
        let name = name.trim();
        let value = value.trim().trim_matches('"');
        if name.is_empty()
            || name.len() + value.len() > MAX_COOKIE_PAIR_BYTES
            || name.bytes().any(|b| b <= b' ' || b == b'=' || b == b';')
            || value.bytes().any(|b| b < b' ' || b == 0x7f || b == b';')
        {
            return false;
        }

        let mut domain_attr: Option<String> = None;
        let mut path_attr: Option<String> = None;
        let mut max_age: Option<i64> = None;
        let mut expires: Option<u64> = None;
        let mut secure = false;
        let mut http_only = false;
        let mut same_site = SameSite::Lax;
        for segment in segments {
            let segment = segment.trim();
            let (key, val) = match segment.split_once('=') {
                Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
                None => (segment.to_ascii_lowercase(), ""),
            };
            match key.as_str() {
                "domain" => {
                    let d = val.trim_start_matches('.').to_ascii_lowercase();
                    if !d.is_empty() {
                        domain_attr = Some(d);
                    }
                }
                "path" if val.starts_with('/') => path_attr = Some(val.to_string()),
                "max-age" => max_age = val.parse::<i64>().ok(),
                "expires" => expires = parse_expires(val),
                "secure" => secure = true,
                "httponly" => http_only = true,
                "samesite" => {
                    same_site = match val.to_ascii_lowercase().as_str() {
                        "strict" => SameSite::Strict,
                        "none" => SameSite::None,
                        _ => SameSite::Lax,
                    }
                }
                _ => {}
            }
        }

        // Domain scope: attribute must domain-match the origin host;
        // IP hosts may only set host-only cookies.
        let (domain, host_only) = match &domain_attr {
            Some(d) => {
                let host_is_ip = host.parse::<std::net::IpAddr>().is_ok();
                if host_is_ip || !domain_matches(&host, d) || !d.contains('.') && !is_loopback(d) {
                    return false;
                }
                (d.clone(), false)
            }
            None => (host.clone(), true),
        };

        // Secure cookies may only be set over https (loopback is a
        // secure context); SameSite=None requires Secure.
        let secure_context = url.scheme() == "https" || is_loopback(&host);
        if secure && !secure_context {
            return false;
        }
        if same_site == SameSite::None && !secure {
            return false;
        }
        // Prefix hardening (RFC 6265bis).
        if let Some(rest) = name.strip_prefix("__Secure-") {
            if rest.is_empty() || !secure {
                return false;
            }
        }
        if let Some(rest) = name.strip_prefix("__Host-") {
            if rest.is_empty() || !secure || !host_only || path_attr.as_deref() != Some("/") {
                return false;
            }
        }

        let path = path_attr.unwrap_or_else(|| default_path(url.path()));
        let expires_at = match max_age {
            Some(age) if age <= 0 => Some(0),
            Some(age) => Some(now.saturating_add(age as u64)),
            None => expires,
        };

        // Replace same (name, domain, path); expiry in the past is
        // a deletion (logout).
        self.cookies
            .retain(|c| !(c.name == name && c.domain == domain && c.path == path));
        if expires_at.is_some_and(|e| e <= now) {
            return true;
        }
        if self.cookies.len() >= MAX_COOKIES {
            // Evict oldest; a flooding origin cannot grow the jar
            // without bound.
            self.cookies.sort_by_key(|c| c.creation_seq);
            self.cookies.remove(0);
        }
        self.next_seq += 1;
        self.cookies.push(Cookie {
            name: name.to_string(),
            value: value.to_string(),
            domain,
            host_only,
            path,
            secure,
            http_only,
            same_site,
            expires_at,
            creation_seq: self.next_seq,
        });
        true
    }

    fn same_site_allows(cookie: &Cookie, context: RequestContext) -> bool {
        matches!(
            (cookie.same_site, context),
            (_, RequestContext::TopLevelSameSite)
                | (SameSite::None, _)
                | (
                    SameSite::Lax,
                    RequestContext::TopLevelCrossSite { safe_method: true }
                )
                | (
                    SameSite::Lax | SameSite::Strict,
                    RequestContext::Subresource { same_site: true }
                )
        )
    }

    /// Build the `Cookie` header for a request the owner is about
    /// to make to `url`, or `None` if nothing matches. Expired
    /// cookies are purged, never sent. Ordering: longer paths
    /// first, then creation order (RFC 6265bis).
    pub fn cookie_header(&mut self, url: &Url, context: RequestContext) -> Option<String> {
        self.cookie_header_at(url, context, now_unix())
    }

    pub fn cookie_header_at(
        &mut self,
        url: &Url,
        context: RequestContext,
        now: u64,
    ) -> Option<String> {
        let host = url.host_str()?.to_ascii_lowercase();
        self.cookies
            .retain(|c| c.expires_at.is_none_or(|e| e > now));
        let secure_context = url.scheme() == "https" || is_loopback(&host);
        let mut matched: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| {
                let host_ok = if c.host_only {
                    c.domain == host
                } else {
                    domain_matches(&host, &c.domain)
                };
                host_ok
                    && path_matches(url.path(), &c.path)
                    && (!c.secure || secure_context)
                    && Self::same_site_allows(c, context)
            })
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then(a.creation_seq.cmp(&b.creation_seq))
        });
        Some(
            matched
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// True if a cookie with this name exists for the host.
    /// Presence only — values are never exposed.
    pub fn has_cookie(&self, host: &str, name: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.cookies
            .iter()
            .any(|c| c.name == name && domain_matches(&host, &c.domain))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OwnerNetError {
    #[error("invalid URL")]
    InvalidUrl,
    #[error("unsupported scheme")]
    UnsupportedScheme,
    #[error("redirect refused")]
    RedirectRefused,
    #[error("deadline exceeded")]
    DeadlineExceeded,
    /// No URL or header text rides this error.
    #[error("HTTP request failed")]
    Http,
}

/// Response handed back toward the renderer side of the owner:
/// status/body/final URL only. `Set-Cookie` and other headers are
/// consumed owner-side and never forwarded.
#[derive(Debug, Clone)]
pub struct OwnerResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// Owner-mediated credentialed fetch. Holds the jar; the renderer
/// never sees it. Redirects are followed manually so attachment is
/// re-decided per hop.
pub struct OwnerFetchClient {
    http: reqwest::Client,
    jar: CookieJar,
    deadline: Duration,
}

impl std::fmt::Debug for OwnerFetchClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerFetchClient")
            .field("jar", &self.jar)
            .finish_non_exhaustive()
    }
}

impl OwnerFetchClient {
    pub fn new(user_agent: &str) -> Result<Self, OwnerNetError> {
        Self::build(user_agent, None)
    }

    /// Synthetic-fixture client: pin one PEM root as the only trust
    /// anchor (built-in roots and proxies disabled), matching the
    /// #139 fixture client discipline.
    pub fn new_pinned_root(user_agent: &str, root_pem: &str) -> Result<Self, OwnerNetError> {
        let cert =
            reqwest::Certificate::from_pem(root_pem.as_bytes()).map_err(|_| OwnerNetError::Http)?;
        Self::build(user_agent, Some(cert))
    }

    fn build(
        user_agent: &str,
        pinned: Option<reqwest::Certificate>,
    ) -> Result<Self, OwnerNetError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if let Some(cert) = pinned {
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(cert);
        }
        Ok(Self {
            http: builder.build().map_err(|_| OwnerNetError::Http)?,
            jar: CookieJar::new(),
            deadline: Duration::from_secs(8),
        })
    }

    pub fn jar(&self) -> &CookieJar {
        &self.jar
    }

    pub fn jar_mut(&mut self) -> &mut CookieJar {
        &mut self.jar
    }

    /// Top-level navigation fetch (GET or form POST). Cookies for
    /// the initial origin are attached; `authorization`, when the
    /// owner supplies one, is bound to the initial origin. A hop
    /// leaving that origin (or downgrading https→http) strips both
    /// for the rest of the chain.
    pub async fn fetch_top_level(
        &mut self,
        raw_url: &str,
        post_body: Option<String>,
        authorization: Option<&str>,
        context: RequestContext,
    ) -> Result<OwnerResponse, OwnerNetError> {
        self.fetch_inner(raw_url, post_body, authorization, context, true)
            .await
    }

    /// Subresource fetch: credential-free by default (ADR-0095).
    /// No Cookie/Authorization is attached and Set-Cookie is
    /// never stored: a non-credentialed path must not mutate
    /// later authenticated state (Dot #172 loop0 P2).
    pub async fn fetch_subresource(
        &mut self,
        raw_url: &str,
    ) -> Result<OwnerResponse, OwnerNetError> {
        self.fetch_inner(
            raw_url,
            None,
            None,
            RequestContext::Subresource { same_site: false },
            false,
        )
        .await
    }

    async fn fetch_inner(
        &mut self,
        raw_url: &str,
        post_body: Option<String>,
        authorization: Option<&str>,
        context: RequestContext,
        credentialed: bool,
    ) -> Result<OwnerResponse, OwnerNetError> {
        let mut parsed = Url::parse(raw_url).map_err(|_| OwnerNetError::InvalidUrl)?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(OwnerNetError::UnsupportedScheme);
        }
        let initial_origin = parsed.origin().ascii_serialization();
        let deadline = tokio::time::Instant::now() + self.deadline;
        let mut body = post_body;
        let mut hops = 0usize;
        // Once the chain leaves the initial origin, credentials are
        // withheld for every remaining hop.
        let mut credentials_allowed = credentialed;
        loop {
            let mut req = match &body {
                Some(b) => self
                    .http
                    .post(parsed.clone())
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(b.clone()),
                None => self.http.get(parsed.clone()),
            };
            if credentials_allowed {
                if let Some(header) = self.jar.cookie_header(&parsed, context) {
                    req = req.header(reqwest::header::COOKIE, header);
                }
                if let Some(auth) = authorization {
                    req = req.header(reqwest::header::AUTHORIZATION, auth);
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(OwnerNetError::DeadlineExceeded);
            }
            let resp = tokio::time::timeout_at(deadline, req.timeout(remaining).send())
                .await
                .map_err(|_| OwnerNetError::DeadlineExceeded)?
                .map_err(|_| OwnerNetError::Http)?;
            // Store Set-Cookie owner-side only on credentialed
            // hops inside the initial origin (login/logout 302s).
            // Subresources and post-strip cross-origin hops never
            // mutate the jar. Never forwarded.
            if credentials_allowed {
                for value in resp.headers().get_all(reqwest::header::SET_COOKIE) {
                    if let Ok(text) = value.to_str() {
                        self.jar.store_set_cookie(&parsed, text);
                    }
                }
            }
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
                {
                    hops += 1;
                    if hops > MAX_REDIRECT_HOPS {
                        return Err(OwnerNetError::RedirectRefused);
                    }
                    let hop = parsed
                        .join(&location)
                        .map_err(|_| OwnerNetError::RedirectRefused)?;
                    if !matches!(hop.scheme(), "http" | "https")
                        || !hop.username().is_empty()
                        || hop.password().is_some()
                    {
                        return Err(OwnerNetError::RedirectRefused);
                    }
                    let leaves_origin = hop.origin().ascii_serialization() != initial_origin
                        || (parsed.scheme() == "https" && hop.scheme() == "http");
                    // A form body can carry credentials: a
                    // body-preserving redirect (307/308) may not
                    // leave the authorized origin or downgrade.
                    // 301/302/303 drop the body, so they may
                    // proceed credential-free (Dot #172 P1).
                    if leaves_origin && body.is_some() && matches!(status.as_u16(), 307 | 308) {
                        return Err(OwnerNetError::RedirectRefused);
                    }
                    if leaves_origin {
                        credentials_allowed = false;
                    }
                    if matches!(status.as_u16(), 301..=303) {
                        body = None;
                    }
                    parsed = hop;
                    continue;
                }
            }
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/html")
                .to_string();
            // Body capped by bytes, not only duration.
            let mut resp = resp;
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                let chunk = tokio::time::timeout_at(deadline, resp.chunk())
                    .await
                    .map_err(|_| OwnerNetError::DeadlineExceeded)?
                    .map_err(|_| OwnerNetError::Http)?;
                let Some(chunk) = chunk else { break };
                if bytes.len() + chunk.len() > MAX_RESPONSE_BODY_BYTES {
                    return Err(OwnerNetError::Http);
                }
                bytes.extend_from_slice(&chunk);
            }
            // UTF-8 with replacement decoding; charset handling
            // must be verified before navigation routing (#136).
            let text = String::from_utf8_lossy(&bytes).into_owned();
            return Ok(OwnerResponse {
                final_url: parsed.to_string(),
                status: status.as_u16(),
                content_type,
                body: text,
            });
        }
    }
}

/// Opaque partition handle for cookie-jar isolation
/// (#146). Minted only by [`PartitionedCookieJars`]
/// (shell-trusted registration binds it to the
/// registry-issued partition identity); private fields,
/// no numeric constructor, so a caller cannot forge or
/// guess another partition's handle. Numeric addressing
/// stays private to storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PartitionHandle {
    issuer: u64,
    value: u64,
}

/// One cookie jar per partition (#146). Two partitions
/// can hold different logins for the same origin
/// simultaneously; a cookie stored under one handle is
/// never visible under another. Every API takes the
/// handle — there is no global/default jar fallback.
/// No `Default`: construction must allocate a unique
/// issuer through checked initialization.
pub struct PartitionedCookieJars {
    issuer: u64,
    next: u64,
    jars: std::collections::HashMap<PartitionHandle, CookieJar>,
}

impl std::fmt::Debug for PartitionedCookieJars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartitionedCookieJars")
            .field("partitions", &self.jars.len())
            .finish()
    }
}

impl PartitionedCookieJars {
    pub fn new() -> Option<Self> {
        static NEXT_ISSUER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let issuer = NEXT_ISSUER
            .try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |prev| prev.checked_add(1),
            )
            .ok()?
            + 1;
        Some(Self {
            issuer,
            next: 0,
            jars: std::collections::HashMap::new(),
        })
    }

    /// Shell-trusted registration: mint a handle and
    /// create its empty jar. Checked mint, exhaustion
    /// fails closed.
    pub fn register_partition(&mut self) -> Option<PartitionHandle> {
        self.next = self.next.checked_add(1)?;
        let handle = PartitionHandle {
            issuer: self.issuer,
            value: self.next,
        };
        self.jars.insert(handle, CookieJar::new());
        Some(handle)
    }

    pub fn partition_count(&self) -> usize {
        self.jars.len()
    }

    pub fn store_set_cookie(
        &mut self,
        partition: PartitionHandle,
        url: &Url,
        header: &str,
    ) -> bool {
        match self.jars.get_mut(&partition) {
            Some(jar) => jar.store_set_cookie(url, header),
            None => false,
        }
    }

    pub fn cookie_header(
        &mut self,
        partition: PartitionHandle,
        url: &Url,
        context: RequestContext,
    ) -> Option<String> {
        self.jars.get_mut(&partition)?.cookie_header(url, context)
    }

    pub fn has_cookie(&self, partition: PartitionHandle, host: &str, name: &str) -> bool {
        self.jars
            .get(&partition)
            .is_some_and(|jar| jar.has_cookie(host, name))
    }

    /// Partition teardown: drop only that partition's jar.
    pub fn clear_partition(&mut self, partition: PartitionHandle) -> bool {
        self.jars.remove(&partition).is_some()
    }
}
