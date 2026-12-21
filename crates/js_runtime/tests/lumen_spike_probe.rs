//! SPIKE probe tests (`backend-lumen` feature only): cycle
//! retention RSS and interruptibility, measured in a child
//! process. These record evidence for the adoption decision;
//! they assert the measurement happened and is internally
//! consistent, not that Lumen already passes the adoption bar.
#![cfg(feature = "backend-lumen")]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lumen_spike_probe")
}

fn run_rss_probe(mode: &str) -> (Option<u64>, Option<u64>, u64) {
    let out = Command::new(probe_bin())
        .arg(mode)
        .output()
        .unwrap_or_else(|e| panic!("spawn {mode} probe: {e}"));
    assert!(out.status.success(), "{mode} probe failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    println!("{mode} {stdout}");
    let parse = |key: &str| -> Option<u64> {
        stdout
            .split_whitespace()
            .find_map(|t| t.strip_prefix(key))
            .and_then(|v| v.parse().ok())
    };
    let built = parse("built=")
        .unwrap_or_else(|| panic!("missing built= in {stdout}"));
    (parse("before="), parse("after="), built)
}

#[test]
fn cycle_retention_rss_measured() {
    // Fixture completion is asserted in-probe (built == 512)
    // and again here from the printed count, so a failed eval
    // cannot pass as a small delta. The acyclic control (same
    // payload, no cycles) separates allocator retention from
    // cycle leak; both deltas are printed for the CI log.
    let (before, after, built) = run_rss_probe("cycle-rss");
    assert_eq!(built, 512, "cycle fixture built {built}, want 512");
    let (a_before, a_after, a_built) = run_rss_probe("acyclic-rss");
    assert_eq!(a_built, 512, "acyclic fixture built {a_built}, want 512");
    if cfg!(target_os = "linux") {
        let (before, after) = (
            before.expect("linux before="),
            after.expect("linux after="),
        );
        let retained = after.saturating_sub(before);
        let acyclic_retained = a_after
            .expect("linux acyclic after=")
            .saturating_sub(a_before.expect("linux acyclic before="));
        println!(
            "CYCLE retained_kib={retained} acyclic_retained_kib={acyclic_retained} \
             (before={before} after={after})"
        );
        // 512 x ~64 KiB payload = 32 MiB; retained must be a
        // substantial fraction of it or the fixture did not
        // actually retain cycles through engine drop.
        assert!(
            retained > 16 * 1024,
            "cycle retained {retained} KiB, want >16 MiB of the 32 MiB payload"
        );
    }
}

#[test]
fn cycle_collect_recycle_measured() {
    let out = Command::new(probe_bin())
        .arg("cycle-collect-rss")
        .output()
        .expect("spawn cycle-collect-rss probe");
    assert!(out.status.success(), "probe failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    println!("CYCLE-COLLECT {stdout}");
    // Recycle prototype: unreachable cycles + explicit host
    // collect must reclaim the cycle objects (512 cycles x 2
    // objects, plus array/string holders) before engine drop.
    let reclaimed: i64 = stdout
        .split_whitespace()
        .find_map(|t| t.strip_prefix("reclaimed="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("missing reclaimed= in {stdout}"));
    assert!(
        reclaimed >= 1024,
        "expected >=1024 cycle objects reclaimed, got {reclaimed}: {stdout}"
    );
}

#[test]
fn interrupt_loop_outcome_measured() {
    let mut child = Command::new(probe_bin())
        .arg("interrupt-loop")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn interrupt-loop probe");
    // Ready marker first: the 3s deadline counts from the child
    // actually entering eval, and an exit before READY is an
    // early error (probe/engine broken), not an outcome.
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let _ = tx.send(lines.next());
        // Drain the rest so the child never blocks on a full pipe.
        for _ in lines {}
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(Ok(line))) if line.trim() == "READY" => {}
        other => {
            let _ = child.kill();
            let status = child.wait().expect("wait probe");
            panic!("interrupt probe failed before READY: {other:?}, exit {status}");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let outcome = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                // Exited after READY without being killed: the
                // loop terminated on its own (future interrupt
                // API) — only success counts as that evidence.
                assert!(status.success(), "probe exited {status} after READY");
                break format!("exited {status} after READY");
            }
            None if Instant::now() >= deadline => {
                child.kill().expect("kill probe");
                let _ = child.wait();
                break "not interruptible within 3s of READY; parent kill required \
                       (not an engine interrupt)"
                    .to_string();
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    println!("INTERRUPT {outcome}");
}
