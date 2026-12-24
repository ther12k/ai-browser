//! Internal VM boundary. `JsEngine` is the separate, richer page/DOM
//! contract. Experimenting with a VM here does not implement that contract.

use std::rc::Rc;

use boa_engine::module::IdleModuleLoader;
use boa_engine::{js_string, Context, JsValue, NativeFunction, Source};

use crate::{JsError, MAX_JS_STACK_SIZE, MAX_SCRIPT_BYTES};

#[cfg(feature = "backend-lumen")]
mod lumen;

/// VM selection for [`FixtureRuntime`], not for page scripts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JsBackend {
    #[default]
    Boa,
    /// Requires the `backend-lumen` Cargo feature.
    Lumen,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JsBackendError {
    #[error("Boa fixture realm setup failed")]
    BoaSetupFailed,
    #[error("Lumen fixtures require the backend-lumen Cargo feature")]
    LumenNotBuilt,
    #[error("only one Lumen fixture runtime may be active per thread")]
    LumenAlreadyActive,
    #[error("Lumen fixture thread poisoned by panic teardown; refusing reuse")]
    LumenThreadPoisoned,
    #[error("Lumen fixture realm setup failed")]
    LumenSetupFailed,
}

pub(crate) trait VmBackend {
    /// Ignore completion values and leave engine jobs undrained. Fuel units
    /// are backend-specific; the common contract is a typed execution abort.
    fn eval(&mut self, source: &str) -> Result<(), JsError>;
}

pub(crate) fn check_script_size(source: &str) -> Result<(), JsError> {
    if source.len() > MAX_SCRIPT_BYTES {
        return Err(JsError::ResourceLimitExceeded(format!(
            "script of {} bytes exceeds {MAX_SCRIPT_BYTES}",
            source.len()
        )));
    }
    Ok(())
}

pub(crate) fn run_script(vm: &mut dyn VmBackend, source: &str) -> Result<(), JsError> {
    check_script_size(source)?;
    vm.eval(source)
}

pub(crate) struct BoaVm {
    pub(crate) context: Context,
    fuel_limit: u64,
}

impl BoaVm {
    pub(crate) fn new(context: Context, fuel_limit: u64) -> Self {
        Self {
            context,
            fuel_limit,
        }
    }

    pub(crate) fn fuel_limit(&self) -> u64 {
        self.fuel_limit
    }

    fn apply_limits(context: &mut Context, fuel_limit: u64) {
        let limits = context.runtime_limits_mut();
        limits.set_loop_iteration_limit(fuel_limit);
        limits.set_recursion_limit(64);
        limits.set_stack_size_limit(MAX_JS_STACK_SIZE);
    }

    pub(crate) fn bounded_context(fuel_limit: u64) -> Context {
        // Page path: keep Boa's default context and module loader unchanged.
        let mut context = Context::default();
        Self::apply_limits(&mut context, fuel_limit);
        context
    }

    pub(crate) fn eval_error(&self, err: boa_engine::JsError) -> JsError {
        // Do not run a page-defined getter or trust the wording of a JS throw
        // while classifying resource limits.
        if err.as_native().is_some_and(|err| err.is_runtime_limit()) {
            JsError::FuelExhausted(self.fuel_limit)
        } else {
            JsError::ScriptError(err.to_string())
        }
    }

    fn fixture(fuel_limit: u64) -> Result<Self, JsBackendError> {
        // Fixtures get no filesystem module loading: Boa's default context
        // installs a filesystem-backed SimpleModuleLoader, so build the
        // fixture context explicitly with the idle loader instead.
        let mut context = Context::builder()
            .module_loader(Rc::new(IdleModuleLoader))
            .build()
            .map_err(|_| JsBackendError::BoaSetupFailed)?;
        Self::apply_limits(&mut context, fuel_limit);
        context
            .register_global_builtin_callable(
                js_string!("hostAdd"),
                2,
                NativeFunction::from_fn_ptr(|_, args, _| {
                    let a = args.first().and_then(JsValue::as_number);
                    let b = args.get(1).and_then(JsValue::as_number);
                    Ok(fixture_add(a, b).map_or_else(JsValue::undefined, JsValue::from))
                }),
            )
            .map_err(|_| JsBackendError::BoaSetupFailed)?;
        Ok(Self::new(context, fuel_limit))
    }
}

impl VmBackend for BoaVm {
    fn eval(&mut self, source: &str) -> Result<(), JsError> {
        self.context
            .eval(Source::from_bytes(source))
            .map(|_| ())
            .map_err(|err| self.eval_error(err))
    }
}

fn fixture_add(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? + b?)
}

/// Persistent VM for **trusted, in-process test fixtures only**. There is no
/// `Document`, renderer config, IPC, or automatic fallback/replay here.
/// Neither engine provides a general deadline or a hard heap bound.
/// The only injected host function is `hostAdd(number, number)`; non-number
/// input returns `undefined` without coercion. Filesystem-backed module
/// loading is disabled for fixtures; this is still not a sandbox for
/// untrusted code.
///
/// To roll back, drop the entire runtime and construct a fresh Boa instance;
/// never replay a failed script in another VM.
#[must_use]
pub struct FixtureRuntime {
    backend: JsBackend,
    vm: Box<dyn VmBackend>,
}

impl FixtureRuntime {
    /// Choose a backend explicitly; [`JsBackend::default`] chooses Boa.
    /// Selection fails rather than silently running an unavailable backend.
    pub fn new(backend: JsBackend, fuel_limit: u64) -> Result<Self, JsBackendError> {
        let vm: Box<dyn VmBackend> = match backend {
            JsBackend::Boa => Box::new(BoaVm::fixture(fuel_limit)?),
            #[cfg(feature = "backend-lumen")]
            JsBackend::Lumen => Box::new(lumen::LumenVm::new(fuel_limit)?),
            #[cfg(not(feature = "backend-lumen"))]
            JsBackend::Lumen => return Err(JsBackendError::LumenNotBuilt),
        };
        Ok(Self { backend, vm })
    }

    pub fn backend(&self) -> JsBackend {
        self.backend
    }

    pub fn eval(&mut self, source: &str) -> Result<(), JsError> {
        run_script(self.vm.as_mut(), source)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use boa_engine::module::Referrer;

    use super::*;

    #[test]
    fn boa_fixture_disables_module_loading() {
        let mut vm = BoaVm::fixture(1_000).expect("Boa fixture must start");
        vm.eval("if (hostAdd(20, 22) !== 42) throw new Error('hostAdd');")
            .expect("fixture evaluation and hostAdd must still work");

        // Invoke the installed loader directly: an undrained dynamic-import
        // promise would not prove rejection. The idle loader's exact
        // disabled-resolution error distinguishes it from the filesystem
        // loader's relative-path / could-not-open errors, so this fails on
        // the old Context::default() fixture and passes with IdleModuleLoader.
        let loader = vm.context.module_loader();
        let referrer = Referrer::Realm(vm.context.realm().clone());
        let outcome: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
        let finish = Rc::clone(&outcome);
        loader.load_imported_module(
            referrer,
            js_string!("./fixture-module.js"),
            Box::new(move |result, _context| {
                *finish.borrow_mut() = Some(result.map(|_| ()).map_err(|err| err.to_string()));
            }),
            &mut vm.context,
        );
        let outcome = outcome
            .borrow_mut()
            .take()
            .expect("loader must finish synchronously");
        let err = outcome.expect_err("fixture module loading must be rejected");
        assert!(
            err.contains("module resolution is disabled for this context"),
            "expected disabled module resolution, got: {err}"
        );
    }
}
