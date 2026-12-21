//! SPIKE probe tests (`backend-lumen` feature only): cycle
//! retention RSS and interruptibility, measured in a child
//! process. These record evidence for the adoption decision;
//! they assert the measurement happened and is internally
//! consistent, not that Lumen already passes the adoption bar.
#![cfg(feature = "backend-lumen")]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lumen_spike_probe")
}

#[test]
fn cycle_retention_rss_measured() {
    let out = Command::new(probe_bin())
        .arg("cycle-rss")
        .output()
        .expect("spawn cycle-rss probe");
    assert!(out.status.success(), "probe failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    println!("CYCLE {stdout}");
    // On Linux both numbers must be present and parse; retained
    // growth after dropping the engine is the leak signal the
    // spike exists to quantify (512 cycles x ~64 KiB strings).
    if cfg!(target_os = "linux") {
        let parse = |key: &str| -> u64 {
            stdout
                .split_whitespace()
                .find_map(|t| t.strip_prefix(key))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("missing {key} in {stdout}"))
        };
        let (before, after) = (parse("before="), parse("after="));
        println!(
            "CYCLE retained_kib={} (before={before} after={after})",
            after.saturating_sub(before)
        );
    }
}

#[test]
fn interrupt_loop_outcome_measured() {
    let mut child = Command::new(probe_bin())
        .arg("interrupt-loop")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn interrupt-loop probe");
    let deadline = Instant::now() + Duration::from_secs(3);
    let outcome = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break format!("exited {status}"),
            None if Instant::now() >= deadline => {
                child.kill().expect("kill probe");
                let _ = child.wait();
                break "not interruptible within 3s; parent kill required".to_string();
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    println!("INTERRUPT {outcome}");
    // Either outcome is spike evidence; what must not happen is
    // the test process hanging. The pinned embed surface has no
    // interrupt/fuel API, so the kill path is expected today.
}
