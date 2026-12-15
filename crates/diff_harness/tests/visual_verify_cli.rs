//! CLI smoke (#81): the narrow media-query case resolves
//! its shared source fixture and renders at 480×720.
//! The case is oracle-excluded (below Chromium's minimum
//! window): optional mode is SKIPPED exit 3 with a
//! current skip scorecard; required mode fails closed.

use std::process::Command;

fn run_narrow(dir: &std::path::Path, required: bool) -> (std::process::Output, String) {
    let png = dir.join("narrow.png");
    let scorecard = dir.join("scorecard.json");
    // Pre-seed a stale scorecard: the run must overwrite
    // it with a current skip artifact.
    std::fs::write(&scorecard, "{\"stale\":true}").expect("seed stale scorecard");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent_visual_verify"));
    cmd.args(["media_query_narrow", "--out"])
        .arg(&png)
        .arg("--scorecard-out")
        .arg(&scorecard);
    if required {
        cmd.env("AI_BROWSER_REQUIRE_CHROMIUM_ORACLE", "1");
    } else {
        cmd.env_remove("AI_BROWSER_REQUIRE_CHROMIUM_ORACLE");
    }
    let output = cmd.output().expect("run agent_visual_verify");
    let card = std::fs::read_to_string(&scorecard).expect("scorecard written");
    (output, card)
}

#[test]
fn visual_verify_cli_opens_media_query_narrow_at_480x720() {
    let dir = std::env::temp_dir().join(format!(
        "ai_browser_visual_verify_narrow_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    // Optional: SKIPPED (exit 3), never PASS, current
    // skip scorecard carrying the exclusion reason.
    let (output, card) = run_narrow(&dir, false);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("fixture: media_query_narrow"), "{stdout}");
    assert!(stdout.contains("verdict: SKIPPED"), "{stdout}");
    assert!(!stderr.contains("cannot read"), "{stderr}");
    assert!(card.contains("\"verdict\": \"skipped\""), "{card}");
    assert!(card.contains("media_query_narrow"), "{card}");
    assert!(card.contains("500px"), "{card}");
    assert!(!card.contains("stale"), "{card}");
    // PNG IHDR width/height are big-endian at bytes 16..24.
    let bytes = std::fs::read(dir.join("narrow.png")).expect("rendered png exists");
    assert!(bytes.len() > 24, "png too small: {} bytes", bytes.len());
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width bytes"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height bytes"));
    assert_eq!((width, height), (480, 720));

    // Required: excluded case fails closed (exit 1),
    // still with a current skip scorecard.
    let (output, card) = run_narrow(&dir, true);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout:\n{stdout}");
    assert!(stdout.contains("verdict: FAIL"), "{stdout}");
    assert!(card.contains("\"verdict\": \"skipped\""), "{card}");
    assert!(!card.contains("stale"), "{card}");

    let _ = std::fs::remove_dir_all(&dir);
}
