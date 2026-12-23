//! SPIKE probe binary (`backend-lumen` feature only), driven by
//! `tests/lumen_spike_probe.rs` as a child process so the
//! interrupt and cycle-retention measurements cannot hang or
//! pollute the test process itself.
//!
//! Modes:
//! - `cycle-rss`: build reference cycles, drop the engine, print
//!   `RSS before=<kib> after=<kib>`.
//! - `interrupt-loop`: evaluate `while (true) {}` under the
//!   fork pin's bounded-execution fuel. Correct outcome is an
//!   in-process fuel termination (`OUTCOME cancel`, exit 4),
//!   never a supervisor kill.

use std::io::Write;

use js_runtime::lumen_spike::{
    acyclic_retention_probe, cycle_collect_probe, cycle_retention_probe, LumenSpike,
};

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match mode.as_str() {
        "cycle-rss" => {
            let (before, after, built) = cycle_retention_probe(512);
            println!(
                "RSS before={} after={} built={built}",
                before.map_or_else(|| "unknown".into(), |v| v.to_string()),
                after.map_or_else(|| "unknown".into(), |v| v.to_string())
            );
        }
        "acyclic-rss" => {
            let (before, after, built) = acyclic_retention_probe(512);
            println!(
                "RSS before={} after={} built={built}",
                before.map_or_else(|| "unknown".into(), |v| v.to_string()),
                after.map_or_else(|| "unknown".into(), |v| v.to_string())
            );
        }
        "cycle-collect-rss" => {
            let (before, after_collect, reclaimed, after_drop) = cycle_collect_probe(512);
            let fmt = |v: Option<u64>| v.map_or_else(|| "unknown".into(), |v| v.to_string());
            println!(
                "RSS before={} after_collect={} reclaimed={} after_drop={}",
                fmt(before),
                fmt(after_collect),
                reclaimed,
                fmt(after_drop)
            );
        }
        "interrupt-loop" | "eval-error" | "normal" => {
            let mut spike = LumenSpike::new("interrupt-probe");
            // Ready marker: parent starts its deadline only after
            // this line, so an early crash/exit before eval is
            // distinguishable from a running loop.
            println!("READY");
            std::io::stdout().flush().expect("flush READY");
            let src = match mode.as_str() {
                "interrupt-loop" => "while (true) {}",
                // Synthetic eval error: must classify as
                // eval-error, never as termination/cancel.
                "eval-error" => "throw new Error('synthetic probe error')",
                _ => "1 + 2",
            };
            // Distinct outcome line + exit code per class, so a
            // startup/eval error cannot masquerade as an engine
            // termination: normal=0, eval-error=3, cancel=4
            // (fuel termination, host outcome not a JS throw);
            // supervisor-kill is the parent killing us with no
            // OUTCOME line.
            match spike.eval_string_bounded(src, 100_000) {
                Ok(out) => println!("OUTCOME normal {out}"),
                Err(e) if e.starts_with("terminated:") => {
                    println!("OUTCOME cancel {e}");
                    std::process::exit(4);
                }
                Err(e) => {
                    println!("OUTCOME eval-error {e}");
                    std::process::exit(3);
                }
            }
        }
        other => {
            eprintln!("unknown mode: {other}");
            std::process::exit(2);
        }
    }
}
