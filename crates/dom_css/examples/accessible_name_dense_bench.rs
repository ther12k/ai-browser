use std::{hint::black_box, time::Instant};

use dom_css::Document;

#[path = "../tests/support/dense_accessible_name.rs"]
mod fixture;

const WARMUP: usize = 5;
const SAMPLES: usize = 50;

fn measure<T>(mut run: impl FnMut() -> T) -> (f64, f64) {
    let mut samples = [0.0; SAMPLES];
    for sample in &mut samples {
        let start = Instant::now();
        let result = black_box(run());
        *sample = start.elapsed().as_secs_f64() * 1_000.0;
        drop(result);
    }
    samples.sort_unstable_by(f64::total_cmp);
    let nearest_rank = |percent: usize| samples[(SAMPLES * percent).div_ceil(100) - 1];
    (nearest_rank(50), nearest_rank(95))
}

fn main() {
    if cfg!(debug_assertions) {
        eprintln!("Run this benchmark with --release.");
        std::process::exit(1);
    }
    let doc = Document::parse_simple_html("https://example.test/", &fixture::html());
    let last = doc.get_element_by_id("c999").expect("last control");
    for _ in 0..WARMUP {
        black_box(doc.accessible_names());
        black_box(doc.accessible_name(last));
    }
    let (batch_p50, batch_p95) = measure(|| doc.accessible_names());
    let (single_p50, single_p95) = measure(|| doc.accessible_name(last));

    println!(
        "controls={}, nodes={}, warmup/path={WARMUP}, samples/path={SAMPLES}",
        fixture::CONTROL_COUNT,
        doc.nodes.len()
    );
    println!("batch:  p50={batch_p50:.6} ms, p95={batch_p95:.6} ms");
    println!("single: p50={single_p50:.6} ms, p95={single_p95:.6} ms");
}
