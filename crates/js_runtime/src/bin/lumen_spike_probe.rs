//! SPIKE probe binary (`backend-lumen` feature only), driven by
//! `tests/lumen_spike_probe.rs` as a child process so the
//! interrupt and cycle-retention measurements cannot hang or
//! pollute the test process itself.
//!
//! Modes:
//! - `cycle-rss`: build reference cycles, drop the engine, print
//!   `RSS before=<kib> after=<kib>`.
//! - `interrupt-loop`: evaluate `while (true) {}`. There is no
//!   interrupt/fuel API in the pinned Lumen embed surface, so a
//!   correct outcome today is that the parent must kill us; if a
//!   future pin gains an interrupt, this prints `INTERRUPTED`.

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
        "interrupt-loop" => {
            let mut spike = LumenSpike::new("interrupt-probe");
            // Ready marker: parent starts its deadline only after
            // this line, so an early crash/exit before eval is
            // distinguishable from a running loop.
            println!("READY");
            std::io::stdout().flush().expect("flush READY");
            let out = spike.eval_string("while (true) {}");
            println!("INTERRUPTED {out:?}");
        }
        other => {
            eprintln!("unknown mode: {other}");
            std::process::exit(2);
        }
    }
}
