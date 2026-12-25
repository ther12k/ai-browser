use std::{env, hint::black_box, thread, time::Instant};

use dom_css::Document;

#[path = "../tests/support/dense_accessible_name.rs"]
mod fixture;

const WARMUP: usize = 5;
const SAMPLES: usize = 50;

fn fnv1a64(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes
        .into_iter()
        .fold(0xcbf2_9ce4_8422_2325, |state, byte| {
            (state ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

fn nearest_rank(sorted: &[f64], percent: usize) -> f64 {
    sorted[(sorted.len() * percent).div_ceil(100) - 1]
}

fn validated_commit(value: &str) -> &str {
    if (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        value
    } else {
        "unknown"
    }
}

/// Owned receipt label for an optional caller-supplied commit value:
/// validated ASCII hex, or `unknown` when missing or malformed.
fn commit_label(value: Option<&str>) -> String {
    validated_commit(value.unwrap_or("")).to_owned()
}

fn env_commit_label(name: &str) -> String {
    commit_label(
        env::var_os(name)
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
    )
}

struct Timing {
    min: f64,
    p50: f64,
    p95: f64,
    max: f64,
}

impl Timing {
    fn receipt_json(&self) -> String {
        format!(
            "{{\"warmup\":{WARMUP},\"samples\":{SAMPLES},\"min_ms\":{:.6},\
             \"p50_ms\":{:.6},\"p95_ms\":{:.6},\"max_ms\":{:.6}}}",
            self.min, self.p50, self.p95, self.max,
        )
    }
}

fn measure<T>(mut run: impl FnMut() -> T) -> Timing {
    let mut samples = [0.0; SAMPLES];
    for sample in &mut samples {
        let start = Instant::now();
        let result = black_box(run());
        *sample = start.elapsed().as_secs_f64() * 1_000.0;
        drop(result);
    }
    samples.sort_unstable_by(f64::total_cmp);
    Timing {
        min: samples[0],
        p50: nearest_rank(&samples, 50),
        p95: nearest_rank(&samples, 95),
        max: samples[SAMPLES - 1],
    }
}

fn main() {
    if cfg!(debug_assertions) {
        eprintln!("Run this benchmark with --release.");
        std::process::exit(1);
    }
    let html = fixture::html();
    let doc = Document::parse_simple_html("https://example.test/", &html);
    let last = doc.get_element_by_id("c999").expect("last control");
    for _ in 0..WARMUP {
        black_box(doc.accessible_names());
        black_box(doc.accessible_name(last));
    }
    let batch_timing = measure(|| doc.accessible_names());
    let single_timing = measure(|| doc.accessible_name(last));

    // Check and summarize untimed results before reporting either path's timing.
    let batch = doc.accessible_names();
    let single = doc.accessible_name(last);
    let nodes = doc.nodes.len();
    assert_eq!(batch.len(), nodes);
    assert_eq!(single, "Field 999");
    assert_eq!(batch[last.0], single);

    let controls = fixture::CONTROL_COUNT;
    let html_bytes = html.len();
    let html_fnv1a64 = fnv1a64(html.bytes());
    let batch_name_count = batch.len();
    let non_empty_name_count = batch.iter().filter(|name| !name.is_empty()).count();
    let total_name_bytes: usize = batch.iter().map(String::len).sum();
    // Frame each UTF-8 name with its u64 little-endian byte length, including empty names.
    let batch_names_fnv1a64 = fnv1a64(batch.iter().flat_map(|name| {
        (name.len() as u64)
            .to_le_bytes()
            .into_iter()
            .chain(name.bytes())
    }));
    let parallelism = thread::available_parallelism()
        .map_or_else(|_| "null".to_owned(), |count| count.to_string());
    let commit_env = env::var_os("BENCH_COMMIT").or_else(|| env::var_os("GITHUB_SHA"));
    let commit = commit_label(commit_env.as_deref().and_then(std::ffi::OsStr::to_str));
    // Provenance alongside the measured commit: the checkout actually
    // tested (the PR merge commit on pull_request events) and the PR
    // base, so a receipt can be tied to all three revisions.
    let checkout_commit = env_commit_label("BENCH_CHECKOUT_SHA");
    let base_commit = env_commit_label("BENCH_BASE_SHA");

    println!("controls={controls}, nodes={nodes}, warmup/path={WARMUP}, samples/path={SAMPLES}");
    println!(
        "batch:  p50={:.6} ms, p95={:.6} ms",
        batch_timing.p50, batch_timing.p95
    );
    println!(
        "single: p50={:.6} ms, p95={:.6} ms",
        single_timing.p50, single_timing.p95
    );
    // String fields are constants, hex, validated ASCII hex/unknown, or the asserted name.
    println!(
        "RECEIPT_JSON {{\"schema_version\":2,\"benchmark\":\"accessible_name_dense_bench\",\
         \"fixture\":{{\"control_count\":{controls},\"dom_node_count\":{nodes},\
         \"html_bytes\":{html_bytes},\"html_fnv1a64\":\"{html_fnv1a64:016x}\"}},\
         \"result\":{{\"batch_name_count\":{batch_name_count},\"non_empty_name_count\":{non_empty_name_count},\
         \"total_name_bytes\":{total_name_bytes},\"batch_names_fnv1a64\":\"{batch_names_fnv1a64:016x}\",\
         \"single_c999_name\":\"{single}\"}},\
         \"timing\":{{\"batch\":{},\"single\":{}}},\
         \"profile\":\"release\",\"os\":\"{}\",\"arch\":\"{}\",\
         \"available_parallelism\":{parallelism},\"commit\":\"{commit}\",\
         \"checkout_commit\":\"{checkout_commit}\",\"base_commit\":\"{base_commit}\"}}",
        batch_timing.receipt_json(),
        single_timing.receipt_json(),
        env::consts::OS,
        env::consts::ARCH,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a64_matches_known_vectors() {
        assert_eq!(fnv1a64("".bytes()), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("hello".bytes()), 0xa430_d846_80aa_bd0b);
    }

    #[test]
    fn nearest_rank_rounds_up_without_interpolating() {
        let samples: Vec<_> = (1..=50).map(f64::from).collect();
        assert_eq!(nearest_rank(&samples, 50), 25.0);
        assert_eq!(nearest_rank(&samples, 95), 48.0);
        assert_eq!(nearest_rank(&[3.0], 95), 3.0);
    }

    #[test]
    fn commit_label_is_unknown_when_missing_or_malformed() {
        assert_eq!(commit_label(None), "unknown");
        assert_eq!(commit_label(Some("")), "unknown");
        assert_eq!(commit_label(Some("not-a-sha")), "unknown");
        assert_eq!(commit_label(Some("012aBcD")), "012aBcD");
    }

    #[test]
    fn commit_requires_seven_to_sixty_four_ascii_hex_chars() {
        assert_eq!(validated_commit("012aBcD"), "012aBcD");
        let full = "f".repeat(64);
        assert_eq!(validated_commit(&full), full);
        assert_eq!(validated_commit(&"f".repeat(65)), "unknown");
        for invalid in ["", "123456", "abcdeg1", "abcdef\"", "abcdef\n", "abcdefé"] {
            assert_eq!(validated_commit(invalid), "unknown");
        }
    }
}
