//! Render one golden fixture and print the 3-gate report
//! plus the structural Chromium oracle scorecard
//! (ADR-0071), or run the oracle over every registered
//! fixture with `--oracle-all` (the CI gate).
//! Usage: agent_visual_verify [fixture] [--out png]
//!        [--compare png] [--scorecard-out json]
//!        agent_visual_verify --oracle-all
//!        [--scorecard-out json]
//!        agent_visual_verify --reliability-runs N
//!        (repeat oracle, classified, no retry; ADR-0119)
//! `--compare` additionally diffs the rendered frame
//! against another PNG file and prints the metadata-only
//! visual-diff report (PR5); it does not change the gate
//! verdict or exit code.
//! Exit 0 = all gates pass including a completed oracle
//! pass. A locally SKIPPED oracle (no Chromium, not
//! required) is verdict SKIPPED with exit 3 — never a
//! final PASS (Dot P3, PR #87 fix loop).
//! 1 = gate failure, 2 = usage/io, 3 = oracle skipped.

use std::path::{Path, PathBuf};

use diff_harness::oracle::{oracle_required, run_oracle, OracleOutcome};
use diff_harness::reliability::run_reliability;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateVerdict {
    Pass,
    Fail,
    Skipped,
}

impl GateVerdict {
    fn label(self) -> &'static str {
        match self {
            GateVerdict::Pass => "PASS",
            GateVerdict::Fail => "FAIL",
            GateVerdict::Skipped => "SKIPPED",
        }
    }
    fn exit_code(self) -> i32 {
        match self {
            GateVerdict::Pass => 0,
            GateVerdict::Fail => 1,
            GateVerdict::Skipped => 3,
        }
    }
}

/// Final verdict: SKIPPED oracle can never become PASS,
/// even when every other gate passes.
fn final_verdict(other_gates_pass: bool, oracle: GateVerdict) -> GateVerdict {
    if !other_gates_pass || oracle == GateVerdict::Fail {
        GateVerdict::Fail
    } else if oracle == GateVerdict::Skipped {
        GateVerdict::Skipped
    } else {
        GateVerdict::Pass
    }
}

/// Run the oracle for `names` (`None` = all registered),
/// print scorecards, write the artifact. Returns the
/// oracle gate verdict.
fn oracle_gate(fixtures_dir: &Path, names: Option<&[&str]>, scorecard_out: &Path) -> GateVerdict {
    match run_oracle(fixtures_dir, names, oracle_required()) {
        Ok(outcome) => {
            print_outcome(&outcome);
            let written = write_scorecard(scorecard_out, &outcome);
            match &outcome {
                // Explicit local skip: verdict SKIPPED,
                // never PASS, and only reachable when not
                // required (required + missing is Err).
                OracleOutcome::Skipped { .. } => {
                    if written {
                        GateVerdict::Skipped
                    } else {
                        GateVerdict::Fail
                    }
                }
                OracleOutcome::Completed { summary } => {
                    if written && summary.passed() {
                        GateVerdict::Pass
                    } else {
                        GateVerdict::Fail
                    }
                }
            }
        }
        Err(err) => {
            println!("chromium oracle: {err}");
            GateVerdict::Fail
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut fixture = "centered_card".to_string();
    let mut out: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
    let mut oracle_all = false;
    let mut reliability_runs: Option<usize> = None;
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
            "--reliability-runs" => {
                i += 1;
                reliability_runs = args
                    .get(i)
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| (1..=100).contains(n));
                if reliability_runs.is_none() {
                    eprintln!("--reliability-runs needs an integer in 1..=100");
                    std::process::exit(2);
                }
            }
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

    if let Some(runs) = reliability_runs {
        // Reliability harness (ADR-0119, #155): repeat the
        // full oracle exactly `runs` times, no hidden
        // retry, failures classified, sanitized artifact.
        let report = run_reliability(runs, || run_oracle(&fixtures_dir, None, oracle_required()));
        println!(
            "reliability_report: {}",
            serde_json::to_string(&report).expect("report serializes")
        );
        let artifact = scorecard_out.with_file_name("reliability-report.json");
        let written = std::fs::create_dir_all(artifact.parent().unwrap_or(&root))
            .and_then(|()| {
                std::fs::write(
                    &artifact,
                    format!(
                        "{}\n",
                        serde_json::to_string_pretty(&report).expect("report serializes")
                    ),
                )
            })
            .is_ok();
        if written {
            println!("reliability artifact: {}", artifact.display());
        }
        let verdict = if !written {
            GateVerdict::Fail
        } else if report.passed() {
            GateVerdict::Pass
        } else if report.verdict == "skipped" {
            GateVerdict::Skipped
        } else {
            GateVerdict::Fail
        };
        println!("verdict: {}", verdict.label());
        std::process::exit(verdict.exit_code());
    }

    if oracle_all {
        let verdict = oracle_gate(&fixtures_dir, None, &scorecard_out);
        println!("verdict: {}", verdict.label());
        std::process::exit(verdict.exit_code());
    }

    // Resolve source + viewport from shared case metadata
    // (#81): `media_query_narrow` renders `media_query.html`
    // at 480×720, not a nonexistent same-named file.
    let Some(case) = diff_harness::golden_case_by_name(&fixture) else {
        eprintln!("unknown golden fixture: {fixture}");
        std::process::exit(2);
    };
    let html_path = fixtures_dir.join(format!("{}.html", case.source));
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
    if (baseline.viewport_width, baseline.viewport_height)
        != (case.viewport_width, case.viewport_height)
    {
        eprintln!(
            "baseline viewport {}x{} does not match case {}x{}",
            baseline.viewport_width,
            baseline.viewport_height,
            case.viewport_width,
            case.viewport_height
        );
        std::process::exit(2);
    }
    let rendered = diff_harness::render_fixture(&html, case.viewport_width, case.viewport_height);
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
    // An explicitly excluded case (#81 narrow viewport
    // below Chromium's minimum) is SKIPPED with its
    // reason, never PASS and never a silent omission.
    let oracle_ok = match diff_harness::oracle::oracle_excluded_outcome(&fixture) {
        Some(outcome) => {
            print_outcome(&outcome);
            let written = write_scorecard(&scorecard_out, &outcome);
            if oracle_required() {
                // Required + excluded fails closed: an
                // excluded case can never satisfy a
                // required oracle gate.
                println!("chromium oracle: required but fixture is excluded");
                GateVerdict::Fail
            } else if written {
                GateVerdict::Skipped
            } else {
                GateVerdict::Fail
            }
        }
        None => oracle_gate(&fixtures_dir, Some(&[fixture.as_str()]), &scorecard_out),
    };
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
    let verdict = final_verdict(report.passed(), oracle_ok);
    println!("verdict: {}", verdict.label());
    std::process::exit(verdict.exit_code());
}

#[cfg(test)]
mod tests {
    use super::{final_verdict, GateVerdict};

    #[test]
    fn skipped_oracle_never_becomes_final_pass() {
        assert_eq!(
            final_verdict(true, GateVerdict::Skipped),
            GateVerdict::Skipped
        );
        assert_eq!(GateVerdict::Skipped.label(), "SKIPPED");
        assert_ne!(GateVerdict::Skipped.exit_code(), 0);
        assert_eq!(final_verdict(true, GateVerdict::Pass), GateVerdict::Pass);
        assert_eq!(final_verdict(false, GateVerdict::Pass), GateVerdict::Fail);
        assert_eq!(final_verdict(true, GateVerdict::Fail), GateVerdict::Fail);
        assert_eq!(
            final_verdict(false, GateVerdict::Skipped),
            GateVerdict::Fail
        );
    }
}
