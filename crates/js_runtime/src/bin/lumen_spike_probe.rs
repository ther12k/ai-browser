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

use js_runtime::lumen_spike::{cycle_retention_probe, LumenSpike};

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match mode.as_str() {
        "cycle-rss" => {
            let (before, after) = cycle_retention_probe(512);
            println!(
                "RSS before={} after={}",
                before.map_or_else(|| "unknown".into(), |v| v.to_string()),
                after.map_or_else(|| "unknown".into(), |v| v.to_string())
            );
        }
        "interrupt-loop" => {
            let mut spike = LumenSpike::new("interrupt-probe");
            let out = spike.eval_string("while (true) {}");
            println!("INTERRUPTED {out:?}");
        }
        other => {
            eprintln!("unknown mode: {other}");
            std::process::exit(2);
        }
    }
}
