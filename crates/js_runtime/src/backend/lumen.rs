use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;

use ::lumen::embed::Value;
use ::lumen::{Engine, Termination};

use super::{fixture_add, JsBackendError, VmBackend};
use crate::JsError;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Occupied,
    /// A realm dropped during panic unwind. The thread-local GC and
    /// Symbol.for registry may be left inconsistent, so this thread
    /// refuses further Lumen fixture realms instead of reusing it.
    Poisoned,
}

thread_local! {
    // At this pin the GC and Symbol.for registry are thread-local, not
    // engine-local. Do not interleave independent fixture realms on one thread.
    static SLOT: Cell<SlotState> = const { Cell::new(SlotState::Free) };
}

struct RealmSlot(PhantomData<Rc<()>>);

impl RealmSlot {
    fn acquire() -> Result<Self, JsBackendError> {
        SLOT.with(|slot| match slot.get() {
            SlotState::Free => {
                slot.set(SlotState::Occupied);
                Ok(Self(PhantomData))
            }
            SlotState::Occupied => Err(JsBackendError::LumenAlreadyActive),
            SlotState::Poisoned => Err(JsBackendError::LumenThreadPoisoned),
        })
    }
}

impl Drop for RealmSlot {
    fn drop(&mut self) {
        // Clean teardown frees the thread for the next fixture realm.
        // Dropping during panic unwind poisons it: teardown did not
        // complete normally, so fail closed rather than hand the next
        // realm possibly inconsistent thread-local engine state.
        let next = if std::thread::panicking() {
            SlotState::Poisoned
        } else {
            SlotState::Free
        };
        SLOT.with(|slot| slot.set(next));
    }
}

pub(super) struct LumenVm {
    // Drop the realm before releasing the slot. The fork's drop-time GC
    // does not prove reclamation of cycles still rooted by its interpreter.
    engine: Engine,
    fuel_limit: u64,
    _slot: RealmSlot,
}

impl LumenVm {
    pub(super) fn new(fuel_limit: u64) -> Result<Self, JsBackendError> {
        let slot = RealmSlot::acquire()?;
        let mut engine = Engine::new();
        engine.set_can_block(false);
        // Trusted constant setup, before any caller script can capture these
        // capabilities. Do not install the runtime/CLI or a module loader.
        // This is defense in depth for fixtures, not an untrusted-code sandbox.
        engine.set_fuel(Some(1_000));
        let cleaned = engine.eval_value(
            "'use strict'; delete globalThis.$262; delete globalThis.ShadowRealm; \
             delete globalThis.Atomics; delete globalThis.SharedArrayBuffer;",
        );
        if !matches!(cleaned, Ok(Ok(Value::Bool(true)))) || engine.terminated().is_some() {
            return Err(JsBackendError::LumenSetupFailed);
        }
        engine.define_global("hostAdd", 2, |_, _, args| {
            let a = args.first().and_then(Value::as_num_opt);
            let b = args.get(1).and_then(Value::as_num_opt);
            Ok(fixture_add(a, b).map_or(Value::Undefined, Value::Num))
        });
        Ok(Self {
            engine,
            fuel_limit,
            _slot: slot,
        })
    }
}

impl VmBackend for LumenVm {
    fn eval(&mut self, source: &str) -> Result<(), JsError> {
        self.engine.set_fuel(Some(self.fuel_limit));
        // eval_value neither runs a checkpoint nor invokes page-controlled
        // completion/exception conversion. No JS value leaves this adapter.
        let result = self.engine.eval_value(source);
        match self.engine.terminated() {
            Some(Termination::FuelExhausted) => Err(JsError::FuelExhausted(self.fuel_limit)),
            Some(Termination::Interrupted) => Err(JsError::ScriptError("interrupted".into())),
            None => match result {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(_)) => Err(JsError::ScriptError("JavaScript exception".into())),
                Err(err) => Err(JsError::ScriptError(format!("parse: {}", err.message))),
            },
        }
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    // Each test runs on its own thread, so the thread-local slot
    // starts Free and the poisoned test cannot leak into others.
    #[test]
    fn clean_drop_frees_slot_for_next_realm() {
        let slot = RealmSlot::acquire().expect("first acquire");
        assert!(matches!(
            RealmSlot::acquire(),
            Err(JsBackendError::LumenAlreadyActive)
        ));
        drop(slot);
        let slot = RealmSlot::acquire().expect("re-acquire after clean drop");
        drop(slot);
    }

    #[test]
    fn panic_teardown_poisons_thread_fail_closed() {
        let outcome = std::panic::catch_unwind(|| {
            let _slot = RealmSlot::acquire().expect("acquire before panic");
            panic!("simulated engine panic during realm teardown");
        });
        assert!(outcome.is_err(), "panic must propagate to catch_unwind");
        // The slot dropped during unwind: this thread must refuse
        // further Lumen realms, not silently reuse thread-local state.
        assert!(matches!(
            RealmSlot::acquire(),
            Err(JsBackendError::LumenThreadPoisoned)
        ));
        // Still poisoned on a second attempt (not a one-shot error).
        assert!(matches!(
            RealmSlot::acquire(),
            Err(JsBackendError::LumenThreadPoisoned)
        ));
    }
}
