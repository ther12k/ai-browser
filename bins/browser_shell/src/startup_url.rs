//! Normal headed startup URL: `browser_shell <http(s)://…>`.
//!
//! Before this module existed, `main` parsed only the headless
//! and `--headed-proof` argument shapes; a bare positional URL
//! matched neither and was silently ignored, so a headed launch
//! opened an empty (black) viewport and never fetched the page
//! the operator named (real-display laptop test, 2026-12-25).
//! Navigation in normal mode was reachable only through the
//! subagent side panel.
//!
//! The fix keeps the existing fail-closed origin model
//! (ADR-0096): a startup URL is accepted only when its origin
//! exactly matches the operator-declared
//! `AI_BROWSER_ALLOWED_ORIGIN`. No declaration, a malformed
//! declaration, or an origin mismatch refuses the launch
//! before any window or renderer exists — the CLI never
//! widens the renderer's network profile by itself.

pub const USAGE: &str = "\
usage: browser_shell [URL]
       browser_shell --headless --url <url> --out <shot.png>
       browser_shell --headed-proof --url <loopback-url> --evidence-log <path.jsonl>

With a URL, the headed shell navigates to it on startup. The
URL origin must match AI_BROWSER_ALLOWED_ORIGIN, e.g.:
  AI_BROWSER_ALLOWED_ORIGIN=http://127.0.0.1:8765 \\
    browser_shell http://127.0.0.1:8765/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupArgs {
    /// Normal headed shell, optionally navigating to this URL.
    Run(Option<String>),
    Help,
}

/// Parse the normal-headed argument shape. Called only after
/// the headless and headed-proof shapes have declined, so any
/// flag here is unknown and must be refused loudly instead of
/// silently ignored (the original bug).
pub fn parse_startup_args(args: &[String]) -> Result<StartupArgs, String> {
    match args {
        [] => Ok(StartupArgs::Run(None)),
        [flag] if flag == "--help" || flag == "-h" => Ok(StartupArgs::Help),
        [url] if !url.starts_with('-') => {
            // Never echo the rejected value: it may carry
            // userinfo/query secrets (shell redaction policy).
            origin_of(url).ok_or_else(|| {
                format!("startup URL must be an http(s) URL without userinfo\n{USAGE}")
            })?;
            Ok(StartupArgs::Run(Some(url.clone())))
        }
        _ => Err(format!("unrecognized arguments\n{USAGE}")),
    }
}

/// Normalized `scheme://host[:port]` origin of an http(s) URL,
/// or `None` for anything else (non-http(s) scheme, userinfo,
/// missing host, bad port, whitespace/control characters).
/// Normalization mirrors `url::Url::origin().ascii_serialization`
/// for the spellings accepted here: scheme and host lowercased,
/// default port dropped.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = split_authority(authority)?;
    if host.is_empty() {
        return None;
    }
    let default_port = if scheme == "http" { 80 } else { 443 };
    match port {
        Some(port) if port != default_port => {
            Some(format!("{scheme}://{}:{port}", host.to_ascii_lowercase()))
        }
        _ => Some(format!("{scheme}://{}", host.to_ascii_lowercase())),
    }
}

fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal, optionally with `:port`.
        let (host, tail) = rest.split_once(']')?;
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
        {
            return None;
        }
        let port = match tail {
            "" => None,
            _ => Some(parse_port(tail.strip_prefix(':')?)?),
        };
        // Origin serialization keeps the brackets; the
        // bracketed host is a prefix of the authority.
        return Some((&authority[..host.len() + 2], port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(parse_port(port)?)),
        None => (authority, None),
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        return None;
    }
    Some((host, port))
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().filter(|port| *port != 0)
}

/// Validate a startup URL against the operator-declared
/// origin. Returns the normalized origin to allow-list for
/// the initial navigation. Fail-closed on every mismatch:
/// the URL alone never grants network access.
pub fn validate_startup_url(url: &str, declared_origin: Option<&str>) -> Result<String, String> {
    let url_origin = origin_of(url)
        .ok_or_else(|| "startup URL must be an http(s) URL without userinfo".to_string())?;
    let declared = declared_origin
        .filter(|origin| !origin.is_empty())
        .ok_or_else(|| {
            format!(
                "AI_BROWSER_ALLOWED_ORIGIN must declare the operator origin \
             ({url_origin}) before a startup URL can be navigated to; \
             refusing launch"
            )
        })?;
    // A declaration is an origin, not a URL: no path beyond
    // "/", no query/fragment.
    let declared_rest = declared
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(declared);
    if declared_rest.contains(['?', '#'])
        || declared_rest
            .split_once('/')
            .is_some_and(|(_, path)| !path.is_empty())
    {
        return Err("AI_BROWSER_ALLOWED_ORIGIN must be a bare http(s) origin".to_string());
    }
    let declared_origin = origin_of(declared)
        .ok_or_else(|| "AI_BROWSER_ALLOWED_ORIGIN must be a valid http(s) origin".to_string())?;
    if declared_origin != url_origin {
        return Err(format!(
            "startup URL origin {url_origin} does not match \
             AI_BROWSER_ALLOWED_ORIGIN {declared_origin}; refusing launch"
        ));
    }
    Ok(url_origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn startup_url_positional_is_parsed_not_ignored() {
        // Regression (2026-12-25 laptop test): this exact
        // launch shape used to fall through every parser and
        // open an empty viewport without fetching.
        assert_eq!(
            parse_startup_args(&args(&["http://127.0.0.1:8765/"])).expect("parse"),
            StartupArgs::Run(Some("http://127.0.0.1:8765/".to_string()))
        );
        assert_eq!(
            parse_startup_args(&args(&[])).expect("parse"),
            StartupArgs::Run(None)
        );
        assert_eq!(
            parse_startup_args(&args(&["--help"])).expect("parse"),
            StartupArgs::Help
        );
    }

    #[test]
    fn startup_args_reject_unknown_flags_and_extra_positionals() {
        for bad in [
            vec!["--url", "http://127.0.0.1:8765/"],
            vec!["http://127.0.0.1:8765/", "http://127.0.0.1:8765/other"],
            vec!["--bogus"],
            vec!["ftp://127.0.0.1:8765/"],
            vec!["http://user:pass@127.0.0.1:8765/"],
            vec!["127.0.0.1:8765"],
        ] {
            let err = parse_startup_args(&args(&bad)).expect_err("refused");
            assert!(err.contains("usage:"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn startup_url_origin_normalizes_case_and_default_port() {
        assert_eq!(
            origin_of("HTTP://Example.COM:80/path?q=1").as_deref(),
            Some("http://example.com")
        );
        assert_eq!(
            origin_of("https://example.com:443/").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:8765/").as_deref(),
            Some("http://127.0.0.1:8765")
        );
        assert_eq!(
            origin_of("http://[::1]:8765/").as_deref(),
            Some("http://[::1]:8765")
        );
        for bad in [
            "http://127.0.0.1:0/",
            "http://127.0.0.1:99999/",
            "http://127.0.0.1:/",
            "http:///path",
            "file:///etc/passwd",
            "http://exa mple.com/",
        ] {
            assert_eq!(origin_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn startup_url_requires_matching_declared_origin() {
        assert_eq!(
            validate_startup_url("http://127.0.0.1:8765/", Some("http://127.0.0.1:8765"))
                .expect("matching declaration"),
            "http://127.0.0.1:8765"
        );
        // Trailing slash and default-port spellings of the
        // same origin still match.
        assert!(
            validate_startup_url("http://example.com/page", Some("http://example.com:80/")).is_ok()
        );
        // No declaration: fail closed, naming the origin the
        // operator must declare.
        let err = validate_startup_url("http://127.0.0.1:8765/", None).expect_err("no env");
        assert!(err.contains("AI_BROWSER_ALLOWED_ORIGIN"), "{err}");
        assert!(err.contains("http://127.0.0.1:8765"), "{err}");
        // Mismatched declaration never widens access.
        let err = validate_startup_url("http://127.0.0.1:8765/", Some("http://127.0.0.1:9999"))
            .expect_err("mismatch");
        assert!(err.contains("does not match"), "{err}");
        // A declaration carrying a path is not an origin.
        assert!(
            validate_startup_url("http://127.0.0.1:8765/", Some("http://127.0.0.1:8765/page"))
                .is_err()
        );
    }
    #[test]
    fn startup_errors_never_echo_url_or_declaration_secrets() {
        // Synthetic secrets must not survive into any error
        // text (shell logs metadata/reason kinds only).
        let secret = "hunter2secret";
        for err in [
            parse_startup_args(&args(&[&format!(
                "http://user:{secret}@127.0.0.1:8765/?token={secret}"
            )]))
            .expect_err("userinfo refused"),
            parse_startup_args(&args(&["--bogus", secret])).expect_err("unknown refused"),
            validate_startup_url(
                "http://127.0.0.1:8765/",
                Some(&format!("http://user:{secret}@127.0.0.1:8765")),
            )
            .expect_err("malformed declaration refused"),
            validate_startup_url(
                &format!("http://127.0.0.1:8765/?token={secret}"),
                Some("http://127.0.0.1:9999"),
            )
            .expect_err("mismatch refused"),
        ] {
            assert!(!err.contains(secret), "secret leaked: {err}");
            assert!(!err.contains("token="), "query leaked: {err}");
        }
    }
}
