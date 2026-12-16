//! Headed proof mode for issues #135 (H1) and #143 (H2).
//!
//! `browser_shell --headed-proof --url http://127.0.0.1:<port>/ \
//!     --evidence-log <path.jsonl>`
//!
//! This is deliberately narrower than normal headed browsing:
//! the operator explicitly names one loopback HTTP fixture, the
//! shell derives the renderer origin allow-list from that URL,
//! navigates without a model/subagent, leaves human viewport
//! input enabled in the Idle panel phase, and appends sanitized
//! JSONL evidence events. It does not capture screenshots: an
//! OS-level screenshot must come from outside the process, or
//! it would only be an offscreen/internal dump. The companion
//! `scripts/headed_proof.py` harness owns fixture serving,
//! screenshots, operator checkpoints, repeat runs, and the
//! evidence manifest.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadedProofArgs {
    pub url: String,
    pub evidence_log: PathBuf,
}

impl HeadedProofArgs {
    pub fn operator_origin(&self) -> String {
        // `parse_headed_proof_args` has already proven this is a
        // loopback HTTP URL with an explicit port and no
        // userinfo/query/fragment.
        let authority = self
            .url
            .strip_prefix("http://")
            .expect("validated headed proof URL")
            .split('/')
            .next()
            .expect("validated headed proof authority");
        format!("http://{authority}")
    }
}

pub fn parse_headed_proof_args(
    args: &[String],
) -> Result<Option<HeadedProofArgs>, String> {
    if !args.iter().any(|arg| arg == "--headed-proof") {
        return Ok(None);
    }

    let mut url = None;
    let mut evidence_log = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--headed-proof" => {}
            "--url" => {
                i += 1;
                if url.is_some() {
                    return Err("--url may be given only once".to_string());
                }
                url = Some(args.get(i).ok_or("--url needs a value")?.clone());
            }
            "--evidence-log" => {
                i += 1;
                if evidence_log.is_some() {
                    return Err("--evidence-log may be given only once".to_string());
                }
                evidence_log = Some(PathBuf::from(
                    args.get(i).ok_or("--evidence-log needs a value")?,
                ));
            }
            other => return Err(format!("unknown headed proof argument: {other}")),
        }
        i += 1;
    }

    let url = url.ok_or("--headed-proof requires --url")?;
    validate_loopback_http_url(&url)?;
    let evidence_log = evidence_log.ok_or("--headed-proof requires --evidence-log")?;
    if evidence_log.as_os_str().is_empty() {
        return Err("--evidence-log must not be empty".to_string());
    }

    Ok(Some(HeadedProofArgs { url, evidence_log }))
}

fn validate_loopback_http_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("--headed-proof --url must be loopback http://")?;
    if rest.contains('?') || rest.contains('#') {
        return Err("--headed-proof --url must not contain a query or fragment".to_string());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err("--headed-proof --url must not contain userinfo".to_string());
    }

    let (host, port) = if let Some(rest) = authority.strip_prefix("[::1]:") {
        ("[::1]", rest)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, port)
    } else {
        return Err("--headed-proof --url must include an explicit port".to_string());
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return Err("--headed-proof --url host must be loopback".to_string());
    }
    let port: u16 = port
        .parse()
        .map_err(|_| "--headed-proof --url port must be in 1..=65535".to_string())?;
    if port == 0 {
        return Err("--headed-proof --url port must be in 1..=65535".to_string());
    }
    Ok(())
}

/// Append-only JSONL evidence writer. The file is created with
/// `create_new`: stale evidence from an earlier run must never
/// be mistaken for the current proof.
#[derive(Clone)]
pub struct HeadedProofLogger {
    inner: Arc<Mutex<File>>,
    started: Instant,
}

impl HeadedProofLogger {
    pub fn create(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|err| {
                    format!("create evidence log directory {}: {err}", parent.display())
                })?;
            }
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|err| format!("create evidence log {}: {err}", path.display()))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(file)),
            started: Instant::now(),
        })
    }

    pub fn event(&self, event: &str, fields: serde_json::Value) {
        let mut record = serde_json::json!({
            "elapsed_ms": self.started.elapsed().as_millis() as u64,
            "event": event,
        });
        if let (Some(record), Some(fields)) = (record.as_object_mut(), fields.as_object()) {
            for (key, value) in fields {
                record.insert(key.clone(), value.clone());
            }
        }
        let line = record.to_string();
        match self.inner.lock() {
            Ok(mut file) => {
                if let Err(err) = writeln!(file, "{line}").and_then(|()| file.flush()) {
                    tracing::error!("headed proof evidence write failed: {err}");
                }
            }
            Err(_) => tracing::error!("headed proof evidence lock poisoned"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn headed_proof_args_parse_loopback_fixture() {
        let parsed = parse_headed_proof_args(&args(&[
            "--headed-proof",
            "--url",
            "http://127.0.0.1:43123/",
            "--evidence-log",
            "target/headed-proof/run-1/shell.jsonl",
        ]))
        .expect("parse")
        .expect("headed proof");
        assert_eq!(parsed.operator_origin(), "http://127.0.0.1:43123");
    }

    #[test]
    fn headed_proof_args_absent_flag_means_normal_shell() {
        assert_eq!(parse_headed_proof_args(&args(&[])).expect("parse"), None);
    }

    #[test]
    fn headed_proof_args_reject_non_loopback_and_secret_bearing_urls() {
        for url in [
            "https://127.0.0.1:43123/",
            "http://example.com:43123/",
            "http://user:pass@127.0.0.1:43123/",
            "http://127.0.0.1:43123/?token=secret",
            "http://127.0.0.1/",
            "http://127.0.0.1:0/",
        ] {
            let err = parse_headed_proof_args(&args(&[
                "--headed-proof",
                "--url",
                url,
                "--evidence-log",
                "shell.jsonl",
            ]))
            .expect_err("unsafe headed proof URL rejected");
            assert!(err.contains("--headed-proof"), "{url}: {err}");
        }
    }

    #[test]
    fn headed_proof_logger_refuses_stale_evidence_file() {
        let dir = std::env::temp_dir().join(format!(
            "ai_browser_headed_proof_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("shell.jsonl");
        let logger = HeadedProofLogger::create(&path).expect("create logger");
        logger.event("proof_started", serde_json::json!({"synthetic": true}));
        drop(logger);

        let err = match HeadedProofLogger::create(&path) {
            Ok(_) => panic!("stale evidence file must be refused"),
            Err(err) => err,
        };
        assert!(err.contains("create evidence log"), "{err}");
        let text = std::fs::read_to_string(&path).expect("read evidence");
        assert!(text.contains("\"event\":\"proof_started\""), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
