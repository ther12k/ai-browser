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
    let built = parse("built=").unwrap_or_else(|| panic!("missing built= in {stdout}"));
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
        let (before, after) = (before.expect("linux before="), after.expect("linux after="));
        let retained = after.saturating_sub(before);
        let acyclic_retained = a_after
            .expect("linux acyclic after=")
            .saturating_sub(a_before.expect("linux acyclic before="));
        println!(
            "CYCLE retained_kib={retained} acyclic_retained_kib={acyclic_retained} \
             (before={before} after={after})"
        );
        // No RSS floor asserted: post-drop RSS alone does not
        // prove live-cycle retention (allocator arenas can hold
        // the pages after the objects are gone). The retained
        // numbers are reported for the CI log; the proof that
        // cycle objects are actually reclaimed is the
        // reclaimed-object assertion in
        // cycle_collect_recycle_measured below.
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

/// Termination classes, kept distinct so a startup/eval error
/// can never be read as an engine termination/cancel.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Normal,
    EvalError,
    Cancel,
    SupervisorKill,
}

fn classify_probe(mode: &str) -> Outcome {
    let mut child = Command::new(probe_bin())
        .arg(mode)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {mode} probe: {e}"));
    // Ready marker first: the 3s deadline counts from the child
    // actually entering eval, and an exit before READY is an
    // early error (probe/engine broken), not an outcome.
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let _ = tx.send(lines.next());
        let rest: Vec<String> = lines.map_while(Result::ok).collect();
        let _ = tx.send(Some(Ok(rest.join("\n"))));
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(Ok(line))) if line.trim() == "READY" => {}
        other => {
            let _ = child.kill();
            let status = child.wait().expect("wait probe");
            panic!("{mode} probe failed before READY: {other:?}, exit {status}");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                let rest = match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Some(Ok(s))) => s,
                    other => panic!("{mode} probe outcome line missing: {other:?}"),
                };
                // Class comes from the OUTCOME line + exit code
                // together; a bare exit is never a termination.
                return match (status.code(), rest.trim()) {
                    (Some(0), s) if s.starts_with("OUTCOME normal") => Outcome::Normal,
                    (Some(3), s) if s.starts_with("OUTCOME eval-error") => Outcome::EvalError,
                    (Some(4), s) if s.starts_with("OUTCOME cancel") => Outcome::Cancel,
                    other => panic!("{mode} probe unclassified exit {status}: {other:?}"),
                };
            }
            None if Instant::now() >= deadline => {
                child.kill().expect("kill probe");
                let _ = child.wait();
                return Outcome::SupervisorKill;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

#[test]
fn interrupt_loop_outcome_measured() {
    // Fork pin Phase A: fuel must stop the loop in-process.
    // SupervisorKill is now a failure (parent-kill was the
    // upstream-pin outcome); never Normal/EvalError either.
    let outcome = classify_probe("interrupt-loop");
    println!("INTERRUPT {outcome:?}");
    assert_eq!(
        outcome,
        Outcome::Cancel,
        "interrupt-loop classified {outcome:?}"
    );
}

#[test]
fn synthetic_eval_error_is_not_termination() {
    assert_eq!(classify_probe("eval-error"), Outcome::EvalError);
    assert_eq!(classify_probe("normal"), Outcome::Normal);
}
