//! Network + security differential oracle vs Chromium
//! (ADR-0117, ADR-0118, Refs #154).
//!
//! The geometry/semantic oracle (ADR-0071, ADR-0116)
//! compares what both engines render from the same
//! fixture file. It says nothing about what either
//! engine puts on the wire. This module compares
//! document-navigation network behaviour: a synthetic
//! loopback HTTP server records an exact request ledger
//! (method, request target, status sent, and whether a
//! `Cookie`/`Authorization` header was present — never
//! header values) while our `TabNetworkClient` and
//! headless Chromium each navigate the same case. The
//! ledgers must match exactly, entry for entry, in
//! order; a missing, extra, reordered, or mutated entry
//! fails the case.
//!
//! Two cases are expected divergences, asserted just as
//! exactly per side rather than absorbed by a tolerance:
//! cookie custody (our renderer client has no cookie
//! jar, ADR-0095, so a `Set-Cookie` is never echoed;
//! Chromium echoes it) and cross-origin redirect (our
//! navigation gate refuses the hop before any socket to
//! the second origin opens, ADR-0084; Chromium follows).
//! If either side stops diverging in exactly the
//! recorded way, the case fails — the divergence is the
//! security assertion, not an exception.
//!
//! Security cases (ADR-0118) are absolute, not
//! tolerance-based: initial-URL userinfo refused before
//! any socket, redirect-hop userinfo refused after the
//! initial request is recorded (Chromium strips
//! userinfo and loads without `Authorization` absent a
//! 401 challenge — pinned divergence), foreign
//! `Domain` and out-of-`Path` cookies echoed by neither
//! side, in-`Path` cookie echoed by Chromium only.
//! Synthetic credentials only; presence recorded,
//! values never.
//!
//! Boundaries: synthetic loopback fixtures only, GET
//! document navigation only. Subresource loading, form
//! POST wire behaviour, header parity beyond credential
//! presence (User-Agent/Accept differ by design), TLS,
//! and browser security parity beyond these cases are
//! not claimed here. G-REAL HOLD unchanged.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use net::{NetError, TabNetworkClient};
use serde::Serialize;

/// One recorded request. Credential headers are recorded
/// as presence only; values never enter the ledger, the
/// scorecard, or a CI log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LedgerEntry {
    pub method: String,
    pub target: String,
    pub status: u16,
    pub cookie_present: bool,
    pub authorization_present: bool,
}

fn entry(method: &str, target: &str, status: u16, cookie: bool) -> LedgerEntry {
    LedgerEntry {
        method: method.to_string(),
        target: target.to_string(),
        status,
        cookie_present: cookie,
        authorization_present: false,
    }
}

/// Per-case network scorecard. Ledgers are fixture-
/// authored synthetic paths only, safe to print.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NetworkCaseScorecard {
    pub case: String,
    pub expected_divergence: bool,
    pub ours_primary: Vec<LedgerEntry>,
    pub ours_secondary: Vec<LedgerEntry>,
    pub chromium_primary: Vec<LedgerEntry>,
    pub chromium_secondary: Vec<LedgerEntry>,
    pub verdict: String,
    pub error: Option<String>,
}

struct CaseSpec {
    name: &'static str,
    start_path: &'static str,
    /// Start URL carries synthetic userinfo credentials
    /// (security differential, ADR-0118).
    userinfo: bool,
    /// Restricted loopback client (origin guard) vs the
    /// plain client whose navigation gate is under test.
    restricted: bool,
    expected_divergence: bool,
    ours_error: Option<&'static str>,
    ours_marker: Option<&'static str>,
    chromium_marker: Option<&'static str>,
    ours_primary: Vec<LedgerEntry>,
    ours_secondary: Vec<LedgerEntry>,
    chromium_primary: Vec<LedgerEntry>,
    chromium_secondary: Vec<LedgerEntry>,
}

fn case_specs() -> Vec<CaseSpec> {
    let plain = vec![entry("GET", "/plain", 200, false)];
    let chain = vec![
        entry("GET", "/r1", 302, false),
        entry("GET", "/r2", 301, false),
        entry("GET", "/final", 200, false),
    ];
    let missing = vec![entry("GET", "/missing", 404, false)];
    let query = vec![entry("GET", "/q?a=1&b=two", 200, false)];
    vec![
        CaseSpec {
            name: "plain_document",
            start_path: "/plain",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("NET-PLAIN"),
            chromium_marker: Some("NET-PLAIN"),
            ours_primary: plain.clone(),
            ours_secondary: Vec::new(),
            chromium_primary: plain,
            chromium_secondary: Vec::new(),
        },
        CaseSpec {
            name: "redirect_chain",
            start_path: "/r1",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("NET-FINAL"),
            chromium_marker: Some("NET-FINAL"),
            ours_primary: chain.clone(),
            ours_secondary: Vec::new(),
            chromium_primary: chain,
            chromium_secondary: Vec::new(),
        },
        CaseSpec {
            name: "not_found",
            start_path: "/missing",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("NET-NOT-FOUND"),
            chromium_marker: Some("NET-NOT-FOUND"),
            ours_primary: missing.clone(),
            ours_secondary: Vec::new(),
            chromium_primary: missing,
            chromium_secondary: Vec::new(),
        },
        // The fragment is client-side only: it must not
        // reach the server on either side, while the
        // query reaches it byte-for-byte.
        CaseSpec {
            name: "query_and_fragment",
            start_path: "/q?a=1&b=two#frag",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("NET-QUERY"),
            chromium_marker: Some("NET-QUERY"),
            ours_primary: query.clone(),
            ours_secondary: Vec::new(),
            chromium_primary: query,
            chromium_secondary: Vec::new(),
        },
        // Expected divergence (ADR-0095 custody): our
        // renderer client drops Set-Cookie and never
        // echoes it; Chromium's jar echoes it on the
        // redirect hop. Both ledgers asserted exactly.
        CaseSpec {
            name: "cookie_custody",
            start_path: "/set",
            userinfo: false,
            restricted: true,
            expected_divergence: true,
            ours_error: None,
            ours_marker: Some("NET-ECHO"),
            chromium_marker: Some("NET-ECHO"),
            ours_primary: vec![
                entry("GET", "/set", 302, false),
                entry("GET", "/echo", 200, false),
            ],
            ours_secondary: Vec::new(),
            chromium_primary: vec![
                entry("GET", "/set", 302, false),
                entry("GET", "/echo", 200, true),
            ],
            chromium_secondary: Vec::new(),
        },
        // Expected divergence (ADR-0084 gate): our
        // same-origin gate refuses the cross-origin hop
        // before any request reaches the second origin;
        // Chromium follows it. Plain (unrestricted)
        // client, so the gate — not the corpus origin
        // guard — is what is measured.
        CaseSpec {
            name: "cross_origin_redirect",
            start_path: "/cross",
            userinfo: false,
            restricted: false,
            expected_divergence: true,
            ours_error: Some("redirect_refused"),
            ours_marker: None,
            chromium_marker: Some("NET-LANDING"),
            ours_primary: vec![entry("GET", "/cross", 302, false)],
            ours_secondary: Vec::new(),
            chromium_primary: vec![entry("GET", "/cross", 302, false)],
            chromium_secondary: vec![entry("GET", "/landing", 200, false)],
        },
        // Security differential (ADR-0118). Expected
        // divergence: URL userinfo credentials are refused
        // by our client before any socket opens; Chromium
        // strips them and loads without Authorization
        // (no 401 challenge in this fixture).
        CaseSpec {
            name: "userinfo_initial_url",
            start_path: "/plain",
            userinfo: true,
            restricted: false,
            expected_divergence: true,
            ours_error: Some("origin_not_allowed"),
            ours_marker: None,
            chromium_marker: Some("SEC-PLAIN"),
            ours_primary: Vec::new(),
            ours_secondary: Vec::new(),
            chromium_primary: vec![entry("GET", "/plain", 200, false)],
            chromium_secondary: Vec::new(),
        },
        // Expected divergence: a same-origin redirect hop
        // carrying userinfo is refused by our gate;
        // Chromium follows with userinfo stripped.
        CaseSpec {
            name: "redirect_to_userinfo",
            start_path: "/to-userinfo",
            userinfo: false,
            restricted: false,
            expected_divergence: true,
            ours_error: Some("redirect_refused"),
            ours_marker: None,
            chromium_marker: Some("SEC-LANDING"),
            ours_primary: vec![entry("GET", "/to-userinfo", 302, false)],
            ours_secondary: Vec::new(),
            chromium_primary: vec![
                entry("GET", "/to-userinfo", 302, false),
                entry("GET", "/landing", 200, false),
            ],
            chromium_secondary: Vec::new(),
        },
        // Absolute agreement: a Set-Cookie for a foreign
        // Domain is never echoed by either side (Chromium
        // rejects it; our client has no jar).
        CaseSpec {
            name: "cookie_foreign_domain",
            start_path: "/set-foreign",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("SEC-ECHO"),
            chromium_marker: Some("SEC-ECHO"),
            ours_primary: vec![
                entry("GET", "/set-foreign", 302, false),
                entry("GET", "/echo", 200, false),
            ],
            ours_secondary: Vec::new(),
            chromium_primary: vec![
                entry("GET", "/set-foreign", 302, false),
                entry("GET", "/echo", 200, false),
            ],
            chromium_secondary: Vec::new(),
        },
        // Absolute agreement: a Path-scoped cookie is not
        // sent outside its path by either side.
        CaseSpec {
            name: "cookie_path_scope",
            start_path: "/set-path",
            userinfo: false,
            restricted: true,
            expected_divergence: false,
            ours_error: None,
            ours_marker: Some("SEC-ECHO"),
            chromium_marker: Some("SEC-ECHO"),
            ours_primary: vec![
                entry("GET", "/set-path", 302, false),
                entry("GET", "/echo", 200, false),
            ],
            ours_secondary: Vec::new(),
            chromium_primary: vec![
                entry("GET", "/set-path", 302, false),
                entry("GET", "/echo", 200, false),
            ],
            chromium_secondary: Vec::new(),
        },
        // Matched in-scope control for cookie_path_scope:
        // same Path=/other stimulus, redirect inside the
        // path. Chromium echoes, ours never does — proves
        // the scoped stimulus is real, not a missing
        // header trivially passing the agreement case.
        CaseSpec {
            name: "cookie_path_in_scope",
            start_path: "/set-path-in",
            userinfo: false,
            restricted: true,
            expected_divergence: true,
            ours_error: None,
            ours_marker: Some("SEC-ECHO"),
            chromium_marker: Some("SEC-ECHO"),
            ours_primary: vec![
                entry("GET", "/set-path-in", 302, false),
                entry("GET", "/other/echo", 200, false),
            ],
            ours_secondary: Vec::new(),
            chromium_primary: vec![
                entry("GET", "/set-path-in", 302, false),
                entry("GET", "/other/echo", 200, true),
            ],
            chromium_secondary: Vec::new(),
        },
    ]
}

struct Route {
    status: u16,
    location: Option<String>,
    set_cookie: Option<&'static str>,
    marker: &'static str,
}

fn route(case: &str, secondary: bool, target: &str, secondary_port: u16, own_port: u16) -> Route {
    let plain = |status: u16, marker: &'static str| Route {
        status,
        location: None,
        set_cookie: None,
        marker,
    };
    let redirect = |status: u16, location: String| Route {
        status,
        location: Some(location),
        set_cookie: None,
        marker: "",
    };
    if secondary {
        return match (case, target) {
            ("cross_origin_redirect", "/landing") => plain(200, "NET-LANDING"),
            _ => plain(404, "NET-UNEXPECTED-SECONDARY"),
        };
    }
    match (case, target) {
        ("plain_document", "/plain") => plain(200, "NET-PLAIN"),
        ("redirect_chain", "/r1") => redirect(302, "/r2".to_string()),
        ("redirect_chain", "/r2") => redirect(301, "/final".to_string()),
        ("redirect_chain", "/final") => plain(200, "NET-FINAL"),
        ("not_found", "/missing") => plain(404, "NET-NOT-FOUND"),
        ("query_and_fragment", "/q?a=1&b=two") => plain(200, "NET-QUERY"),
        ("cookie_custody", "/set") => Route {
            status: 302,
            location: Some("/echo".to_string()),
            set_cookie: Some("session=synthetic-fixture; Path=/"),
            marker: "",
        },
        ("cookie_custody", "/echo") => plain(200, "NET-ECHO"),
        ("cross_origin_redirect", "/cross") => {
            redirect(302, format!("http://127.0.0.1:{secondary_port}/landing"))
        }
        ("userinfo_initial_url", "/plain") => plain(200, "SEC-PLAIN"),
        ("redirect_to_userinfo", "/to-userinfo") => redirect(
            302,
            format!("http://synthetic-user:synthetic-pass@127.0.0.1:{own_port}/landing"),
        ),
        ("redirect_to_userinfo", "/landing") => plain(200, "SEC-LANDING"),
        ("cookie_foreign_domain", "/set-foreign") => Route {
            status: 302,
            location: Some("/echo".to_string()),
            set_cookie: Some("session=synthetic-fixture; Domain=example.com; Path=/"),
            marker: "",
        },
        ("cookie_foreign_domain", "/echo") => plain(200, "SEC-ECHO"),
        ("cookie_path_scope", "/set-path") => Route {
            status: 302,
            location: Some("/echo".to_string()),
            set_cookie: Some("session=synthetic-fixture; Path=/other"),
            marker: "",
        },
        ("cookie_path_scope", "/echo") => plain(200, "SEC-ECHO"),
        ("cookie_path_in_scope", "/set-path-in") => Route {
            status: 302,
            location: Some("/other/echo".to_string()),
            set_cookie: Some("session=synthetic-fixture; Path=/other"),
            marker: "",
        },
        ("cookie_path_in_scope", "/other/echo") => plain(200, "SEC-ECHO"),
        _ => plain(404, "NET-UNEXPECTED"),
    }
}

const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;

/// Parse a request head into (method, target, cookie
/// present, authorization present). Header values are
/// inspected for presence only and never retained.
fn parse_request_head(head: &str) -> Option<(String, String, bool, bool)> {
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    if method.is_empty() || !target.starts_with('/') {
        return None;
    }
    let mut cookie = false;
    let mut authorization = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, _value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "cookie" => cookie = true,
                "authorization" => authorization = true,
                _ => {}
            }
        }
    }
    Some((method, target, cookie, authorization))
}

struct LedgerServer {
    port: u16,
    ledger: Arc<Mutex<Vec<LedgerEntry>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    connections: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    /// First capture failure (accept error, worker
    /// panic, incomplete/unparseable request). Any
    /// capture failure invalidates the ledger: finish()
    /// errors instead of returning surviving entries as
    /// a normal, possibly passing, capture.
    capture_error: Arc<Mutex<Option<String>>>,
}

fn record_capture_error(slot: &Arc<Mutex<Option<String>>>, message: String) {
    if let Ok(mut guard) = slot.lock() {
        if guard.is_none() {
            *guard = Some(message);
        }
    }
}

impl LedgerServer {
    fn start(case: &'static str, secondary: bool, secondary_port: u16) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|err| format!("network oracle bind failed: {err}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("network oracle nonblocking failed: {err}"))?;
        let port = listener
            .local_addr()
            .map_err(|err| format!("network oracle addr failed: {err}"))?
            .port();
        let ledger = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let capture_error = Arc::new(Mutex::new(None));
        let thread_ledger = Arc::clone(&ledger);
        let thread_stop = Arc::clone(&stop);
        let thread_connections = Arc::clone(&connections);
        let thread_capture_error = Arc::clone(&capture_error);
        let handle = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // Accept even after stop is set: a
                    // connection already queued in the
                    // backlog at shutdown must be drained
                    // into the ledger, never dropped, or
                    // an absence assertion could pass on
                    // an incomplete capture.
                    let conn_ledger = Arc::clone(&thread_ledger);
                    let conn_capture_error = Arc::clone(&thread_capture_error);
                    let conn = std::thread::spawn(move || {
                        handle_connection(
                            stream,
                            case,
                            secondary,
                            secondary_port,
                            port,
                            conn_ledger,
                            conn_capture_error,
                        );
                    });
                    match thread_connections.lock() {
                        Ok(mut guard) => guard.push(conn),
                        Err(_) => record_capture_error(
                            &thread_capture_error,
                            "network oracle connection registry poisoned".to_string(),
                        ),
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    record_capture_error(
                        &thread_capture_error,
                        format!("network oracle accept failed: {err}"),
                    );
                    break;
                }
            }
        });
        Ok(Self {
            port,
            ledger,
            stop,
            handle: Some(handle),
            connections,
            capture_error,
        })
    }

    fn shutdown(&mut self) {
        // Deterministic drain, no fixed sleep: set stop,
        // the accept loop drains every already-queued
        // connection before breaking on WouldBlock, then
        // join the accept thread and every connection
        // thread. A connection thread ends when its
        // client closes (response is `Connection: close`;
        // a speculative socket ends when the browser
        // process exits) or at its read timeout, so the
        // ledger is complete when the joins return.
        // finish() is called only after the client has
        // exited or its fetch returned, so no new
        // connection can arrive after the drain.
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                record_capture_error(
                    &self.capture_error,
                    "network oracle accept thread panicked".to_string(),
                );
            }
        }
        match self.connections.lock() {
            Ok(mut guard) => {
                for conn in guard.drain(..) {
                    if conn.join().is_err() {
                        record_capture_error(
                            &self.capture_error,
                            "network oracle connection thread panicked".to_string(),
                        );
                    }
                }
            }
            Err(_) => record_capture_error(
                &self.capture_error,
                "network oracle connection registry poisoned".to_string(),
            ),
        }
    }

    fn finish(mut self) -> Result<Vec<LedgerEntry>, String> {
        self.shutdown();
        if let Ok(guard) = self.capture_error.lock() {
            if let Some(message) = guard.clone() {
                return Err(message);
            }
        } else {
            return Err("network oracle capture state poisoned".to_string());
        }
        self.ledger
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| "network oracle ledger poisoned".to_string())
    }
}

impl Drop for LedgerServer {
    fn drop(&mut self) {
        // RAII cleanup: a setup or launch error after the
        // listener starts must not leak the accept thread
        // or socket. Bounded by the connection read
        // timeout.
        self.shutdown();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    case: &'static str,
    secondary: bool,
    secondary_port: u16,
    own_port: u16,
    ledger: Arc<Mutex<Vec<LedgerEntry>>>,
    capture_error: Arc<Mutex<Option<String>>>,
) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(3)));
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut read_error: Option<String> = None;
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > MAX_REQUEST_HEAD_BYTES {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                read_error = Some(format!("network oracle request read failed: {err}"));
                break;
            }
        }
    }
    if buf.is_empty() && read_error.is_none() {
        // Speculative/preconnect socket that closed with
        // no request bytes: not a ledger entry.
        return;
    }
    // Anything else must be a complete request head.
    // A partial or unparseable request invalidates the
    // capture: credential-absence fields must never be
    // evaluated on incomplete bytes.
    if let Some(message) = read_error {
        record_capture_error(&capture_error, message);
        return;
    }
    if !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        record_capture_error(
            &capture_error,
            "network oracle incomplete request head".to_string(),
        );
        return;
    }
    let head = String::from_utf8_lossy(&buf);
    let Some((method, target, cookie, authorization)) = parse_request_head(&head) else {
        record_capture_error(
            &capture_error,
            "network oracle unparseable request head".to_string(),
        );
        return;
    };
    let routed = route(case, secondary, &target, secondary_port, own_port);
    match ledger.lock() {
        Ok(mut guard) => guard.push(LedgerEntry {
            method,
            target,
            status: routed.status,
            cookie_present: cookie,
            authorization_present: authorization,
        }),
        Err(_) => {
            record_capture_error(&capture_error, "network oracle ledger poisoned".to_string());
            return;
        }
    }
    let reason = match routed.status {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        404 => "Not Found",
        _ => "Status",
    };
    // `data:,` icon: no favicon request may pollute the
    // exact ledger on the Chromium side.
    let body = format!(
        "<html><head><link rel=\"icon\" href=\"data:,\"><title>net</title></head><body>{}</body></html>",
        routed.marker
    );
    let mut response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n",
        routed.status,
        reason,
        body.len()
    );
    if let Some(location) = &routed.location {
        response.push_str(&format!("Location: {location}\r\n"));
    }
    if let Some(cookie) = routed.set_cookie {
        response.push_str(&format!("Set-Cookie: {cookie}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&body);
    if let Err(err) = stream
        .write_all(response.as_bytes())
        .and_then(|()| stream.flush())
    {
        record_capture_error(
            &capture_error,
            format!("network oracle response write failed: {err}"),
        );
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SideOutcome {
    primary: Vec<LedgerEntry>,
    secondary: Vec<LedgerEntry>,
    marker: Option<String>,
    error: Option<String>,
}

/// Exact body-text extraction: the text between the
/// first `<body>` and its `</body>`, untrimmed — a
/// whitespace-only mutation around the marker is a
/// mismatch. No substring search for the expected
/// marker — the whole body text must equal it.
fn extract_body_text(html: &str) -> Option<String> {
    let start = html.find("<body>")? + "<body>".len();
    let end = html[start..].find("</body>")? + start;
    Some(html[start..end].to_string())
}

/// Exact ledger comparison: same entries, same order.
/// Any mutated field, extra entry, missing entry, or
/// reorder is a mismatch.
pub fn compare_ledgers(ours: &[LedgerEntry], chromium: &[LedgerEntry]) -> Result<(), String> {
    if ours == chromium {
        return Ok(());
    }
    let first_diff = ours
        .iter()
        .zip(chromium.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| ours.len().min(chromium.len()));
    Err(format!(
        "ledger mismatch at entry {first_diff}: ours {} entries, chromium {} entries",
        ours.len(),
        chromium.len()
    ))
}

fn validate_side(
    case: &str,
    side: &str,
    outcome: &SideOutcome,
    expected_primary: &[LedgerEntry],
    expected_secondary: &[LedgerEntry],
    expected_marker: Option<&str>,
    expected_error: Option<&str>,
) -> Result<(), String> {
    compare_ledgers(&outcome.primary, expected_primary)
        .map_err(|err| format!("{case} {side} primary {err}"))?;
    compare_ledgers(&outcome.secondary, expected_secondary)
        .map_err(|err| format!("{case} {side} secondary {err}"))?;
    if outcome.marker.as_deref() != expected_marker {
        return Err(format!(
            "{case} {side} body marker {:?} != expected {:?}",
            outcome.marker, expected_marker
        ));
    }
    if outcome.error.as_deref() != expected_error {
        return Err(format!(
            "{case} {side} error {:?} != expected {:?}",
            outcome.error, expected_error
        ));
    }
    Ok(())
}

fn validate_case(
    spec: &CaseSpec,
    ours: &SideOutcome,
    chromium: &SideOutcome,
) -> Result<(), String> {
    validate_side(
        spec.name,
        "ours",
        ours,
        &spec.ours_primary,
        &spec.ours_secondary,
        spec.ours_marker,
        spec.ours_error,
    )?;
    validate_side(
        spec.name,
        "chromium",
        chromium,
        &spec.chromium_primary,
        &spec.chromium_secondary,
        spec.chromium_marker,
        None,
    )?;
    if !spec.expected_divergence {
        compare_ledgers(&ours.primary, &chromium.primary)
            .map_err(|err| format!("{} primary {err}", spec.name))?;
        compare_ledgers(&ours.secondary, &chromium.secondary)
            .map_err(|err| format!("{} secondary {err}", spec.name))?;
    } else if ours.primary == chromium.primary && ours.secondary == chromium.secondary {
        // The recorded divergence stopped happening:
        // that is a failure, not a pass.
        return Err(format!(
            "{} expected divergence no longer observed",
            spec.name
        ));
    }
    Ok(())
}

fn error_kind(err: &NetError) -> &'static str {
    match err {
        NetError::RedirectRefused => "redirect_refused",
        NetError::OriginNotAllowed => "origin_not_allowed",
        NetError::UnsupportedScheme(_) => "unsupported_scheme",
        NetError::DeadlineExceeded => "deadline_exceeded",
        NetError::FormBodyTooLarge => "form_body_too_large",
        NetError::InvalidUrl(_) => "invalid_url",
        NetError::Http(_) => "http",
    }
}

/// Synthetic fixture credentials must never ride an
/// error string, even via Chromium stderr echoing the
/// start URL.
fn redact_synthetic_credentials(text: &str) -> String {
    text.replace("synthetic-user", "[redacted]")
        .replace("synthetic-pass", "[redacted]")
}

fn start_url(spec: &CaseSpec, port: u16) -> String {
    if spec.userinfo {
        format!(
            "http://synthetic-user:synthetic-pass@127.0.0.1:{port}{}",
            spec.start_path
        )
    } else {
        format!("http://127.0.0.1:{port}{}", spec.start_path)
    }
}

fn run_our_side(spec: &CaseSpec) -> Result<SideOutcome, String> {
    // Secondary first so the primary's cross-origin
    // Location can name its real port.
    let secondary = LedgerServer::start(spec.name, true, 0)?;
    let primary = LedgerServer::start(spec.name, false, secondary.port)?;
    let origin = format!("http://127.0.0.1:{}", primary.port);
    let url = start_url(spec, primary.port);
    let client = if spec.restricted {
        TabNetworkClient::new_restricted("AiBrowser-NetworkOracle/0.1", &origin)
    } else {
        TabNetworkClient::new("AiBrowser-NetworkOracle/0.1")
    }
    .map_err(|err| format!("{} client build failed: {}", spec.name, error_kind(&err)))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("{} runtime build failed: {err}", spec.name))?;
    let result = runtime.block_on(client.fetch_document(&url));
    let (marker, error) = match result {
        Ok(resp) => (extract_body_text(&resp.body), None),
        Err(err) => (None, Some(error_kind(&err).to_string())),
    };
    Ok(SideOutcome {
        primary: primary.finish()?,
        secondary: secondary.finish()?,
        marker,
        error,
    })
}

/// Create `dir` exclusively, owner-only on Unix.
/// Returns `Ok(false)` when the path already exists —
/// a pre-existing directory is never adopted.
fn create_exclusive_dir(dir: &Path) -> Result<bool, String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(format!("network oracle profile dir failed: {err}")),
    }
}

/// Allocate an exclusively-owned private temp directory:
/// creation fails if the path exists, so a stale
/// directory from an interrupted run (or PID reuse) is
/// never adopted, and cleanup only ever removes a
/// directory this run created.
fn exclusive_temp_dir(tag: &str) -> Result<std::path::PathBuf, String> {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "ai_browser_net_oracle_{}_{}_{}_{}",
            std::process::id(),
            tag,
            nanos,
            seq
        ));
        if create_exclusive_dir(&dir)? {
            return Ok(dir);
        }
    }
    Err("network oracle profile dir: no exclusive name available".to_string())
}

fn run_chromium_side(bin: &Path, spec: &CaseSpec) -> Result<SideOutcome, String> {
    let secondary = LedgerServer::start(spec.name, true, 0)?;
    let primary = LedgerServer::start(spec.name, false, secondary.port)?;
    let url = start_url(spec, primary.port);
    let profile_dir = exclusive_temp_dir(spec.name)?;
    let mut args = crate::oracle::chromium_base_args(1280, 720, &profile_dir);
    args.push("--virtual-time-budget=10000".to_string());
    args.push("--dump-dom".to_string());
    args.push(url);
    let run = crate::oracle::run_chromium(bin, &args);
    // Clean up only the directory this run created, and
    // drain both ledgers before propagating any error,
    // so no failure exit leaks a server. A cleanup
    // failure is surfaced, never silently left behind.
    let cleanup = std::fs::remove_dir_all(&profile_dir)
        .map_err(|err| format!("{} profile cleanup failed: {err}", spec.name));
    let primary_ledger = primary.finish();
    let secondary_ledger = secondary.finish();
    cleanup?;
    let primary_ledger = primary_ledger?;
    let secondary_ledger = secondary_ledger?;
    let (success, stdout, stderr) = run?;
    if !success {
        return Err(format!(
            "{} chromium dump-dom failed: {}",
            spec.name,
            redact_synthetic_credentials(&stderr)
                .chars()
                .take(400)
                .collect::<String>()
        ));
    }
    let dom = String::from_utf8_lossy(&stdout);
    Ok(SideOutcome {
        primary: primary_ledger,
        secondary: secondary_ledger,
        marker: extract_body_text(&dom),
        error: None,
    })
}

/// Exact pinned case set. A completed oracle run must
/// carry precisely these cases, once each — deleting or
/// duplicating a whole case fails the summary, it does
/// not pass on the survivors.
pub const EXPECTED_NETWORK_CASES: [&str; 11] = [
    "plain_document",
    "redirect_chain",
    "not_found",
    "query_and_fragment",
    "cookie_custody",
    "cross_origin_redirect",
    "userinfo_initial_url",
    "redirect_to_userinfo",
    "cookie_foreign_domain",
    "cookie_path_scope",
    "cookie_path_in_scope",
];

/// Run every network case against both engines. A case
/// that errors on either side is a failed scorecard,
/// never a skipped pass; the caller only invokes this
/// when a Chromium binary exists (the same fail-closed
/// SKIPPED/required rule as the fixture oracle).
pub fn run_network_differential(bin: &Path) -> Vec<NetworkCaseScorecard> {
    case_specs()
        .iter()
        .map(|spec| {
            let ours = run_our_side(spec);
            let chromium = run_chromium_side(bin, spec);
            match (ours, chromium) {
                (Ok(ours), Ok(chromium)) => {
                    let verdict = validate_case(spec, &ours, &chromium);
                    NetworkCaseScorecard {
                        case: spec.name.to_string(),
                        expected_divergence: spec.expected_divergence,
                        ours_primary: ours.primary,
                        ours_secondary: ours.secondary,
                        chromium_primary: chromium.primary,
                        chromium_secondary: chromium.secondary,
                        verdict: if verdict.is_ok() { "pass" } else { "fail" }.to_string(),
                        error: verdict.err(),
                    }
                }
                (Err(err), _) | (_, Err(err)) => NetworkCaseScorecard {
                    case: spec.name.to_string(),
                    expected_divergence: spec.expected_divergence,
                    ours_primary: Vec::new(),
                    ours_secondary: Vec::new(),
                    chromium_primary: Vec::new(),
                    chromium_secondary: Vec::new(),
                    verdict: "error".to_string(),
                    error: Some(err),
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> CaseSpec {
        case_specs()
            .into_iter()
            .find(|s| s.name == name)
            .expect("case exists")
    }

    fn outcome(
        primary: Vec<LedgerEntry>,
        secondary: Vec<LedgerEntry>,
        marker: Option<&str>,
        error: Option<&str>,
    ) -> SideOutcome {
        SideOutcome {
            primary,
            secondary,
            marker: marker.map(str::to_string),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn ledger_comparison_detects_every_mutation() {
        let base = vec![
            entry("GET", "/r1", 302, false),
            entry("GET", "/final", 200, false),
        ];
        assert!(compare_ledgers(&base, &base).is_ok());
        let mutations: Vec<Vec<LedgerEntry>> = vec![
            // method, target, status, cookie, authorization
            vec![entry("POST", "/r1", 302, false), base[1].clone()],
            vec![entry("GET", "/r1x", 302, false), base[1].clone()],
            vec![entry("GET", "/r1", 301, false), base[1].clone()],
            vec![entry("GET", "/r1", 302, true), base[1].clone()],
            vec![
                LedgerEntry {
                    authorization_present: true,
                    ..base[0].clone()
                },
                base[1].clone(),
            ],
            // extra, missing, reordered, substring-similar
            vec![base[0].clone(), base[1].clone(), base[1].clone()],
            vec![base[0].clone()],
            vec![base[1].clone(), base[0].clone()],
            vec![entry("GET", "/r", 302, false), base[1].clone()],
        ];
        for mutated in mutations {
            assert!(
                compare_ledgers(&base, &mutated).is_err(),
                "mutation must be detected: {mutated:?}"
            );
        }
    }

    #[test]
    fn request_head_records_presence_never_values() {
        let head = "GET /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: session=secret-value\r\nAuthorization: Bearer secret-token\r\n\r\n";
        let (method, target, cookie, authorization) = parse_request_head(head).expect("parses");
        assert_eq!(method, "GET");
        assert_eq!(target, "/echo");
        assert!(cookie);
        assert!(authorization);
        assert!(parse_request_head("").is_none());
        assert!(parse_request_head("GET http://example.test/ HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn body_text_extraction_is_exact() {
        assert_eq!(
            extract_body_text("<html><body>NET-PLAIN</body></html>").as_deref(),
            Some("NET-PLAIN")
        );
        assert_eq!(extract_body_text("<html></html>"), None);
        // Extra body content is a different body, not a
        // substring pass.
        assert_ne!(
            extract_body_text("<body>NET-PLAIN extra</body>").as_deref(),
            Some("NET-PLAIN")
        );
        // Whitespace-only mutation is a mismatch too:
        // extraction is exact, never trimmed.
        assert_ne!(
            extract_body_text("<body> NET-PLAIN\n</body>").as_deref(),
            Some("NET-PLAIN")
        );
    }

    #[test]
    fn queued_connection_at_shutdown_is_drained_into_ledger() {
        use std::io::Write;
        // A connection queued in the backlog when finish()
        // sets stop must still be accepted and recorded;
        // dropping it would let an absence assertion pass
        // on an incomplete ledger.
        let server = LedgerServer::start("plain_document", false, 0).expect("server starts");
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).expect("client connects");
        stream
            .write_all(b"GET /plain HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("client writes");
        let ledger = server.finish().expect("capture complete");
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0].method, "GET");
        assert_eq!(ledger[0].target, "/plain");
        assert_eq!(ledger[0].status, 200);
    }

    #[test]
    fn exclusive_temp_dirs_never_collide_or_adopt_existing() {
        let first = exclusive_temp_dir("plain_document").expect("first dir");
        let second = exclusive_temp_dir("plain_document").expect("second dir");
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        std::fs::remove_dir_all(&first).expect("cleanup first");
        std::fs::remove_dir_all(&second).expect("cleanup second");
    }

    #[test]
    fn preexisting_sentinel_dir_is_never_adopted() {
        let base = exclusive_temp_dir("sentinel_base").expect("base dir");
        let sentinel = base.join("profile");
        std::fs::create_dir(&sentinel).expect("sentinel dir");
        std::fs::write(sentinel.join("keep"), b"keep").expect("sentinel file");
        let created = create_exclusive_dir(&sentinel).expect("no error");
        assert!(!created);
        assert_eq!(
            std::fs::read(sentinel.join("keep")).expect("sentinel intact"),
            b"keep"
        );
        std::fs::remove_dir_all(&base).expect("cleanup base");
    }

    #[test]
    fn partial_request_invalidates_capture_empty_socket_does_not() {
        use std::io::Write;
        // Empty speculative socket: closes with no bytes,
        // capture stays valid and empty.
        let server = LedgerServer::start("plain_document", false, 0).expect("server starts");
        let stream = TcpStream::connect(("127.0.0.1", server.port)).expect("connects");
        drop(stream);
        assert_eq!(server.finish().expect("empty capture valid").len(), 0);
        // Partial request head (no terminator, then EOF):
        // credential fields must not be read off
        // incomplete bytes; the capture fails closed.
        let server = LedgerServer::start("plain_document", false, 0).expect("server starts");
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).expect("connects");
        stream
            .write_all(b"GET /plain HTTP/1.1\r\nCookie: session=x")
            .expect("writes partial");
        stream
            .shutdown(std::net::Shutdown::Write)
            .expect("half close");
        assert!(server.finish().is_err());
    }

    #[test]
    fn injected_capture_error_invalidates_finish() {
        let server = LedgerServer::start("plain_document", false, 0).expect("server starts");
        record_capture_error(
            &server.capture_error,
            "network oracle accept failed: injected".to_string(),
        );
        assert!(server.finish().is_err());
    }

    #[test]
    fn synthetic_credentials_are_redacted_from_errors() {
        let redacted = redact_synthetic_credentials(
            "failed http://synthetic-user:synthetic-pass@127.0.0.1/plain",
        );
        assert!(!redacted.contains("synthetic-user"));
        assert!(!redacted.contains("synthetic-pass"));
    }

    #[test]
    fn cookie_case_stimuli_are_exactly_as_claimed() {
        // Omitting or altering the scoped Set-Cookie
        // stimulus must fail here, not trivially pass the
        // no-echo agreement cases.
        assert_eq!(
            route("cookie_foreign_domain", false, "/set-foreign", 0, 0).set_cookie,
            Some("session=synthetic-fixture; Domain=example.com; Path=/")
        );
        assert_eq!(
            route("cookie_path_scope", false, "/set-path", 0, 0).set_cookie,
            Some("session=synthetic-fixture; Path=/other")
        );
        assert_eq!(
            route("cookie_path_in_scope", false, "/set-path-in", 0, 0).set_cookie,
            Some("session=synthetic-fixture; Path=/other")
        );
        assert_eq!(
            route("cookie_custody", false, "/set", 0, 0).set_cookie,
            Some("session=synthetic-fixture; Path=/")
        );
    }

    #[test]
    fn expected_case_set_matches_case_specs_exactly() {
        let mut names: Vec<&str> = case_specs().iter().map(|s| s.name).collect();
        names.sort_unstable();
        let mut expected = EXPECTED_NETWORK_CASES.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected);
    }

    #[test]
    fn expected_divergence_must_actually_diverge() {
        let spec = spec("cookie_custody");
        let ours = outcome(
            spec.ours_primary.clone(),
            Vec::new(),
            spec.ours_marker,
            None,
        );
        // Chromium behaving like ours (no cookie echo)
        // must fail: the divergence is the assertion.
        let chromium_like_ours = ours.clone();
        assert!(validate_case(&spec, &ours, &chromium_like_ours).is_err());
        let chromium = outcome(
            spec.chromium_primary.clone(),
            Vec::new(),
            spec.chromium_marker,
            None,
        );
        assert!(validate_case(&spec, &ours, &chromium).is_ok());
    }

    #[test]
    fn our_client_ledgers_match_every_case_expectation() {
        // Loopback integration for our side only; the
        // Chromium side runs in the CI oracle gate.
        for spec in case_specs() {
            let ours = run_our_side(&spec).expect("our side runs");
            validate_side(
                spec.name,
                "ours",
                &ours,
                &spec.ours_primary,
                &spec.ours_secondary,
                spec.ours_marker,
                spec.ours_error,
            )
            .unwrap_or_else(|err| panic!("{err}"));
        }
    }
}
