//! Shared trusted-fixture contract. Run each backend in a child with a hard
//! watchdog: killing a wedged child is a test failure, not an interrupt pass.

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use js_runtime::{FixtureRuntime, JsBackend, JsBackendError, JsError, MAX_SCRIPT_BYTES};

const FUEL: u64 = 1_000;
const LIFECYCLE_CYCLES: usize = 25;

fn assert_lumen_slot_occupied(backend: JsBackend) {
    if backend == JsBackend::Lumen {
        assert!(matches!(
            FixtureRuntime::new(backend, FUEL),
            Err(JsBackendError::LumenAlreadyActive)
        ));
    }
}

fn assert_clean_realm(vm: &mut FixtureRuntime) {
    vm.eval(
        "if (typeof total !== 'undefined' || '__fixtureCycle' in globalThis || \
             '__fixtureGlobal' in globalThis || '__fixtureProto' in Object.prototype || \
             '__fixtureHostDescriptor' in globalThis || '__fixtureText' in globalThis || \
             '__fixtureDescend' in globalThis || hostAdd(20, 22) !== 42) throw new Error('dirty fixture realm');",
    )
    .expect("fixture must have clean bindings and a working hostAdd");
}

const POLLUTE: &str = "Object.prototype.__fixtureProto = 11; globalThis.__fixtureGlobal = 22; \
    if (({}).__fixtureProto !== 11 || globalThis.__fixtureGlobal !== 22) \
    throw new Error('fixture mutations did not take effect');";

fn assert_symbol_registry_usable(vm: &mut FixtureRuntime) {
    // Lumen's pinned registry is thread-local, not engine-local. This reuses
    // one key before and after drop but checks identity only within each realm:
    // the adapter exposes no JS values for comparing symbols across runtimes.
    vm.eval(
        "if (Symbol.for('fixture-contract') !== Symbol.for('fixture-contract')) \
         throw new Error('Symbol.for lookup');",
    )
    .expect("Symbol.for must work within each realm, not imply registry isolation");
}

fn hostile_fixtures(vm: &mut FixtureRuntime) {
    vm.eval(POLLUTE).expect("install fixture pollution");
    vm.eval(
        "{ const descriptor = Object.getOwnPropertyDescriptor(globalThis, 'hostAdd'); \
           const deleted = delete globalThis.hostAdd; \
           if (deleted !== descriptor.configurable || (deleted && 'hostAdd' in globalThis)) \
               throw new Error('hostAdd deletion'); \
           globalThis.__fixtureHostDescriptor = descriptor; \
           globalThis.hostAdd = () => -1; \
           if (hostAdd(20, 22) !== -1) throw new Error('hostAdd replacement'); }",
    )
    .expect("set up hostile fixtures without depending on hostAdd configurability");
    assert_symbol_registry_usable(vm);

    // Non-tail recursion exceeds Boa's 64-frame limit if reached. Burn Lumen
    // fuel with 128 cheap steps per frame so it can abort at shallow depth.
    // Keep a finite fallback depth even if a limit regresses.
    vm.eval(
        "globalThis.__fixtureDescend = function descend(n, work) { \
             if (n === 0) return 0; \
             let steps = 0; while (steps < work) { steps++; } \
             return steps + descend(n - 1, work); \
         }; \
         if (globalThis.__fixtureDescend(2, 1) !== 2) throw new Error('recursion setup');",
    )
    .expect("shallow recursion must work before probing the limit");
    vm.eval("globalThis.__fixtureDescend(128, 128);")
        .expect_err("deep recursion must return a typed error");

    // At most 1 Mi code units (~2 MiB at two bytes per code unit). No JS loop
    // or unbounded allocation; a typed rejection is allowed. Check the value
    // in a separate eval on success so a bad result is not a valid rejection.
    match vm.eval("globalThis.__fixtureText = '0123456789abcdef'.repeat(256).repeat(256);") {
        Ok(()) => vm
            .eval(
                "if (globalThis.__fixtureText.length !== 1048576 || \
                     globalThis.__fixtureText[1048575] !== 'f') \
                     throw new Error('allocation result');",
            )
            .expect("successful allocation must have the expected size and content"),
        Err(err) => println!("{:?}: bounded allocation returned {err:?}", vm.backend()),
    }

    // Lumen discards thrown values; Boa formats its error. Require a typed
    // error and continued usability, not identical coercion or messages.
    assert!(matches!(
        vm.eval("throw { toString() { throw 17; }, valueOf() { throw 23; } };"),
        Err(JsError::ScriptError(_))
    ));
    vm.eval(
        "if (({}).__fixtureProto !== 11 || globalThis.__fixtureGlobal !== 22 || \
             hostAdd(20, 22) !== -1) throw new Error('realm did not survive errors'); \
         delete Object.prototype.__fixtureProto; delete globalThis.__fixtureGlobal; \
         Object.defineProperty(globalThis, 'hostAdd', globalThis.__fixtureHostDescriptor); \
         delete globalThis.__fixtureHostDescriptor; delete globalThis.__fixtureText; \
         delete globalThis.__fixtureDescend;",
    )
    .expect("next eval can observe and explicitly undo the mutations");
    assert_clean_realm(vm);
    // Re-contaminate before drop so the fresh-realm check can't pass merely
    // because the same-realm recovery explicitly cleaned up these markers.
    vm.eval(POLLUTE)
        .expect("leave pollution for teardown check");
}

#[cfg(target_os = "linux")]
fn vm_rss_kib() -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read Linux proc status");
    let mut fields = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .expect("Linux proc status must report VmRSS")
        .split_whitespace();
    let kib = fields
        .next()
        .expect("VmRSS value")
        .parse()
        .expect("numeric VmRSS value");
    assert_eq!(fields.next(), Some("kB"));
    kib
}

#[cfg(target_os = "linux")]
fn check_rss_growth(backend: JsBackend, before_kib: i64, after_kib: i64) {
    // Two samples from a warmed child, not peak RSS or reclamation evidence.
    // Allow 128 MiB for allocator/GC retention and page-accounting noise over
    // 25 cycles plus the final fresh check: many times the fixture payload,
    // but still a gross-growth tripwire.
    const LIMIT_KIB: i64 = 128 * 1024;
    let delta_kib = after_kib - before_kib;
    println!(
        "{backend:?}: VmRSS before={before_kib} KiB after={after_kib} KiB \
         delta={delta_kib:+} KiB (limit < {LIMIT_KIB} KiB)"
    );
    // Use the same enforcement assertion for measured and synthetic samples.
    for (sample, sample_after_kib, expected_within_limit) in [
        ("measured", after_kib, true),
        ("synthetic", before_kib + 256 * 1024, false),
    ] {
        let delta_kib = sample_after_kib - before_kib;
        assert_eq!(
            delta_kib < LIMIT_KIB,
            expected_within_limit,
            "{backend:?}: {sample} RSS growth of {delta_kib:+} KiB (limit < {LIMIT_KIB} KiB)"
        );
    }
}

fn contract(backend: JsBackend) {
    let started = Instant::now();
    let mut vm = FixtureRuntime::new(backend, FUEL).expect("configured VM must start");
    assert_eq!(vm.backend(), backend);

    // Exercise JS and native host function results through in-script assertions
    // (Rust never needs to coerce or inspect engine-owned completion values).
    vm.eval(
        "let total = [1,2,3].map(x => x * x).reduce((a, b) => a + b, 0); \
         if (hostAdd(total, 28) !== 42 || hostAdd('14', 28) !== undefined || \
             hostAdd(1) !== undefined) throw new Error('fixture result'); \
         let jobRan = false; Promise.resolve().then(() => { jobRan = true; });",
    )
    .expect("JavaScript and the fixture host function must agree");
    vm.eval("if (total !== 14 || jobRan) throw new Error('realm/job contract');")
        .expect("bindings persist across evals, promise jobs remain undrained");
    assert!(matches!(vm.eval("let = ;"), Err(JsError::ScriptError(_))));
    assert!(matches!(
        vm.eval("throw new Error('Maximum loop iteration limit');"),
        Err(JsError::ScriptError(_))
    ));
    let oversized = format!("total = 99;{}", " ".repeat(MAX_SCRIPT_BYTES));
    assert!(matches!(
        vm.eval(&oversized),
        Err(JsError::ResourceLimitExceeded(_))
    ));

    vm.eval("let caught = false; let finished = false;")
        .unwrap();
    assert!(matches!(
        vm.eval("try { while (true) {} } catch (e) { caught = true; } finished = true;"),
        Err(JsError::FuelExhausted(FUEL))
    ));
    vm.eval(
        "if (caught || finished || total !== 14 || hostAdd(1, 2) !== 3) \
         throw new Error('runtime not usable after abort');",
    )
    .expect("fuel abort is uncatchable and next eval can run without replay");

    assert_lumen_slot_occupied(backend);
    if backend == JsBackend::Lumen {
        vm.eval(
            "if (typeof $262 !== 'undefined' || typeof ShadowRealm !== 'undefined' || \
                 typeof Atomics !== 'undefined' || typeof SharedArrayBuffer !== 'undefined') \
                 throw new Error('non-fixture capability');",
        )
        .expect("test harness and blocking globals must not be exposed");
    }

    drop(vm);
    #[cfg(target_os = "linux")]
    let before_kib = vm_rss_kib();

    for cycle in 1..=LIFECYCLE_CYCLES {
        let mut vm = FixtureRuntime::new(backend, FUEL)
            .unwrap_or_else(|err| panic!("{backend:?} lifecycle cycle {cycle}: {err}"));
        assert_clean_realm(&mut vm);
        assert_lumen_slot_occupied(backend);
        if cycle == LIFECYCLE_CYCLES {
            hostile_fixtures(&mut vm);
        }
        vm.eval(
            "globalThis.__fixtureCycle = true; globalThis.hostAdd = () => -1; \
             if (globalThis.__fixtureCycle !== true || hostAdd(20, 22) !== -1) \
                 throw new Error('fixture state not installed');",
        )
        .expect("leave observable state for the next construction to discard");
        drop(vm);
    }
    // Also prove the final drop restores the slot and discards the pollution.
    let mut fresh = FixtureRuntime::new(backend, FUEL).expect("start after the final cycle");
    assert_clean_realm(&mut fresh);
    assert_lumen_slot_occupied(backend);
    assert_symbol_registry_usable(&mut fresh);
    drop(fresh);

    #[cfg(target_os = "linux")]
    check_rss_growth(backend, before_kib, vm_rss_kib());
    #[cfg(not(target_os = "linux"))]
    println!("{backend:?}: VmRSS smoke skipped (Linux only)");

    let mut rollback = FixtureRuntime::new(JsBackend::default(), FUEL).unwrap();
    assert_eq!(rollback.backend(), JsBackend::Boa);
    assert_clean_realm(&mut rollback);
    println!(
        "{backend:?}: fixture contract passed in {:?}",
        started.elapsed()
    );
}

fn run_child(arg: &str) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg(arg)
        .spawn()
        .expect("starting backend contract subprocess");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "{arg} contract subprocess: {status}");
                return;
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{arg} contract failed waiting for child: {result:?}");
            }
        }
    }
}

fn main() {
    // A custom test harness receives Cargo's test filter/other flags too.
    // Keep the full contract active and reserve these two private child modes.
    match std::env::args().nth(1).as_deref() {
        Some("--child-boa") => contract(JsBackend::Boa),
        Some("--child-lumen") => contract(JsBackend::Lumen),
        _ => {
            assert_eq!(JsBackend::default(), JsBackend::Boa);
            run_child("--child-boa");
            if cfg!(feature = "backend-lumen") {
                run_child("--child-lumen");
            } else {
                assert!(matches!(
                    FixtureRuntime::new(JsBackend::Lumen, FUEL),
                    Err(JsBackendError::LumenNotBuilt)
                ));
            }
        }
    }
}
