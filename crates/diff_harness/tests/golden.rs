//! Golden fixtures + 3-gate differential (PR #73).
//! Baselines live in `tests/golden/<fixture>.json` at the
//! workspace root. Regenerate deliberately with
//! `UPDATE_GOLDEN=1 cargo test -p diff_harness` and review
//! the diff (geometry, snapshot, digests) before commit;
//! CI never auto-updates.

use std::path::PathBuf;

use diff_harness::{evaluate, render_fixture, Baseline, DiffVerdict};

const FIXTURES: &[(&str, &str, u32, u32)] = &[
    ("centered_card", "centered_card", 1280, 720),
    ("box_model", "box_model", 1280, 720),
    ("text_wrap", "text_wrap", 1280, 720),
    ("flex_row", "flex_row", 1280, 720),
    ("hidden_tainted", "hidden_tainted", 1280, 720),
    ("form_controls", "form_controls", 1280, 720),
    ("form_controls_states", "form_controls_states", 1280, 720),
    ("media_query", "media_query", 1280, 720),
    ("media_query_narrow", "media_query", 480, 720),
    ("example_equivalent", "example_equivalent", 1280, 720),
    ("flex_core", "flex_core", 1280, 720),
    ("inline_block", "inline_block", 1280, 720),
    ("box_sizing", "box_sizing", 1280, 720),
    ("inline_separator", "inline_separator", 1280, 720),
    ("positioning", "positioning", 1280, 720),
    ("stacking", "stacking", 1280, 720),
    ("occlusion", "occlusion", 1280, 720),
    ("overflow_clip", "overflow_clip", 1280, 720),
    ("scroll_container", "scroll_container", 1280, 720),
    ("box_sizing_minmax", "box_sizing_minmax", 1280, 720),
    ("box_sizing_percent", "box_sizing_percent", 1280, 720),
    ("box_sizing_flex_basis", "box_sizing_flex_basis", 1280, 720),
    ("text_kerning", "text_kerning", 1280, 720),
    ("text_multiline", "text_multiline", 1280, 720),
];

fn golden_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden")
}

fn load_fixture(name: &str) -> String {
    let path = golden_root().join(format!("fixtures/{name}.html"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read fixture {}: {err}", path.display()))
}

#[test]
fn golden_fixtures_pass_all_three_gates() {
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    for (baseline_name, fixture_name, width, height) in FIXTURES {
        let html = load_fixture(fixture_name);
        let rendered = render_fixture(&html, *width, *height);
        assert!(
            rendered.diagnostics.is_empty(),
            "{baseline_name}: fixture must parse with zero CSS diagnostics, got {:?}",
            rendered.diagnostics
        );
        assert!(
            !rendered.frame.is_blank(),
            "{baseline_name}: golden frame must not be blank"
        );
        let baseline_path = golden_root().join(format!("{baseline_name}.json"));
        if update {
            let baseline = rendered.baseline(baseline_name, *width, *height);
            let json = serde_json::to_string_pretty(&baseline).expect("serialize baseline");
            std::fs::write(&baseline_path, format!("{json}\n"))
                .unwrap_or_else(|err| panic!("write {}: {err}", baseline_path.display()));
            continue;
        }
        let raw = std::fs::read_to_string(&baseline_path).unwrap_or_else(|err| {
            panic!(
                "missing baseline {} ({err}); generate with UPDATE_GOLDEN=1 and review",
                baseline_path.display()
            )
        });
        let baseline: Baseline = serde_json::from_str(&raw).expect("baseline JSON parses");
        let report = evaluate(&rendered, &baseline);
        assert!(
            report.passed(),
            "{baseline_name}: gates failed: {:?}\nsnapshot actual:\n{}",
            report.notes,
            rendered.snapshot_text
        );
    }
}

#[test]
fn golden_hidden_tainted_secret_absent_from_snapshot_and_display_list() {
    let html = load_fixture("hidden_tainted");
    let rendered = render_fixture(&html, 1280, 720);
    assert!(rendered.snapshot_text.contains("Visible Summary"));
    let debug = format!("{:?}", rendered.display_list);
    for secret in [
        "SECRET display none injection",
        "SECRET camouflage injection",
        "SECRET aria injection",
    ] {
        assert!(
            !rendered.snapshot_text.contains(secret),
            "{secret} leaked into semantic snapshot"
        );
        assert!(
            !debug.contains(secret),
            "{secret} leaked into capture display list"
        );
    }
}

#[test]
fn diff_forced_drift_eight_px_fails_geometry_gate() {
    // Negative test: shifting the baseline 8px must fail.
    let html = load_fixture("centered_card");
    let rendered = render_fixture(&html, 1280, 720);
    let mut baseline = rendered.baseline("centered_card", 1280, 720);
    for entry in &mut baseline.geometry {
        entry.x += 8.0;
    }
    baseline.snapshot = rendered.snapshot_text.clone();
    let report = evaluate(&rendered, &baseline);
    assert_eq!(report.geometry_verdict, DiffVerdict::Regression);
    assert!(!report.passed(), "forced 8px drift must fail the harness");
}

#[test]
fn diff_within_tolerance_geometry_passes_complete_verdict() {
    // Dot P2: a 2px geometry-only shift (inside the 4px
    // tolerance, recorded as baseline drift) with shifted
    // snapshot bounds must pass the complete verdict; the
    // snapshot gate compares identity, not bounds text.
    let html = load_fixture("centered_card");
    let rendered = render_fixture(&html, 1280, 720);
    let mut baseline = rendered.baseline("centered_card", 1280, 720);
    for entry in &mut baseline.geometry {
        entry.x += 2.0;
    }
    baseline.geometry_drift_px = 2.0;
    baseline.snapshot = rendered
        .snapshot_text
        .lines()
        .map(|line| {
            let mut end = line.len();
            for _ in 0..2 {
                end = line[..end].rfind(' ').unwrap_or(0);
            }
            format!("{} 999.0,999.0 1.0x1.0", &line[..end])
        })
        .collect::<Vec<_>>()
        .join("\n");
    let report = evaluate(&rendered, &baseline);
    assert!(
        report.snapshot_ok,
        "identity must match: {:?}",
        report.notes
    );
    assert!(
        report.passed(),
        "within-tolerance must pass: {:?}",
        report.notes
    );
}

#[test]
fn diff_unexpected_improvement_fails_until_baseline_promoted() {
    // Baseline records an accepted 3px drift + inexact
    // raster; a run that suddenly matches exactly must fail
    // as UnexpectedImprovement, not silently pass.
    let html = load_fixture("centered_card");
    let rendered = render_fixture(&html, 1280, 720);
    let mut baseline = rendered.baseline("centered_card", 1280, 720);
    baseline.geometry_drift_px = 3.0;
    baseline.raster_exact = false;
    let report = evaluate(&rendered, &baseline);
    assert_eq!(report.geometry_verdict, DiffVerdict::UnexpectedImprovement);
    assert_eq!(report.raster_verdict, DiffVerdict::UnexpectedImprovement);
    assert!(!report.passed());
}

#[test]
fn diff_raster_regression_fails_raster_gate() {
    let html = load_fixture("centered_card");
    let rendered = render_fixture(&html, 1280, 720);
    let mut baseline = rendered.baseline("centered_card", 1280, 720);
    baseline.png_sha256 = "0".repeat(64);
    let report = evaluate(&rendered, &baseline);
    assert_eq!(report.raster_verdict, DiffVerdict::Regression);
    assert!(!report.passed());
}

#[test]
fn golden_occlusion_snapshot_shows_blocked_targets() {
    // PR4: the opaque overlay drops its button from the
    // snapshot entirely (taint), the transparent overlay
    // leaves its input visible but not actionable, and
    // the partially covered button stays actionable.
    let html = load_fixture("occlusion");
    let rendered = render_fixture(&html, 1280, 720);
    assert!(
        rendered.snapshot_text.contains("Pay invoice"),
        "visible button present:\n{}",
        rendered.snapshot_text
    );
    assert!(
        !rendered.snapshot_text.contains("Delete account"),
        "fully occluded button must not reach the snapshot:\n{}",
        rendered.snapshot_text
    );
    let input = rendered
        .snapshot
        .nodes
        .iter()
        .find(|n| n.name.as_untrusted_str().contains("Display name"))
        .expect("transparent-overlay input stays in snapshot");
    assert!(
        !input.actionable,
        "transparent overlay blocks the pointer: input must not be actionable"
    );
    let partial = rendered
        .snapshot
        .nodes
        .iter()
        .find(|n| n.name.as_untrusted_str().contains("Archive project"))
        .expect("partially covered button in snapshot");
    assert!(
        partial.actionable,
        "partially covered button keeps a visible click point"
    );
}
