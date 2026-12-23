//! Internal VM boundary. `JsEngine` is the separate, richer page/DOM
//! contract. Experimenting with a VM here does not implement that contract.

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
    #[error("Lumen fixtures require the backend-lumen Cargo feature")]
    LumenNotBuilt,
    #[error("only one Lumen fixture runtime may be active per thread")]
    LumenAlreadyActive,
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

    pub(crate) fn bounded_context(fuel_limit: u64) -> Context {
        let mut context = Context::default();
        let limits = context.runtime_limits_mut();
        limits.set_loop_iteration_limit(fuel_limit);
        limits.set_recursion_limit(64);
        limits.set_stack_size_limit(MAX_JS_STACK_SIZE);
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

    fn fixture(fuel_limit: u64) -> Self {
        let mut context = Self::bounded_context(fuel_limit);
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
            .expect("registering fixture function on a fresh Boa context");
        Self::new(context, fuel_limit)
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
/// input returns `undefined` without coercion.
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
            JsBackend::Boa => Box::new(BoaVm::fixture(fuel_limit)),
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
