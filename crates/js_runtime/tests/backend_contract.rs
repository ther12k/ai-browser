//! Shared trusted-fixture contract. Run each backend in a child with a hard
//! watchdog: killing a wedged child is a test failure, not an interrupt pass.

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use js_runtime::{FixtureRuntime, JsBackend, JsBackendError, JsError, MAX_SCRIPT_BYTES};

const FUEL: u64 = 1_000;

fn contract(backend: JsBackend) {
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

    if backend == JsBackend::Lumen {
        assert!(matches!(
            FixtureRuntime::new(backend, FUEL),
            Err(JsBackendError::LumenAlreadyActive)
        ));
        vm.eval(
            "if (typeof $262 !== 'undefined' || typeof ShadowRealm !== 'undefined' || \
                 typeof Atomics !== 'undefined' || typeof SharedArrayBuffer !== 'undefined') \
                 throw new Error('non-fixture capability');",
        )
        .expect("test harness and blocking globals must not be exposed");
    }

    // Replace a host binding so the next realm must reinstall it, not
    // just remove a well-known marker.
    vm.eval("globalThis.hostAdd = () => -1; var oldPage = Symbol('previous');")
        .unwrap();
    drop(vm);
    let mut fresh = FixtureRuntime::new(backend, FUEL).unwrap();
    fresh
        .eval(
            "if (typeof total !== 'undefined' || typeof oldPage !== 'undefined' || \
                 hostAdd(20, 22) !== 42) throw new Error('cross-realm state');",
        )
        .expect("drop and construction start a fresh realm");
    drop(fresh);

    let mut rollback = FixtureRuntime::new(JsBackend::default(), FUEL).unwrap();
    assert_eq!(rollback.backend(), JsBackend::Boa);
    rollback
        .eval("if (typeof oldPage !== 'undefined' || hostAdd(20, 22) !== 42) throw 1;")
        .expect("rollback starts empty on Boa");
    println!("{backend:?}: fixture contract passed");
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
