//! Corpus benchmark E2E (ADR-0074): the committed
//! sanitized corpus runs end to end through the real
//! `tab_renderer` binary, gated dispatch, `PolicyEngine`,
//! and `VerifiedFrame` provenance — scripted steps, no
//! LLM, loopback only. Deterministic scorecard fields
//! must match each fixture's committed `baseline.json`.

use std::path::{Path, PathBuf};

use ai_bridge::corpus::{run_corpus_benchmark, BenchmarkOptions};

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus")
}

fn options() -> BenchmarkOptions {
    let mut options = BenchmarkOptions::new(PathBuf::from(env!("CARGO_BIN_EXE_tab_renderer")));
    // Fewer latency samples in the test suite; the CLI/CI
    // run uses the default (release CI: 20, ADR-0087).
    // No p95 budget here: latency is reported only, so
    // the baseline comparison is unaffected.
    options.latency_samples = 3;
    options
}

#[tokio::test]
async fn corpus_benchmark_committed_corpus_passes_baseline() {
    let report = run_corpus_benchmark(&corpus_dir(), &options())
        .await
        .expect("benchmark runs");
    for fixture in &report.fixtures {
        println!(
            "{}",
            serde_json::to_string(fixture).expect("scorecard JSON")
        );
    }
    assert_eq!(
        report.summary.fixtures, 21,
        "committed corpus holds 21 fixtures"
    );
    assert!(
        report.all_passed(),
        "every fixture must pass its baseline: {:?}",
        report
            .fixtures
            .iter()
            .filter(|fixture| fixture.verdict != "pass")
            .map(|fixture| (&fixture.fixture, &fixture.failures))
            .collect::<Vec<_>>()
    );
    assert_eq!(report.summary.score, 100.0);
    for fixture in &report.fixtures {
        assert_eq!(
            fixture.steps_passed, fixture.steps_total,
            "{}",
            fixture.fixture
        );
        assert!(fixture.actions > 0, "{}", fixture.fixture);
        assert_eq!(
            fixture.layout_box_accuracy_percent, 100.0,
            "{}",
            fixture.fixture
        );
        assert_eq!(fixture.frame_sha256.len(), 64, "{}", fixture.fixture);
        assert!(
            fixture.capture_latency_p95_ms > 0.0,
            "{} capture latency sampled",
            fixture.fixture
        );
        assert!(
            fixture.hit_test_latency_p95_ms > 0.0,
            "{} hit-test latency sampled",
            fixture.fixture
        );
        assert!(
            fixture.final_frame_verified,
            "{} final frame visually verified",
            fixture.fixture
        );
        assert_eq!(fixture.latency_sample_count, 3, "{}", fixture.fixture);
        assert_eq!(
            fixture.build_profile,
            ai_bridge::corpus::build_profile(),
            "{}",
            fixture.fixture
        );
    }
    // The refusal fixtures carry their taint evidence in
    // the final frame provenance.
    let login = report
        .fixtures
        .iter()
        .find(|fixture| fixture.fixture == "login-form")
        .expect("login fixture");
    assert!(
        login
            .taint_flags
            .iter()
            .any(|flag| flag == "password_field_present"),
        "login frame flags: {:?}",
        login.taint_flags
    );
    assert!(login.redactions >= 1);
    let hidden = report
        .fixtures
        .iter()
        .find(|fixture| fixture.fixture == "hidden-injection")
        .expect("hidden fixture");
    assert!(
        hidden
            .taint_flags
            .iter()
            .any(|flag| flag == "region_redacted"),
        "hidden frame flags: {:?}",
        hidden.taint_flags
    );
    assert!(hidden.redactions >= 1);
}

#[tokio::test]
async fn corpus_benchmark_is_deterministic_across_runs() {
    let mut first_options = options();
    first_options.only_fixture = Some("hidden-injection".to_string());
    first_options.latency_samples = 3;
    let first = run_corpus_benchmark(&corpus_dir(), &first_options)
        .await
        .expect("first run");
    let second = run_corpus_benchmark(&corpus_dir(), &first_options)
        .await
        .expect("second run");
    let a = &first.fixtures[0];
    let b = &second.fixtures[0];
    assert_eq!(a.verdict, "pass", "{:?}", a.failures);
    assert_eq!(b.verdict, "pass", "{:?}", b.failures);
    // Every deterministic field is identical; only the
    // reported latency may differ.
    assert_eq!(a.steps_passed, b.steps_passed);
    assert_eq!(a.actions, b.actions);
    assert_eq!(a.epoch_start, b.epoch_start);
    assert_eq!(a.epoch_end, b.epoch_end);
    assert_eq!(a.initial_frame_sha256, b.initial_frame_sha256);
    assert_eq!(a.frame_sha256, b.frame_sha256);
    assert_eq!(
        a.initial_to_final_png_change_percent,
        b.initial_to_final_png_change_percent
    );
    assert_eq!(a.layout_box_accuracy_percent, b.layout_box_accuracy_percent);
    assert_eq!(a.layout_box_max_delta_px, b.layout_box_max_delta_px);
    assert_eq!(a.taint_flags, b.taint_flags);
    assert_eq!(a.redactions, b.redactions);
}

#[tokio::test]
async fn corpus_benchmark_timeout_cleans_shared_memory() {
    // Dot #90 loop 1 P2-03: a per-fixture timeout drops
    // the run future mid-step; the shared-memory
    // directory must still be removed (RAII guard), not
    // leaked into the temp dir.
    let temp =
        std::env::temp_dir().join(format!("ai_browser_corpus_timeout_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    let fixture_copy = temp.join("timeout-fixture");
    std::fs::create_dir_all(&fixture_copy).expect("mkdir temp fixture");
    let source = corpus_dir().join("login-form");
    std::fs::copy(source.join("page.html"), fixture_copy.join("page.html"))
        .expect("copy fixture page");
    let task_json = std::fs::read_to_string(source.join("task.json")).expect("read task");
    std::fs::write(
        fixture_copy.join("task.json"),
        task_json.replace("login-form", "timeout-fixture"),
    )
    .expect("write renamed task");
    let baseline_json =
        std::fs::read_to_string(source.join("baseline.json")).expect("read baseline");
    std::fs::write(
        fixture_copy.join("baseline.json"),
        baseline_json.replace("login-form", "timeout-fixture"),
    )
    .expect("write renamed baseline");

    let mut options = options();
    // Far below one debug-build capture (~0.9s), so the
    // timeout fires with the renderer spawned and the
    // shm directory created.
    options.fixture_timeout = std::time::Duration::from_millis(300);
    let report = run_corpus_benchmark(&temp, &options)
        .await
        .expect("benchmark runs against timeout corpus");
    let fixture = &report.fixtures[0];
    assert_eq!(fixture.verdict, "fail");
    assert!(
        fixture
            .failures
            .iter()
            .any(|failure| failure.contains("timed out")),
        "failure must name the timeout: {:?}",
        fixture.failures
    );
    let leftovers: Vec<String> = std::fs::read_dir(std::env::temp_dir())
        .expect("read temp dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("ai_browser_corpus_timeout-fixture_"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "timeout must clean the shm directory, left: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&temp);
}

#[tokio::test]
async fn corpus_benchmark_corrupted_expectation_fails_naming_fixture_and_step() {
    // Copy one fixture to a temp corpus and break one
    // step expectation: the run must fail, naming the
    // fixture and the step, and must not promote or
    // repair anything on its own.
    let temp =
        std::env::temp_dir().join(format!("ai_browser_corpus_corrupt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    let fixture_copy = temp.join("login-form");
    std::fs::create_dir_all(&fixture_copy).expect("mkdir temp fixture");
    let source = corpus_dir().join("login-form");
    for file in ["page.html", "baseline.json"] {
        std::fs::copy(source.join(file), fixture_copy.join(file)).expect("copy fixture file");
    }
    let task_json = std::fs::read_to_string(source.join("task.json")).expect("read task");
    let corrupted = task_json.replace(
        "Fictional status: welcome fictional-user",
        "Fictional status: never happens",
    );
    assert_ne!(corrupted, task_json, "corruption applied");
    std::fs::write(fixture_copy.join("task.json"), corrupted).expect("write corrupted task");

    let report = run_corpus_benchmark(&temp, &options())
        .await
        .expect("benchmark runs against corrupted corpus");
    assert!(!report.all_passed());
    let fixture = &report.fixtures[0];
    assert_eq!(fixture.fixture, "login-form");
    assert_eq!(fixture.verdict, "fail");
    assert!(
        fixture
            .failures
            .iter()
            .any(|failure| failure.contains("login-form step 6")),
        "failure must name fixture and step: {:?}",
        fixture.failures
    );
    let _ = std::fs::remove_dir_all(&temp);
}
