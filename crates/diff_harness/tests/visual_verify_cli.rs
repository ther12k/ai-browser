//! CLI smoke (#81): the narrow media-query case resolves
//! its shared source fixture and renders at 480×720.

use std::process::Command;

#[test]
fn visual_verify_cli_opens_media_query_narrow_at_480x720() {
    let dir = std::env::temp_dir().join(format!(
        "ai_browser_visual_verify_narrow_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = dir.join("narrow.png");
    let scorecard = dir.join("scorecard.json");
    let output = Command::new(env!("CARGO_BIN_EXE_agent_visual_verify"))
        .args(["media_query_narrow", "--out"])
        .arg(&png)
        .arg("--scorecard-out")
        .arg(&scorecard)
        // Local smoke: a missing Chromium is the explicit
        // SKIPPED verdict (exit 3), never a silent pass;
        // CI's oracle-all gate stays required separately.
        .env_remove("AI_BROWSER_REQUIRE_CHROMIUM_ORACLE")
        .output()
        .expect("run agent_visual_verify");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        matches!(output.status.code(), Some(0) | Some(3)),
        "exit {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    assert!(stdout.contains("fixture: media_query_narrow"), "{stdout}");
    assert!(!stderr.contains("cannot read"), "{stderr}");
    // PNG IHDR width/height are big-endian at bytes 16..24.
    let bytes = std::fs::read(&png).expect("rendered png exists");
    assert!(bytes.len() > 24, "png too small: {} bytes", bytes.len());
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width bytes"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height bytes"));
    assert_eq!((width, height), (480, 720));
    let _ = std::fs::remove_dir_all(&dir);
}
