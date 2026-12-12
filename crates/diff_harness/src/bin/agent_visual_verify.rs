//! Render one golden fixture and print the 3-gate report.
//! Usage: agent_visual_verify [fixture] [--out png] [--compare png]
//! `--compare` additionally diffs the rendered frame
//! against another PNG file and prints the metadata-only
//! visual-diff report (PR5); it does not change the gate
//! verdict or exit code.
//! Exit 0 = all gates pass, 1 = gate failure, 2 = usage/io.

use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut fixture = "centered_card".to_string();
    let mut out: Option<PathBuf> = None;
    let mut compare: Option<PathBuf> = None;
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
            other if !other.starts_with("--") => fixture = other.to_string(),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let html_path = root.join(format!("tests/golden/fixtures/{fixture}.html"));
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
    let oracle_required =
        std::env::var_os("AI_BROWSER_REQUIRE_CHROMIUM_ORACLE").is_some_and(|v| v == "1");
    let oracle_ok = match diff_harness::chromium_oracle(&html_path) {
        None => {
            println!("chromium oracle: skipped (no chromium binary)");
            !oracle_required
        }
        Some(Ok(bytes)) => {
            println!("chromium oracle: screenshot {bytes} bytes");
            true
        }
        Some(Err(err)) => {
            println!("chromium oracle: {err}");
            !oracle_required
        }
    };
    if oracle_required && !oracle_ok {
        println!("chromium oracle: REQUIRED but unavailable/failed");
    }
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
