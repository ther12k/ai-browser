//! Render one golden fixture and print the 3-gate report
//! plus the structural Chromium oracle scorecard
//! (ADR-0071), or run the oracle over every registered
//! fixture with `--oracle-all` (the CI gate).
//! Usage: agent_visual_verify [fixture] [--out png]
//!        [--compare png] [--scorecard-out json]
//!        agent_visual_verify --oracle-all
//!        [--scorecard-out json]
//! `--compare` additionally diffs the rendered frame
//! against another PNG file and prints the metadata-only
//! visual-diff report (PR5); it does not change the gate
//! verdict or exit code.
//! Exit 0 = all gates pass (or oracle explicitly SKIPPED
//! locally without AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1),
//! 1 = gate failure, 2 = usage/io.

use std::path::{Path, PathBuf};

use diff_harness::oracle::{oracle_required, run_oracle, OracleOutcome};

fn print_outcome(outcome: &OracleOutcome) {
    match outcome {
        OracleOutcome::Skipped { reason, .. } => {
            println!("chromium oracle: SKIPPED ({reason})");
        }
        OracleOutcome::Completed { summary } => {
            for card in &summary.fixtures {
                println!(
                    "oracle_scorecard: {}",
                    serde_json::to_string(card).expect("scorecard serializes")
                );
            }
        }
    }
    println!(
        "oracle_summary: {}",
        serde_json::to_string(outcome.summary()).expect("summary serializes")
    );
}

fn write_scorecard(path: &Path, outcome: &OracleOutcome) -> bool {
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("cannot create {}: {err}", parent.display());
            return false;
        }
    }
    let json = serde_json::to_string_pretty(outcome.summary()).expect("summary serializes");
    match std::fs::write(path, format!("{json}\n")) {
        Ok(()) => {
            println!("oracle scorecard artifact: {}", path.display());
            true
        }
        Err(err) => {
            eprintln!("cannot write {}: {err}", path.display());
            false
        }
    }
}

/// Run the oracle for `names` (`None` = all registered),
/// print scorecards, write the artifact. Returns the
/// oracle gate verdict.
fn oracle_gate(fixtures_dir: &Path, names: Option<&[&str]>, scorecard_out: &Path) -> bool {
    match run_oracle(fixtures_dir, names, oracle_required()) {
        Ok(outcome) => {
            print_outcome(&outcome);
            let written = write_scorecard(scorecard_out, &outcome);
            match &outcome {
                // Explicit local skip: not a pass claim,
                // and only reachable when not required
                // (required + missing is an Err below).
                OracleOutcome::Skipped { .. } => written,
                OracleOutcome::Completed { summary } => written && summary.passed(),
            }
        }
        Err(err) => {
            println!("chromium oracle: {err}");
            false
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut fixture = "centered_card".to_string();
    let mut out: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut oracle_all = false;
    let mut scorecard_out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                out = args.get(i).map(PathBuf::from);
            }
            "--compare" => {
                i += 1;
                compare = args.get(i).map(PathBuf::from);
            }
            "--scorecard-out" => {
                i += 1;
                scorecard_out = args.get(i).map(PathBuf::from);
            }
            "--oracle-all" => oracle_all = true,
            other if !other.starts_with("--") => fixture = other.to_string(),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixtures_dir = root.join("tests/golden/fixtures");
    let scorecard_out = scorecard_out.unwrap_or_else(|| root.join("target/oracle-scorecard.json"));

    if oracle_all {
        let passed = oracle_gate(&fixtures_dir, None, &scorecard_out);
        println!("verdict: {}", if passed { "PASS" } else { "FAIL" });
        std::process::exit(if passed { 0 } else { 1 });
    }

    let html_path = fixtures_dir.join(format!("{fixture}.html"));
    let baseline_path = root.join(format!("tests/golden/{fixture}.json"));
    let html = match std::fs::read_to_string(&html_path) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("cannot read {}: {err}", html_path.display());
            std::process::exit(2);
        }
    };
    let baseline: diff_harness::Baseline = match std::fs::read_to_string(&baseline_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
    {
        Some(b) => b,
        None => {
            eprintln!(
                "no readable baseline at {} (generate with UPDATE_GOLDEN=1 cargo test -p diff_harness)",
                baseline_path.display()
            );
            std::process::exit(2);
        }
    };
    let rendered =
        diff_harness::render_fixture(&html, baseline.viewport_width, baseline.viewport_height);
    if let Some(out_path) = &out {
        if let Err(err) = std::fs::write(out_path, &rendered.png) {
            eprintln!("cannot write {}: {err}", out_path.display());
            std::process::exit(2);
        }
        println!("png: {}", out_path.display());
    }
    let report = diff_harness::evaluate(&rendered, &baseline);
    println!("fixture: {fixture}");
    println!(
        "profile gate: {}",
        if report.profile_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "geometry gate: {:?} (worst drift {:.2}px, tolerance {}px)",
        report.geometry_verdict,
        report.worst_geometry_drift_px,
        diff_harness::GEOMETRY_TOLERANCE_PX
    );
    println!("raster gate: {:?}", report.raster_verdict);
    println!(
        "snapshot gate: {}",
        if report.snapshot_ok { "PASS" } else { "FAIL" }
    );
    println!("blank frame: {}", report.blank);
    for note in &report.notes {
        println!("note: {note}");
    }
    // Structural oracle for this fixture. An unregistered
    // fixture is reported with its exclusion reason and
    // fails when the oracle is required — it never passes
    // by omission.
    let oracle_ok = oracle_gate(&fixtures_dir, Some(&[fixture.as_str()]), &scorecard_out);
    if let Some(compare_path) = &compare {
        match std::fs::read(compare_path) {
            Ok(other_png) => match diff_harness::visual_diff_png(&rendered.png, &other_png) {
                Ok(diff) => {
                    println!("visual diff vs {}:", compare_path.display());
                    println!("  identical: {}", diff.identical);
                    println!(
                        "  differing pixels: {} / {} ({:.4}%)",
                        diff.differing_pixels,
                        diff.total_pixels,
                        diff.differing_ratio * 100.0
                    );
                    println!("  max channel delta: {}", diff.max_channel_delta);
                    println!("  diff bbox: {:?}", diff.diff_bbox);
                    println!("  sha256 rendered: {}", diff.sha256_a);
                    println!("  sha256 compared: {}", diff.sha256_b);
                }
                Err(err) => println!("visual diff vs {}: {err}", compare_path.display()),
            },
            Err(err) => {
                eprintln!("cannot read {}: {err}", compare_path.display());
                std::process::exit(2);
            }
        }
    }
    let passed = report.passed() && oracle_ok;
    println!("verdict: {}", if passed { "PASS" } else { "FAIL" });
    std::process::exit(if passed { 0 } else { 1 });
}
