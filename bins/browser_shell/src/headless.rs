//! Headless capture CLI (PR #73):
//! `browser_shell --headless --url <url> --viewport 1280x720 --out shot.png`
//!
//! Runs the same two-process pipeline as the headed shell
//! (GatedTabClient -> tab_renderer) without winit/GPU, then
//! writes a deterministic metadata-free PNG. The CLI
//! operator is the human principal: the explicitly named
//! origin is allow-listed for this one navigation; capture
//! itself stays policy-gated (epoch + viewport caps +
//! action budget) and taint-gated in the renderer.
//!
//! `file://` is rejected unless `--allow-file-fixture` is
//! given; even then the renderer never fetches `file://` —
//! the shell serves the fixture over loopback HTTP.
//!
//! Benchmark mode (ADR-0074):
//! `browser_shell --headless --benchmark --corpus tests/corpus`
//! runs the sanitized offline corpus through the same
//! gated pipeline with scripted steps (no LLM), prints a
//! JSON scorecard line per fixture plus a summary, and
//! exits non-zero when any fixture fails its committed
//! baseline. `--promote-baseline` is the explicit
//! operator flag that rewrites baselines; CI never
//! passes it.

use std::path::PathBuf;
use std::time::Duration;

use ai_bridge::dispatch::ModalPrompt;
use ai_bridge::policy::{PolicyEngine, SessionPolicy};
use ai_bridge::subagent::SubagentTabHandle;
use ai_bridge::tab_client::GatedTabClient;
use ipc_proto::types::TabId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub struct HeadlessArgs {
    pub url: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub scale: f32,
    pub out: PathBuf,
    pub allow_file_fixture: bool,
}

pub fn parse_headless_args(args: &[String]) -> Result<Option<HeadlessArgs>, String> {
    if !args.iter().any(|a| a == "--headless") {
        return Ok(None);
    }
    let mut url = None;
    let mut viewport = (1280u32, 720u32);
    let mut scale = 1.0f32;
    let mut out = None;
    let mut allow_file_fixture = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => {}
            "--allow-file-fixture" => allow_file_fixture = true,
            "--url" => {
                i += 1;
                url = Some(args.get(i).ok_or("--url needs a value")?.clone());
            }
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(args.get(i).ok_or("--out needs a value")?));
            }
            "--viewport" => {
                i += 1;
                let raw = args.get(i).ok_or("--viewport needs a value")?;
                let (w, h) = raw
                    .split_once('x')
                    .ok_or_else(|| format!("--viewport must be WxH, got {raw}"))?;
                viewport = (
                    w.parse().map_err(|_| format!("bad viewport width {w}"))?,
                    h.parse().map_err(|_| format!("bad viewport height {h}"))?,
                );
                if viewport.0 == 0 || viewport.1 == 0 || viewport.0 > 4096 || viewport.1 > 4096 {
                    return Err(format!("--viewport {raw} outside 1..=4096 per side"));
                }
            }
            "--scale" => {
                i += 1;
                let raw = args.get(i).ok_or("--scale needs a value")?;
                scale = raw.parse().map_err(|_| format!("bad --scale {raw}"))?;
                if !scale.is_finite() || !(0.25..=4.0).contains(&scale) {
                    return Err(format!("--scale {raw} outside 0.25..=4.0"));
                }
            }
            other => return Err(format!("unknown headless argument: {other}")),
        }
        i += 1;
    }
    Ok(Some(HeadlessArgs {
        url: url.ok_or("--headless requires --url")?,
        viewport_width: viewport.0,
        viewport_height: viewport.1,
        scale,
        out: out.ok_or("--headless requires --out")?,
        allow_file_fixture,
    }))
}

#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkArgs {
    pub corpus_dir: PathBuf,
    pub promote_baseline: bool,
    pub only_fixture: Option<String>,
    pub latency_samples: usize,
    /// Optional per-fixture p95 budgets in milliseconds
    /// (ADR-0087); unset means latency is reported only.
    pub capture_p95_budget_ms: Option<f64>,
    pub hit_test_p95_budget_ms: Option<f64>,
}

/// Which headless command the CLI asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum HeadlessCommand {
    Capture(HeadlessArgs),
    Benchmark(BenchmarkArgs),
}

pub fn parse_headless_command(args: &[String]) -> Result<Option<HeadlessCommand>, String> {
    if args.iter().any(|a| a == "--benchmark") {
        return parse_benchmark_args(args).map(|parsed| parsed.map(HeadlessCommand::Benchmark));
    }
    parse_headless_args(args).map(|parsed| parsed.map(HeadlessCommand::Capture))
}

pub fn parse_benchmark_args(args: &[String]) -> Result<Option<BenchmarkArgs>, String> {
    if !args.iter().any(|a| a == "--benchmark") {
        return Ok(None);
    }
    if !args.iter().any(|a| a == "--headless") {
        return Err("--benchmark requires --headless".to_string());
    }
    let mut corpus_dir = None;
    let mut promote_baseline = false;
    let mut only_fixture = None;
    let mut latency_samples = ai_bridge::corpus::DEFAULT_LATENCY_SAMPLES;
    let mut capture_p95_budget_ms = None;
    let mut hit_test_p95_budget_ms = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" | "--benchmark" => {}
            "--promote-baseline" => promote_baseline = true,
            "--corpus" => {
                i += 1;
                corpus_dir = Some(PathBuf::from(args.get(i).ok_or("--corpus needs a value")?));
            }
            "--fixture" => {
                i += 1;
                only_fixture = Some(args.get(i).ok_or("--fixture needs a value")?.clone());
            }
            "--latency-samples" => {
                i += 1;
                let raw = args.get(i).ok_or("--latency-samples needs a value")?;
                latency_samples = raw
                    .parse()
                    .map_err(|_| format!("bad --latency-samples {raw}"))?;
                if latency_samples > ai_bridge::corpus::MAX_LATENCY_SAMPLES {
                    return Err(format!(
                        "--latency-samples {raw} exceeds the {} cap",
                        ai_bridge::corpus::MAX_LATENCY_SAMPLES
                    ));
                }
            }
            "--capture-p95-budget-ms" | "--hit-test-p95-budget-ms" => {
                let flag = args[i].clone();
                i += 1;
                let raw = args.get(i).ok_or_else(|| format!("{flag} needs a value"))?;
                let budget: f64 = raw.parse().map_err(|_| format!("bad {flag} {raw}"))?;
                if !budget.is_finite()
                    || budget <= 0.0
                    || budget > ai_bridge::corpus::MAX_P95_BUDGET_MS
                {
                    return Err(format!(
                        "{flag} {raw} must be finite and within (0, {}]",
                        ai_bridge::corpus::MAX_P95_BUDGET_MS
                    ));
                }
                if flag == "--capture-p95-budget-ms" {
                    capture_p95_budget_ms = Some(budget);
                } else {
                    hit_test_p95_budget_ms = Some(budget);
                }
            }
            other => return Err(format!("unknown benchmark argument: {other}")),
        }
        i += 1;
    }
    Ok(Some(BenchmarkArgs {
        corpus_dir: corpus_dir.ok_or("--benchmark requires --corpus <dir>")?,
        promote_baseline,
        only_fixture,
        latency_samples,
        capture_p95_budget_ms,
        hit_test_p95_budget_ms,
    }))
}

fn locate_tab_renderer() -> Result<PathBuf, String> {
    let renderer_exe = std::env::var_os("AI_BROWSER_TAB_RENDERER")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("tab_renderer")))
        })
        .ok_or("cannot locate tab_renderer binary")?;
    if !renderer_exe.exists() {
        return Err(format!(
            "tab_renderer binary not found at {} (build it first: cargo build -p tab_renderer)",
            renderer_exe.display()
        ));
    }
    Ok(renderer_exe)
}

/// Run the corpus benchmark and print the scorecard:
/// one JSON line per fixture, then the summary line.
/// Returns `Err` naming the failed fixtures when any
/// verdict is not `pass`, after printing, so CI logs
/// always carry the numbers.
pub async fn run_benchmark(args: BenchmarkArgs) -> Result<String, String> {
    let mut options = ai_bridge::corpus::BenchmarkOptions::new(locate_tab_renderer()?);
    options.promote_baseline = args.promote_baseline;
    options.only_fixture = args.only_fixture;
    options.latency_samples = args.latency_samples;
    options.capture_p95_budget_ms = args.capture_p95_budget_ms;
    options.hit_test_p95_budget_ms = args.hit_test_p95_budget_ms;
    let report = ai_bridge::corpus::run_corpus_benchmark(&args.corpus_dir, &options).await?;
    for fixture in &report.fixtures {
        println!(
            "{}",
            serde_json::to_string(fixture).map_err(|err| format!("scorecard JSON: {err}"))?
        );
    }
    println!("{}", serde_json::json!({ "summary": report.summary }));
    if report.all_passed() {
        Ok(format!(
            "corpus benchmark passed: {}/{} fixtures, score {}",
            report.summary.passed, report.summary.fixtures, report.summary.score
        ))
    } else {
        let failed: Vec<&str> = report
            .fixtures
            .iter()
            .filter(|fixture| fixture.verdict != "pass")
            .map(|fixture| fixture.fixture.as_str())
            .collect();
        Err(format!(
            "corpus benchmark failed fixtures: {}",
            failed.join(", ")
        ))
    }
}

/// Serve one local fixture file over loopback HTTP so the
/// renderer only ever fetches http://. Returns the URL.
async fn serve_file_fixture(path: &str) -> Result<String, String> {
    let html = std::fs::read(path).map_err(|err| format!("cannot read fixture {path}: {err}"))?;
    if html.len() > 8 * 1024 * 1024 {
        return Err("fixture file exceeds 8 MiB cap".to_string());
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| format!("bind fixture server: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("fixture server addr: {err}"))?
        .port();
    tokio::spawn(async move {
        // Serve until the process exits; the renderer may
        // fetch the page (and only the page) more than once.
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    html.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&html).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Ok(format!("http://127.0.0.1:{port}/"))
}

pub async fn run_headless(args: HeadlessArgs) -> Result<String, String> {
    let url = if let Some(path) = args.url.strip_prefix("file://") {
        if !args.allow_file_fixture {
            return Err(
                "file:// URLs require --allow-file-fixture (renderer never fetches file://)"
                    .to_string(),
            );
        }
        serve_file_fixture(path).await?
    } else if args.url.starts_with("http://") || args.url.starts_with("https://") {
        args.url.clone()
    } else {
        return Err(format!(
            "unsupported --url scheme (http/https only): {}",
            args.url
        ));
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| format!("bind IPC listener: {err}"))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("IPC listener addr: {err}"))?;
    let renderer_exe = locate_tab_renderer()?;
    let shm_dir = std::env::temp_dir().join(format!("ai_browser_headless_{}", std::process::id()));
    std::fs::create_dir_all(&shm_dir).map_err(|err| format!("create shm dir: {err}"))?;
    // Synthetic profile (partial hardening): renderer fetch is restricted to the
    // operator-named origin; no unrestricted fallback.
    let operator_origin = ipc_proto::types::FrameOrigin::of_url(&url)
        .as_serialized()
        .map(str::to_string)
        .ok_or_else(|| format!("cannot derive operator origin from {url}"))?;
    let mut command = tokio::process::Command::new(&renderer_exe);
    ai_bridge::sandbox::configure_renderer_command(
        &mut command,
        &addr.to_string(),
        1,
        &shm_dir,
        Some(&operator_origin),
        None,
    );
    let mut child = command
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("spawn tab_renderer: {err}"))?;
    let (stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .map_err(|_| "tab_renderer connect timed out".to_string())?
        .map_err(|err| format!("IPC accept: {err}"))?;

    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    // Headless has no human at a modal: deny confirmations
    // rather than hang. The operator-named origin is
    // allow-listed below so the requested navigation does
    // not need one.
    tokio::spawn(async move {
        while let Some(prompt) = modal_rx.recv().await {
            let _ = prompt.responder.send(false);
        }
    });
    // Headless modal responses keep the default non-human Harness attribution.
    let client = GatedTabClient::new(stream, TabId(1), modal_tx, None).with_shm_dir(shm_dir);

    let mut session = SessionPolicy::default();
    // ADR-0077: same canonical origin normalization as
    // renderer provenance / policy, so an operator URL
    // spelled with default port, uppercase host, or
    // userinfo allow-lists the origin policy will
    // actually compare against.
    if let Some(origin) = ipc_proto::types::FrameOrigin::of_url(&url).as_serialized() {
        session.allowed_origins.insert(origin.to_string());
    }
    let mut policy = PolicyEngine::new(session);

    let result = async {
        client.navigate(&mut policy, &url).await?;
        // Page request queued by an inline
        // script during load (ADR-0091) pumps through
        // policy before the capture; cross-document or
        // confirmation-required requests drop silently
        // (headless denies modals anyway).
        let _ = client.pump_page_history_traversals(&mut policy).await?;
        let snap = client.snapshot(false).await?;
        let frame = client
            .capture_frame_png(
                &mut policy,
                snap.epochs(),
                args.viewport_width,
                args.viewport_height,
                args.scale,
            )
            .await?;
        std::fs::write(&args.out, &frame.capture.png)
            .map_err(|err| format!("write {}: {err}", args.out.display()))?;
        // Provenance summary for the operator: flag names
        // + region count only, same LLM-safe form.
        Ok::<String, String>(format!(
            "wrote {} ({}x{}, epoch {}, sha256 {}, taint_flags {:?}, redacted_regions {})",
            args.out.display(),
            frame.capture.width,
            frame.capture.height,
            frame.capture.epoch.0,
            frame.capture.sha256,
            frame.provenance.taint_flags.names(),
            frame.provenance.redacted_regions.len()
        ))
    }
    .await;

    let _ = client.shutdown().await;
    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(_) => {}
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn headless_args_parse_full_cli() {
        let parsed = parse_headless_args(&args(&[
            "--headless",
            "--url",
            "https://example.test/",
            "--viewport",
            "800x600",
            "--out",
            "shot.png",
        ]))
        .expect("parse")
        .expect("headless");
        assert_eq!(parsed.viewport_width, 800);
        assert_eq!(parsed.viewport_height, 600);
        assert!(!parsed.allow_file_fixture);
    }

    #[test]
    fn headless_args_absent_flag_means_headed() {
        assert_eq!(parse_headless_args(&args(&[])).expect("parse"), None);
    }

    #[test]
    fn headless_args_reject_oversized_viewport() {
        let err = parse_headless_args(&args(&[
            "--headless",
            "--url",
            "https://example.test/",
            "--viewport",
            "100000x100000",
            "--out",
            "shot.png",
        ]))
        .expect_err("oversized viewport rejected");
        assert!(err.contains("4096"), "{err}");
    }

    #[test]
    fn benchmark_args_parse_and_require_headless_corpus() {
        let parsed = parse_benchmark_args(&args(&[
            "--headless",
            "--benchmark",
            "--corpus",
            "tests/corpus",
            "--fixture",
            "login-form",
        ]))
        .expect("parse")
        .expect("benchmark");
        assert_eq!(parsed.corpus_dir, PathBuf::from("tests/corpus"));
        assert_eq!(parsed.only_fixture.as_deref(), Some("login-form"));
        assert!(!parsed.promote_baseline);
        assert_eq!(parsed.capture_p95_budget_ms, None);
        assert_eq!(parsed.hit_test_p95_budget_ms, None);

        let budgeted = parse_benchmark_args(&args(&[
            "--headless",
            "--benchmark",
            "--corpus",
            "tests/corpus",
            "--capture-p95-budget-ms",
            "400",
            "--hit-test-p95-budget-ms",
            "25",
        ]))
        .expect("parse")
        .expect("benchmark");
        assert_eq!(budgeted.capture_p95_budget_ms, Some(400.0));
        assert_eq!(budgeted.hit_test_p95_budget_ms, Some(25.0));
        for bad in ["0", "-1", "NaN", "inf", "60001", "soon"] {
            let err = parse_benchmark_args(&args(&[
                "--headless",
                "--benchmark",
                "--corpus",
                "tests/corpus",
                "--hit-test-p95-budget-ms",
                bad,
            ]))
            .expect_err("invalid p95 budget rejected");
            assert!(err.contains("--hit-test-p95-budget-ms"), "{err}");
        }

        let err = parse_benchmark_args(&args(&["--benchmark", "--corpus", "tests/corpus"]))
            .expect_err("benchmark without headless rejected");
        assert!(err.contains("--headless"), "{err}");
        let err = parse_benchmark_args(&args(&["--headless", "--benchmark"]))
            .expect_err("benchmark without corpus rejected");
        assert!(err.contains("--corpus"), "{err}");
        let err = parse_benchmark_args(&args(&[
            "--headless",
            "--benchmark",
            "--corpus",
            "tests/corpus",
            "--latency-samples",
            "100000",
        ]))
        .expect_err("oversized latency samples rejected");
        assert!(err.contains("cap"), "{err}");
    }
}
