//! Repeated realm create/eval/drop RSS plateau and reclamation receipt for
//! the trusted-fixture backends (checklist section 5 P3).
//!
//! This is measurement evidence, not a leak qualification: RSS is sampled
//! once while each realm is alive and once after its drop, so the sampled
//! alive peak can miss intra-eval peaks. `VmHWM` is the kernel process
//! peak and includes warmup. Thresholds are gross-growth tripwires only,
//! matching the 128 MiB bound already used by the backend contract.
//! Boa remains the only page backend; Lumen is opt-in trusted-fixture
//! only and requires the `backend-lumen` feature.
//!
//! Usage: `cargo run -p js_runtime --features backend-lumen \
//!         --example rss_plateau -- <boa|lumen> [cycles]`

#[cfg(target_os = "linux")]
fn proc_kib(field: &str) -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read Linux proc status");
    let mut fields = status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .unwrap_or_else(|| panic!("Linux proc status must report {field}"))
        .split_whitespace();
    let kib: i64 = fields
        .next()
        .expect("proc status value")
        .parse()
        .expect("numeric proc status value");
    assert_eq!(fields.next(), Some("kB"));
    kib
}

#[cfg(target_os = "linux")]
fn run(backend: js_runtime::JsBackend, cycles: usize) {
    use js_runtime::FixtureRuntime;

    const FUEL: u64 = 1_000;
    const WARMUP_CYCLES: usize = 5;
    // Same gross bound as the backend contract RSS smoke; plateau range
    // gets half of it because it compares post-drop samples only.
    const GROWTH_LIMIT_KIB: i64 = 128 * 1024;
    const PLATEAU_LIMIT_KIB: i64 = 64 * 1024;
    // Bounded ~1 Mi code-unit allocation, already proven under this fuel
    // by the shared backend contract on both engines.
    const SCRIPT: &str = "globalThis.__rssText = '0123456789abcdef'.repeat(256).repeat(256); \
        if (globalThis.__rssText.length !== 1048576 || hostAdd(20, 22) !== 42) \
        throw new Error('rss fixture');";

    let cycle = |index: usize| {
        let mut vm = FixtureRuntime::new(backend, FUEL)
            .unwrap_or_else(|err| panic!("{backend:?} cycle {index}: {err}"));
        vm.eval(SCRIPT)
            .unwrap_or_else(|err| panic!("{backend:?} cycle {index} eval: {err}"));
        let alive_kib = proc_kib("VmRSS:");
        drop(vm);
        (alive_kib, proc_kib("VmRSS:"))
    };

    for index in 0..WARMUP_CYCLES {
        cycle(index);
    }
    let baseline_kib = proc_kib("VmRSS:");
    let hwm_before_kib = proc_kib("VmHWM:");

    let mut alive_peak_sampled_kib = baseline_kib;
    let mut after_drop_kib = Vec::with_capacity(cycles);
    for index in 0..cycles {
        let (alive_kib, dropped_kib) = cycle(WARMUP_CYCLES + index);
        alive_peak_sampled_kib = alive_peak_sampled_kib.max(alive_kib);
        after_drop_kib.push(dropped_kib);
    }
    let final_kib = *after_drop_kib.last().expect("at least one cycle");
    let hwm_after_kib = proc_kib("VmHWM:");

    let second_half = &after_drop_kib[cycles / 2..];
    let plateau_min_kib = *second_half.iter().min().expect("second half");
    let plateau_max_kib = *second_half.iter().max().expect("second half");
    let plateau_range_kib = plateau_max_kib - plateau_min_kib;
    let growth_kib = final_kib - baseline_kib;
    let reclaimed_from_sampled_peak_kib = alive_peak_sampled_kib - final_kib;

    println!(
        "{{\"backend\":\"{backend:?}\",\"cycles\":{cycles},\"warmup_cycles\":{WARMUP_CYCLES},\
         \"baseline_kib\":{baseline_kib},\"alive_peak_sampled_kib\":{alive_peak_sampled_kib},\
         \"final_after_drop_kib\":{final_kib},\"growth_kib\":{growth_kib},\
         \"reclaimed_from_sampled_peak_kib\":{reclaimed_from_sampled_peak_kib},\
         \"plateau_second_half_min_kib\":{plateau_min_kib},\
         \"plateau_second_half_max_kib\":{plateau_max_kib},\
         \"plateau_range_kib\":{plateau_range_kib},\
         \"vmhwm_before_kib\":{hwm_before_kib},\"vmhwm_after_kib\":{hwm_after_kib}}}"
    );
    println!(
        "{backend:?}: RSS plateau receipt over {cycles} cycles: baseline {baseline_kib} KiB, \
         sampled alive peak {alive_peak_sampled_kib} KiB, final after drop {final_kib} KiB \
         (growth {growth_kib:+} KiB, limit < {GROWTH_LIMIT_KIB} KiB), second-half post-drop \
         range {plateau_range_kib} KiB (limit < {PLATEAU_LIMIT_KIB} KiB), VmHWM \
         {hwm_before_kib} -> {hwm_after_kib} KiB. Sampled evidence only, not leak/RSS \
         qualification."
    );
    assert!(
        growth_kib < GROWTH_LIMIT_KIB,
        "{backend:?}: RSS growth {growth_kib:+} KiB exceeds gross limit {GROWTH_LIMIT_KIB} KiB"
    );
    assert!(
        plateau_range_kib < PLATEAU_LIMIT_KIB,
        "{backend:?}: post-drop plateau range {plateau_range_kib} KiB exceeds \
         {PLATEAU_LIMIT_KIB} KiB"
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let backend = match args.next().as_deref() {
        None | Some("boa") => js_runtime::JsBackend::Boa,
        Some("lumen") => js_runtime::JsBackend::Lumen,
        Some(other) => panic!("unknown backend {other:?}; expected boa or lumen"),
    };
    let cycles: usize = args
        .next()
        .map(|value| value.parse().expect("cycles must be a positive integer"))
        .unwrap_or(50);
    assert!(cycles >= 2, "cycles must be at least 2 for a plateau range");

    #[cfg(target_os = "linux")]
    run(backend, cycles);
    #[cfg(not(target_os = "linux"))]
    println!("{backend:?}: RSS plateau receipt skipped (Linux only), cycles={cycles}");
}
