//! Deterministic two-account HTTPS fixture (#139).
//!
//! Test support only — never linked into `browser_shell`/`tab_renderer`.
//! Synthetic accounts only; no real credentials, no external network:
//! binds `127.0.0.1:0`, serves HTTPS with a committed self-signed
//! localhost certificate (fixture key, worthless outside tests), and
//! exposes a server-side request ledger so later isolation E2E
//! (#141/#146/#151/#153) can assert what the server actually saw.
//!
//! Determinism: session ids are a counter (`sess-0001`, ...), session
//! expiry runs on an injected logical clock ([`TwoAccountFixture::advance_time`]),
//! and account data is fixed. Two runs of the same script produce the
//! same tokens, markers, and ledger for sequential scripts
//! (ordering across concurrent requests is not guaranteed).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// Fixture version; bump on any wire-visible change so E2E evidence
/// can name the exact fixture it ran against.
pub const FIXTURE_VERSION: u32 = 2;

pub const ALICE_USER: &str = "alice@example.test";
pub const ALICE_PASSWORD: &str = "alice-synthetic-password";
pub const ALICE_MARKER: &str = "PRIVATE-ALICE-MARKER";
pub const BOB_USER: &str = "bob@example.test";
pub const BOB_PASSWORD: &str = "bob-synthetic-password";
pub const BOB_MARKER: &str = "PRIVATE-BOB-MARKER";

/// Default session TTL in logical seconds.
pub const DEFAULT_SESSION_TTL_SECS: u64 = 300;

const CERT_PEM: &str = include_str!("../fixtures/localhost-cert.pem");
const CA_PEM: &str = include_str!("../fixtures/localhost-ca.pem");
const KEY_PEM: &str = include_str!("../fixtures/localhost-key.pem");

/// PEM of the fixture CA; test clients pin this as their only
/// root (the server presents a leaf signed by it; the CA key is
/// not committed). Never trust it outside tests.
pub fn fixture_ca_pem() -> &'static str {
    CA_PEM
}

/// How the presented cookies classified, without recording any
/// token value. Lets isolation E2E distinguish "no session cookie
/// sent" from "session sent but unresolved/expired".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPresentation {
    /// No `session` cookie pair at all (header absent or unrelated
    /// cookies only — see `cookie_present` to tell those apart).
    Absent,
    /// A `session` cookie was sent but did not resolve to a live
    /// session (unknown, logged out, or expired).
    Unresolved,
    /// A `session` cookie resolved to a live account.
    Valid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRecord {
    pub method: String,
    pub path: String,
    /// Account the presented session cookie resolved to, if any.
    pub account: Option<String>,
    /// Any Cookie header was present (not necessarily `session`).
    pub cookie_present: bool,
    /// A `session` cookie pair was present. Never the value.
    pub session_cookie_present: bool,
    pub session: SessionPresentation,
    /// An Authorization header was present. Never the value.
    pub authorization_present: bool,
}

struct Session {
    user: String,
    expires_at: u64,
}

struct State {
    now_secs: u64,
    ttl_secs: u64,
    next_session: u64,
    sessions: HashMap<String, Session>,
    ledger: Vec<RequestRecord>,
}

pub struct TwoAccountFixture {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl TwoAccountFixture {
    pub fn start() -> std::io::Result<Self> {
        Self::start_with_ttl(DEFAULT_SESSION_TTL_SECS)
    }

    pub fn start_with_ttl(ttl_secs: u64) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let config = Arc::new(server_config()?);
        let state = Arc::new(Mutex::new(State {
            now_secs: 0,
            ttl_secs,
            next_session: 1,
            sessions: HashMap::new(),
            ledger: Vec::new(),
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let accept_thread = {
            let state = Arc::clone(&state);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    match stream {
                        Ok(stream) => {
                            let state = Arc::clone(&state);
                            let config = Arc::clone(&config);
                            std::thread::spawn(move || handle(stream, config, state));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Ok(Self {
            addr,
            state,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base URL; `localhost` matches the certificate SAN.
    pub fn base_url(&self) -> String {
        format!("https://localhost:{}", self.addr.port())
    }

    /// Advance the logical clock; sessions past their TTL stop
    /// resolving (server-side expiry, independent of cookie Max-Age).
    pub fn advance_time(&self, secs: u64) {
        let mut state = self.state.lock().expect("fixture state");
        state.now_secs += secs;
        let now = state.now_secs;
        state.sessions.retain(|_, s| s.expires_at > now);
    }

    pub fn ledger(&self) -> Vec<RequestRecord> {
        self.state.lock().expect("fixture state").ledger.clone()
    }

    /// Server-side assertion helper: requests to `path` that resolved
    /// to `account`.
    pub fn ledger_count(&self, path: &str, account: Option<&str>) -> usize {
        self.ledger()
            .iter()
            .filter(|r| r.path == path && r.account.as_deref() == account)
            .count()
    }
}

impl Drop for TwoAccountFixture {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake the accept loop so it can observe shutdown.
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

fn pem_der(pem: &str, label: &str) -> std::io::Result<Vec<u8>> {
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    let _ = label;
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn server_config() -> std::io::Result<rustls::ServerConfig> {
    let cert = CertificateDer::from(pem_der(CERT_PEM, "CERTIFICATE")?);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pem_der(KEY_PEM, "PRIVATE KEY")?));
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(std::io::Error::other)
}

fn account_for(user: &str, password: &str) -> Option<(&'static str, &'static str)> {
    match (user, password) {
        (ALICE_USER, ALICE_PASSWORD) => Some((ALICE_USER, ALICE_MARKER)),
        (BOB_USER, BOB_PASSWORD) => Some((BOB_USER, BOB_MARKER)),
        _ => None,
    }
}

fn marker_for(user: &str) -> &'static str {
    if user == ALICE_USER {
        ALICE_MARKER
    } else {
        BOB_MARKER
    }
}

fn handle(mut stream: TcpStream, config: Arc<rustls::ServerConfig>, state: Arc<Mutex<State>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(mut conn) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut tls = rustls::Stream::new(&mut conn, &mut stream);
    // Bounded read: header + small form body only.
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 16 * 1024 {
                    return;
                }
                if request_complete(&buf) {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut parts = text.splitn(2, "\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let body = parts.next().unwrap_or("");
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut rl = request_line.split_whitespace();
    let method = rl.next().unwrap_or("").to_string();
    let path = rl.next().unwrap_or("/").to_string();
    let cookie = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.trim().to_string());
    let authorization_present = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
    let session_id = cookie.as_deref().and_then(|c| {
        c.split(';')
            .filter_map(|p| p.trim().split_once('='))
            .find(|(k, _)| *k == "session")
            .map(|(_, v)| v.to_string())
    });

    let (status, headers, response_body) = {
        let mut state = state.lock().expect("fixture state");
        let account = session_id
            .as_deref()
            .and_then(|id| state.sessions.get(id))
            .filter(|s| s.expires_at > state.now_secs)
            .map(|s| s.user.clone());
        let session = match (&session_id, &account) {
            (None, _) => SessionPresentation::Absent,
            (Some(_), None) => SessionPresentation::Unresolved,
            (Some(_), Some(_)) => SessionPresentation::Valid,
        };
        state.ledger.push(RequestRecord {
            method: method.clone(),
            path: path.clone(),
            account: account.clone(),
            cookie_present: cookie.is_some(),
            session_cookie_present: session_id.is_some(),
            session,
            authorization_present,
        });
        route(
            &method,
            &path,
            body,
            account.as_deref(),
            session_id.as_deref(),
            &mut state,
        )
    };

    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response_body.len()
    );
    for (k, v) in headers {
        response.push_str(&format!("{k}: {v}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&response_body);
    let _ = tls.write_all(response.as_bytes());
    let _ = tls.flush();
}

fn request_complete(buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let content_length = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    body.len() >= content_length
}

fn route(
    method: &str,
    path: &str,
    body: &str,
    account: Option<&str>,
    session_id: Option<&str>,
    state: &mut State,
) -> (String, Vec<(String, String)>, String) {
    let html = |s: &str| {
        (
            "200 OK".to_string(),
            vec![("Content-Type".into(), "text/html".into())],
            s.to_string(),
        )
    };
    match (method, path) {
        ("GET", "/") | ("GET", "/login") => html(
            "<html><title>Fixture Login</title><form method=\"post\" action=\"/login\">\
             <input name=\"user\"><input name=\"password\" type=\"password\">\
             <button>Sign in</button></form></html>",
        ),
        ("POST", "/login") => {
            let user = form_field(body, "user").unwrap_or_default();
            let password = form_field(body, "password").unwrap_or_default();
            match account_for(&user, &password) {
                Some((user, _)) => {
                    let id = format!("sess-{:04}", state.next_session);
                    state.next_session += 1;
                    let ttl = state.ttl_secs;
                    let expires_at = state.now_secs + ttl;
                    state.sessions.insert(
                        id.clone(),
                        Session {
                            user: user.to_string(),
                            expires_at,
                        },
                    );
                    (
                        "302 Found".into(),
                        vec![
                            ("Location".into(), "/dashboard".into()),
                            (
                                "Set-Cookie".into(),
                                format!(
                                    "session={id}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={ttl}"
                                ),
                            ),
                        ],
                        String::new(),
                    )
                }
                None => (
                    "401 Unauthorized".into(),
                    vec![("Content-Type".into(), "text/html".into())],
                    "<html>invalid credentials</html>".into(),
                ),
            }
        }
        ("GET", "/dashboard") => match account {
            Some(user) => html(&format!(
                "<html><title>Dashboard</title><p>{user}</p><p>{}</p></html>",
                marker_for(user)
            )),
            None => (
                "302 Found".into(),
                vec![("Location".into(), "/login".into())],
                String::new(),
            ),
        },
        ("POST", "/logout") => {
            if let Some(id) = session_id {
                state.sessions.remove(id);
            }
            (
                "302 Found".into(),
                vec![
                    ("Location".into(), "/login".into()),
                    (
                        "Set-Cookie".into(),
                        "session=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0".into(),
                    ),
                ],
                String::new(),
            )
        }
        ("POST", p) if p.starts_with("/redirect307?to=") => {
            let target = percent_decode(&p["/redirect307?to=".len()..]);
            (
                "307 Temporary Redirect".into(),
                vec![("Location".into(), target)],
                String::new(),
            )
        }
        ("GET", p) if p.starts_with("/redirect?to=") => {
            // Synthetic cross-origin redirect for #141 stripping
            // proofs. Target is percent-decoded; fixture-only.
            let target = percent_decode(&p["/redirect?to=".len()..]);
            (
                "302 Found".into(),
                vec![("Location".into(), target)],
                String::new(),
            )
        }
        ("GET", "/set-cookie") => (
            "200 OK".into(),
            vec![
                ("Content-Type".into(), "text/html".into()),
                (
                    "Set-Cookie".into(),
                    "planted=1; HttpOnly; Secure; SameSite=Lax; Path=/".into(),
                ),
            ],
            "planted".into(),
        ),
        ("GET", "/whoami") => html(account.unwrap_or("anonymous")),
        _ => (
            "404 Not Found".into(),
            vec![("Content-Type".into(), "text/html".into())],
            "<html>not found</html>".into(),
        ),
    }
}

fn form_field(body: &str, name: &str) -> Option<String> {
    body.split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| percent_decode(v))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
