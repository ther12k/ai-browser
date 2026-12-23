use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;

use ::lumen::embed::Value;
use ::lumen::{Engine, Termination};

use super::{fixture_add, JsBackendError, VmBackend};
use crate::JsError;

thread_local! {
    // At this pin the GC and Symbol.for registry are thread-local, not
    // engine-local. Do not interleave independent fixture realms on one thread.
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

struct RealmSlot(PhantomData<Rc<()>>);

impl RealmSlot {
    fn acquire() -> Result<Self, JsBackendError> {
        if ACTIVE.with(|active| active.replace(true)) {
            return Err(JsBackendError::LumenAlreadyActive);
        }
        Ok(Self(PhantomData))
    }
}

impl Drop for RealmSlot {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.set(false));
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
