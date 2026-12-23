//! Sandboxed JavaScript execution for one tab document.
//!
//! # Host-owned boundary (PR #70 amendment)
//!
//! The host — never this crate — is the sole authority for policy,
//! taint, epoch, and reference tables:
//!
//! - **Policy**: `ai_bridge::policy::PolicyEngine` decides whether an
//!   AI action or navigation is allowed. This crate receives no
//!   `PolicyEngine` handle and makes no allow/deny decision; the
//!   `requested_navigation` in [`EventDispatchReport`] is a *report*
//!   of what the page asked for, and `tab_renderer` / the shell
//!   decide whether to honour it (scheme checks, policy gate).
//! - **Taint**: `layout::taint_filter::TaintFilterConfig` and the
//!   semantic extractor decide what page text is honest enough to
//!   expose to the model. This crate never sees taint configuration
//!   or `TaintedText` and cannot mark content trusted.
//! - **Epoch**: `DomEpoch` is owned and advanced only by
//!   `tab_renderer` (`RendererState::relayout_and_commit`) after it
//!   observes a mutation report. This crate holds no epoch value and
//!   cannot advance, rewind, or forge one; it only reports
//!   `dom_mutated`.
//! - **Reference tables**: the `AgentNodeId` -> `DomNodeId` mapping
//!   (`agent_index` / `next_agent_id`) is private to
//!   `dom_css::Document`. This crate resolves a host-supplied
//!   [`SyntheticEvent`] target through `Document::lookup_agent_node`
//!   — a read-only lookup in the host-owned table — and cannot mint,
//!   remap, or enumerate agent ids.
//!
//! The engine's whole input is a host-owned `&mut Document` plus a
//! script or synthetic event; its whole output is a mutation flag /
//! [`EventDispatchReport`]. Keeping the boundary this narrow is what
//! lets the Boa implementation sit behind [`JsEngine`] without any
//! policy, taint, epoch, or ref-table authority leaking into the
//! engine. (One deliberate mirror, not a decision: form
//! serialization excludes password fields, matching the host policy
//! invariant in `dom_css::Document::form_submission`; it can only ever
//! *withhold* data from a reported URL, never authorize anything.)

//! # Resource caps — what is and is not capped
//!
//! Boa 0.20's `RuntimeLimits` exposes exactly three limits — loop
//! iterations, recursion, and VM stack size — and **no heap limit**
//! (verified in the `boa_engine-0.20.0` registry source,
//! `src/vm/runtime_limits.rs`). So there is no honest way to cap
//! Boa's heap directly from here: a script can still allocate heap
//! (e.g. repeated string concatenation) as long as it stays inside
//! the loop/recursion fuel. The tab process sandbox, not this
//! crate, is the mitigation for that residual risk.
//!
//! What this crate does cap, deterministically at its boundary, is
//! every unbounded *input/registry* a page controls: script source
//! size ([`MAX_SCRIPT_BYTES`]), the microtask queue
//! ([`MAX_MICROTASK_QUEUE_LEN`] / [`MAX_MICROTASK_TOTAL_BYTES`]),
//! and the `addEventListener` registry ([`MAX_LISTENERS`]). The
//! loop-iteration fuel, the recursion limit of 64, and the pinned
//! VM stack size ([`MAX_JS_STACK_SIZE`], Boa's own default, set
//! explicitly so an engine upgrade cannot silently raise it) bound
//! execution. All caps are generous relative to real pages and to
//! the existing test suite; exceeding one is a typed
//! [`JsError::ResourceLimitExceeded`] (or, for listener
//! registration, a dropped registration — the same safe no-op as a
//! non-callable callback), never a panic or a hang.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use boa_engine::property::Attribute;
use boa_engine::{js_string, Context, JsNativeErrorKind, JsValue, Source};
use dom_css::{Document, DomNodeId};
use ipc_proto::types::AgentNodeId;

mod bridge;
mod dataset;
mod document;
mod element;
mod events;
mod history;
/// SPIKE ONLY, default off: Lumen backend evaluation behind the
/// `backend-lumen` feature. Not wired into the shipped path.
#[cfg(feature = "backend-lumen")]
pub mod lumen_spike;
#[cfg(test)]
mod tests;

use bridge::{DocBindingGuard, HostBridge};
use document::build_document_object;
use element::build_element_object;

/// Max bytes of one script source accepted by `eval_script` /
/// inline handlers (1 MiB). Real inline scripts are far smaller;
/// the cap only stops a page from making the renderer parse/copy
/// unbounded source. Rejected before any evaluation.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;
/// Max queued microtasks. The queue is drained on every synthetic
/// dispatch, so a legitimate queue is tiny; this bounds growth if
/// a caller enqueues without draining.
pub const MAX_MICROTASK_QUEUE_LEN: usize = 1024;
/// Max total bytes of queued microtask scripts (1 MiB), so the
/// queue-length cap cannot be bypassed with a few huge scripts.
pub const MAX_MICROTASK_TOTAL_BYTES: usize = 1024 * 1024;
/// Max live `addEventListener` registrations per document, across
/// all nodes/event types. Registrations past the cap are dropped
/// (safe no-op, like a non-callable callback); `removeEventListener`
/// and navigation reset free capacity.
pub const MAX_LISTENERS: usize = 8192;
/// Boa VM stack-size limit, pinned to Boa 0.20's own default
/// (10 * 1024) so it is explicit and cannot drift on upgrade.
pub const MAX_JS_STACK_SIZE: usize = 1024 * 10;
/// Max serialized `history.pushState` state (ADR-0088):
/// 64KiB of JSON, hard-deny above, never logged or sent
/// over IPC.
pub const MAX_HISTORY_STATE_BYTES: usize = 64 * 1024;
/// Max serialized push/replace URL length (ADR-0088).
pub use ipc_proto::messages::MAX_HISTORY_URL_BYTES;
/// Max session-history entries (ADR-0088); the host evicts
/// the oldest non-current entries past the cap.
pub const MAX_HISTORY_ENTRIES: usize = 100;
/// Max queued push/replace requests before the host
/// commits (ADR-0088); excess calls throw instead of
/// growing renderer memory unboundedly within one action.
pub const MAX_HISTORY_REQUESTS: usize = 32;

/// One history mutation the page asked for: a
/// `history.pushState` / `replaceState` call (ADR-0088)
/// or a `location.hash` fragment set (ADR-0091,
/// `fragment: true`, `replace: false`, state carried
/// unchanged). The absolute same-origin URL and the
/// serialized state JSON (`None` = `null`). A report,
/// like `requested_navigation`: the host re-validates
/// origin, scheme, userinfo, fragment-only shape, and
/// caps against the live document before committing the
/// entry. `Debug` redacts the state (length only) so a
/// stray log of a report can never leak page state.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryPushRequest {
    pub url: String,
    pub state: Option<String>,
    pub replace: bool,
    /// Fragment-only entry from `location.hash`
    /// (ADR-0091): the host preserves the current
    /// entry's state + state_origin and dispatches
    /// `hashchange` after committing. Push/replaceState
    /// never set this and never fire `hashchange`.
    pub fragment: bool,
}

impl std::fmt::Debug for HistoryPushRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryPushRequest")
            .field("url", &self.url)
            .field("state_bytes", &self.state.as_ref().map(|s| s.len()))
            .field("replace", &self.replace)
            .field("fragment", &self.fragment)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JsError {
    #[error("script resource limit exceeded: {0}")]
    ResourceLimitExceeded(String),
    #[error("script exceeded instruction fuel budget ({0})")]
    FuelExhausted(u64),
    #[error("synthetic event target node #{0} not found")]
    TargetNotFound(u32),
    #[error("script error: {0}")]
    ScriptError(String),
}

#[derive(Debug, Clone)]
pub enum SyntheticEvent {
    Click {
        target: AgentNodeId,
    },
    Input {
        target: AgentNodeId,
        new_value: String,
    },
    Submit {
        target: AgentNodeId,
    },
    Focus {
        target: AgentNodeId,
    },
    /// Focus leaves the target (ADR-0073): clears the
    /// focused flag and fires `blur` handlers. The host
    /// dispatches this before focusing the next control,
    /// so handlers observe blur(old) -> focus(new) ->
    /// click/input -> change.
    Blur {
        target: AgentNodeId,
    },
    /// Committed value change (ADR-0073): fires `change`
    /// handlers after an `Input` dispatch. No value is
    /// carried — the field already holds it.
    Change {
        target: AgentNodeId,
    },
    /// Keyboard keydown on the focused target (ADR-0081):
    /// bubbles like click, carries `key`/`shiftKey`, and
    /// `preventDefault()` cancels the host default action
    /// (focus move / activation / submit / dismiss).
    /// Fire `input`/`change` without setting a value
    /// (checkbox/radio toggle, ADR-0081): the checked
    /// state already changed as the click default action.
    Notify {
        target: AgentNodeId,
        event: &'static str,
    },
    KeyDown {
        target: AgentNodeId,
        key: &'static str,
        shift: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub struct EventDispatchReport {
    pub dom_mutated: bool,
    pub requested_navigation: Option<String>,
    /// A form POST the page asked to submit
    /// (ADR-0085): the exact submission from the
    /// shared `dom_css` builder — bare action plus
    /// encoded urlencoded body. A report, like
    /// `requested_navigation`: the host re-checks
    /// the submitted identity against the
    /// policy-evaluated form and the navigation
    /// gate before sending. Over-cap bodies report
    /// `body: None` and must never be sent.
    pub requested_form_post: Option<dom_css::FormSubmission>,
    /// The `requested_navigation` came from a form GET
    /// submission, not a link (ADR-0091): a form
    /// submission to the current URL ± fragment still
    /// fetches (it is a server round-trip), while a
    /// fragment-only link click commits a same-document
    /// entry with `hashchange` and no fetch. The host
    /// must never confuse the two.
    pub requested_navigation_is_form: bool,
    /// A listener called `preventDefault()` during this
    /// dispatch (ADR-0073). The host reads it to decide
    /// whether the click's remaining default actions
    /// (submit-button form submission) still run; link
    /// navigation and checkbox toggling already honour
    /// it inside the click dispatch itself.
    pub default_prevented: bool,
    /// `history.pushState` / `replaceState` /
    /// `location.hash` calls made during this dispatch,
    /// in call order (ADR-0088/0091). The host drains
    /// the authoritative queue via
    /// `take_history_requests` and re-validates each
    /// request before committing; this copy exists so
    /// dispatch callers/tests can see what was asked.
    pub requested_history_push: Vec<HistoryPushRequest>,
    /// A page-initiated `history.back()` / `forward()`
    /// queued during this dispatch (ADR-0091):
    /// direction only, single pending slot. The host
    /// drains the authoritative slot via
    /// `take_pending_page_request` after the commit and
    /// the shell policy-gates the peeked target; this
    /// copy exists so dispatch callers/tests can see
    /// what was asked. Never a synchronous cursor move.
    pub requested_traversal: Option<ipc_proto::messages::HistoryDirection>,
    /// `location.assign` or `location.href` won the shared pending slot.
    pub requested_page_navigation: Option<PageNavigationRequest>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct PageNavigationRequest {
    pub kind: ipc_proto::messages::PageNavigationKind,
    pub url: String,
}

impl std::fmt::Debug for PageNavigationRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageNavigationRequest")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingPageRequest {
    Traversal(ipc_proto::messages::HistoryDirection),
    Navigation(PageNavigationRequest),
}

/// The host-facing JavaScript engine surface.
///
/// `tab_renderer` holds a `Box<dyn JsEngine>` so the concrete engine
/// (currently Boa, via [`JsRuntime`]) can be swapped without touching
/// host code. The trait deliberately exposes only document-in /
/// report-out operations — no policy, taint, epoch, or ref-table
/// handles cross it (see the module-level host-owned boundary docs).
/// [`JsRuntime`] keeps its inherent methods with identical
/// signatures; this impl delegates to them, so behavior is unchanged
/// whichever surface a caller uses.
pub trait JsEngine {
    /// Evaluate `source` against `doc`; `Ok(dom_mutated)`.
    fn eval_script(&mut self, doc: &mut Document, source: &str) -> Result<bool, JsError>;
    /// Dispatch a host-originated synthetic event; returns the
    /// mutation / requested-navigation report for the host to judge.
    fn dispatch_synthetic_event(
        &mut self,
        doc: &mut Document,
        event: SyntheticEvent,
    ) -> Result<EventDispatchReport, JsError>;
    /// Drop all per-document JS state before a navigation.
    fn reset_for_navigation(&mut self);
    /// Queue a microtask script for the next drain. Rejected with
    /// [`JsError::ResourceLimitExceeded`] past the queue caps.
    fn enqueue_microtask(&mut self, script: String) -> Result<(), JsError>;
    /// Drain queued microtasks; returns how many ran.
    fn drain_microtasks(&mut self) -> Result<usize, JsError>;
    /// Host sync of the authoritative history snapshot
    /// (ADR-0088) after navigation/traversal/refusal.
    fn set_history_snapshot(
        &mut self,
        url: &str,
        state: Option<&str>,
        length: usize,
        cursor: usize,
    );
    /// Drain queued push/replace/fragment requests
    /// (ADR-0088/0091).
    fn take_history_requests(&mut self) -> Vec<HistoryPushRequest>;
    /// Drain the single queued page request, if any.
    fn take_pending_page_request(&mut self) -> Option<PendingPageRequest>;
    /// Dispatch `popstate` after a same-document
    /// traversal commit, then `hashchange` when the
    /// fragment changed (ADR-0088/0091).
    fn dispatch_popstate(
        &mut self,
        doc: &mut Document,
        state: Option<&str>,
        hashchange: Option<(&str, &str)>,
    ) -> EventDispatchReport;
    /// Dispatch `hashchange` after a fragment-only
    /// entry commit (ADR-0091).
    fn dispatch_hashchange(
        &mut self,
        doc: &mut Document,
        old_url: &str,
        new_url: &str,
    ) -> EventDispatchReport;
}

impl JsEngine for JsRuntime {
    fn eval_script(&mut self, doc: &mut Document, source: &str) -> Result<bool, JsError> {
        JsRuntime::eval_script(self, doc, source)
    }

    fn dispatch_synthetic_event(
        &mut self,
        doc: &mut Document,
        event: SyntheticEvent,
    ) -> Result<EventDispatchReport, JsError> {
        JsRuntime::dispatch_synthetic_event(self, doc, event)
    }

    fn reset_for_navigation(&mut self) {
        JsRuntime::reset_for_navigation(self);
    }

    fn enqueue_microtask(&mut self, script: String) -> Result<(), JsError> {
        JsRuntime::enqueue_microtask(self, script)
    }

    fn drain_microtasks(&mut self) -> Result<usize, JsError> {
        JsRuntime::drain_microtasks(self)
    }

    fn set_history_snapshot(
        &mut self,
        url: &str,
        state: Option<&str>,
        length: usize,
        cursor: usize,
    ) {
        JsRuntime::set_history_snapshot(self, url, state, length, cursor);
    }

    fn take_history_requests(&mut self) -> Vec<HistoryPushRequest> {
        JsRuntime::take_history_requests(self)
    }

    fn take_pending_page_request(&mut self) -> Option<PendingPageRequest> {
        JsRuntime::take_pending_page_request(self)
    }

    fn dispatch_popstate(
        &mut self,
        doc: &mut Document,
        state: Option<&str>,
        hashchange: Option<(&str, &str)>,
    ) -> EventDispatchReport {
        JsRuntime::dispatch_popstate(self, doc, state, hashchange)
    }

    fn dispatch_hashchange(
        &mut self,
        doc: &mut Document,
        old_url: &str,
        new_url: &str,
    ) -> EventDispatchReport {
        JsRuntime::dispatch_hashchange(self, doc, old_url, new_url)
    }
}

/// Fuel-metered JavaScript runtime backed by the pure-Rust Boa engine.
///
/// Scripts run only inside tab_renderer's sandbox. The runtime owns one
/// persistent per-document Boa [`Context`]: functions and variables
/// defined by a page's `<script>` blocks survive into later scripts and
/// onclick handlers on the same document. Every eval applies a
/// loop-iteration limit (the runtime's fuel budget) and a recursion
/// limit of 64, so a hostile or broken script can abort with
/// [`JsError::FuelExhausted`] but can never hang or stack-overflow the
/// renderer, and can never reach the shell. [`JsRuntime::reset_for_navigation`]
/// replaces the context on navigation, so no JS globals leak across
/// navigations or origins.
pub struct JsRuntime {
    fuel_limit: u64,
    // Declared before `bridge`: struct fields drop in declaration order,
    // so the `Context` — whose host closures reference the bridge — is
    // always dropped before the bridge it points at.
    context: Context,
    bridge: Rc<HostBridge>,
    microtasks: VecDeque<String>,
    microtask_bytes: usize,
}

impl JsRuntime {
    pub fn new(fuel_limit: u64) -> Self {
        let bridge = Rc::new(HostBridge {
            doc: Cell::new(std::ptr::null_mut()),
            mutated: Cell::new(false),
            listeners: RefCell::new(HashMap::new()),
            listener_count: Cell::new(0),
            next_listener_id: Cell::new(0),
            default_prevented: Cell::new(false),
            propagation_stopped: Cell::new(false),
            immediate_propagation_stopped: Cell::new(false),
            proxy_ctor: RefCell::new(None),
            history_url: RefCell::new(None),
            history_state: RefCell::new(None),
            history_length: Cell::new(1),
            history_cursor: Cell::new(0),
            pending_history: RefCell::new(Vec::new()),
            window_listeners: RefCell::new(Vec::new()),
            window_onpopstate: RefCell::new(None),
            window_onhashchange: RefCell::new(None),
            history_event_budget: Cell::new(None),
            pending_page_request: RefCell::new(None),
            json_object: RefCell::new(None),
            json_stringify: RefCell::new(None),
            json_parse: RefCell::new(None),
        });
        let context = Self::build_context(fuel_limit, &bridge);
        Self {
            fuel_limit,
            context,
            bridge,
            microtasks: VecDeque::new(),
            microtask_bytes: 0,
        }
    }

    /// Builds a fresh Boa `Context` with the fuel/recursion limits
    /// applied and the `document` host object registered once. Called by
    /// `new` and by `reset_for_navigation`.
    fn build_context(fuel_limit: u64, bridge: &Rc<HostBridge>) -> Context {
        let mut context = Context::default();
        context
            .runtime_limits_mut()
            .set_loop_iteration_limit(fuel_limit);
        context.runtime_limits_mut().set_recursion_limit(64);
        context
            .runtime_limits_mut()
            .set_stack_size_limit(MAX_JS_STACK_SIZE);
        // Capture the intrinsic `Proxy` constructor before any
        // page script can overwrite the global (Task 48); the
        // `dataset` getter builds its proxy through this handle.
        // A fresh context always has the intrinsic, so a failed
        // read simply leaves the slot empty and the getter falls
        // back to a plain object.
        *bridge.proxy_ctor.borrow_mut() = context
            .global_object()
            .get(js_string!("Proxy"), &mut context)
            .ok()
            .and_then(|v| v.as_object().cloned());
        // Capture intrinsic JSON before page script can
        // overwrite it (ADR-0088 state serialization).
        if let Ok(json) = context
            .global_object()
            .get(js_string!("JSON"), &mut context)
        {
            if let Some(json_obj) = json.as_object().cloned() {
                *bridge.json_stringify.borrow_mut() = json_obj
                    .get(js_string!("stringify"), &mut context)
                    .ok()
                    .and_then(|v| v.as_object().cloned());
                *bridge.json_parse.borrow_mut() = json_obj
                    .get(js_string!("parse"), &mut context)
                    .ok()
                    .and_then(|v| v.as_object().cloned());
                *bridge.json_object.borrow_mut() = Some(json_obj);
            }
        }
        let document = build_document_object(&mut context, Rc::as_ptr(bridge));
        let history = history::build_history_object(&mut context, Rc::as_ptr(bridge));
        let location = history::build_location_object(&mut context, Rc::as_ptr(bridge));
        let window = history::build_window_object(
            &mut context,
            Rc::as_ptr(bridge),
            document.clone(),
            history.clone(),
            location.clone(),
        );
        // Registering a property on a freshly built context cannot fail
        // in practice; there is no caller that could recover from it.
        context
            .register_global_property(js_string!("document"), document, Attribute::all())
            .expect("registering the document host object on a fresh context");
        context
            .register_global_property(js_string!("history"), history, Attribute::all())
            .expect("registering the history host object on a fresh context");
        context
            .register_global_property(js_string!("location"), location, Attribute::all())
            .expect("registering the location host object on a fresh context");
        context
            .register_global_property(js_string!("window"), window, Attribute::all())
            .expect("registering the window host object on a fresh context");
        // Bare `addEventListener('popstate', ...)` is the
        // common SPA spelling; it registers on window
        // (hashchange likewise, ADR-0091).
        let add = history::build_window_add_event_listener(Rc::as_ptr(bridge));
        let add_fn = boa_engine::object::FunctionObjectBuilder::new(context.realm(), add)
            .name(js_string!("addEventListener"))
            .length(2)
            .constructor(false)
            .build();
        context
            .register_global_property(js_string!("addEventListener"), add_fn, Attribute::all())
            .expect("registering addEventListener on a fresh context");
        let remove = history::build_window_remove_event_listener(Rc::as_ptr(bridge));
        let remove_fn = boa_engine::object::FunctionObjectBuilder::new(context.realm(), remove)
            .name(js_string!("removeEventListener"))
            .length(2)
            .constructor(false)
            .build();
        context
            .register_global_property(
                js_string!("removeEventListener"),
                remove_fn,
                Attribute::all(),
            )
            .expect("registering removeEventListener on a fresh context");
        context
    }

    /// Replaces the persistent `Context` with a fresh one and clears any
    /// queued microtasks, so no JS globals can leak across navigations
    /// or origins. Dropping the old `Context` also drops its Boa job
    /// queue. The bridge slot is cleared too, so no stale document
    /// pointer survives the reset.
    pub fn reset_for_navigation(&mut self) {
        self.microtasks.clear();
        self.microtask_bytes = 0;
        self.bridge.doc.set(std::ptr::null_mut());
        self.bridge.mutated.set(false);
        // Drop every registered listener with the old context: the
        // `JsObject` handles belong to the replaced `Context`, and no
        // callback may leak across navigations or origins.
        self.bridge.listeners.borrow_mut().clear();
        self.bridge.window_listeners.borrow_mut().clear();
        *self.bridge.window_onpopstate.borrow_mut() = None;
        *self.bridge.window_onhashchange.borrow_mut() = None;
        self.bridge.pending_history.borrow_mut().clear();
        // A traversal queued by the leaving document must
        // never fire against the next one (ADR-0091).
        self.bridge.pending_page_request.take();
        *self.bridge.history_url.borrow_mut() = None;
        *self.bridge.history_state.borrow_mut() = None;
        self.bridge.history_event_budget.set(None);
        self.bridge.listener_count.set(0);
        self.context = Self::build_context(self.fuel_limit, &self.bridge);
    }

    /// Queues a microtask, enforcing [`MAX_MICROTASK_QUEUE_LEN`]
    /// and [`MAX_MICROTASK_TOTAL_BYTES`]. A rejected script is not
    /// queued; already-queued tasks are untouched.
    pub fn enqueue_microtask(&mut self, script: String) -> Result<(), JsError> {
        if self.microtasks.len() >= MAX_MICROTASK_QUEUE_LEN {
            return Err(JsError::ResourceLimitExceeded(format!(
                "microtask queue length {} would exceed {MAX_MICROTASK_QUEUE_LEN}",
                self.microtasks.len() + 1
            )));
        }
        let total = self.microtask_bytes.saturating_add(script.len());
        if total > MAX_MICROTASK_TOTAL_BYTES {
            return Err(JsError::ResourceLimitExceeded(format!(
                "microtask queue bytes {total} would exceed {MAX_MICROTASK_TOTAL_BYTES}"
            )));
        }
        self.microtask_bytes = total;
        self.microtasks.push_back(script);
        Ok(())
    }

    pub fn drain_microtasks(&mut self) -> Result<usize, JsError> {
        let mut executed = 0usize;
        let mut fuel_used = 0u64;
        while let Some(task) = self.microtasks.pop_front() {
            self.microtask_bytes = self.microtask_bytes.saturating_sub(task.len());
            fuel_used += task.len() as u64 + 1;
            if fuel_used > self.fuel_limit {
                return Err(JsError::FuelExhausted(self.fuel_limit));
            }
            executed += 1;
        }
        Ok(executed)
    }

    /// Evaluates `source` against `doc` in the persistent per-document
    /// sandboxed Boa context, so globals defined by earlier scripts on
    /// the same document (functions, `let`/`var` bindings) are visible
    /// here and in later onclick handlers.
    ///
    /// Returns `Ok(dom_mutated)`: whether any `document` host call mutated
    /// the DOM. A script that exceeds the loop-iteration or recursion limit
    /// fails with [`JsError::FuelExhausted`]; any other script error is
    /// reported as [`JsError::ScriptError`]. The runtime stays usable
    /// after a fuel abort: the loop counter is per-frame, and the RAII
    /// guard below always clears the bound document pointer.
    pub fn eval_script(&mut self, doc: &mut Document, source: &str) -> Result<bool, JsError> {
        Self::check_script_size(source)?;
        // Bind the active document for the duration of this synchronous
        // eval. The guard clears the pointer when it drops, even if the
        // script errors or panics, so the persistent Context never
        // retains a pointer to a `Document` that may have moved or been
        // dropped.
        let _guard = DocBindingGuard::bind(&self.bridge, doc as *mut Document);
        self.bridge.mutated.set(false);

        match self.context.eval(Source::from_bytes(source)) {
            Ok(_) => Ok(self.bridge.mutated.get()),
            Err(err) => Err(Self::map_eval_error(
                &mut self.context,
                self.fuel_limit,
                err,
            )),
        }
    }

    /// Rejects oversized script source before Boa parses or runs
    /// any of it, so an over-cap script has zero side effects.
    fn check_script_size(source: &str) -> Result<(), JsError> {
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(JsError::ResourceLimitExceeded(format!(
                "script of {} bytes exceeds {MAX_SCRIPT_BYTES}",
                source.len()
            )));
        }
        Ok(())
    }

    /// Classifies a Boa eval/call error exactly as `eval_script` does:
    /// runtime-limit errors (loop/recursion fuel) become
    /// [`JsError::FuelExhausted`]; anything else becomes
    /// [`JsError::ScriptError`]. Shared by `eval_script` and
    /// `eval_inline_handler` so the two paths can never drift apart.
    fn map_eval_error(context: &mut Context, fuel_limit: u64, err: boa_engine::JsError) -> JsError {
        let is_runtime_limit = err
            .try_native(context)
            .map(|native| native.kind == JsNativeErrorKind::RuntimeLimit)
            .unwrap_or(false)
            || format!("{err}").contains("Maximum loop iteration limit")
            || format!("{err}").contains("Maximum recursion limit");
        if is_runtime_limit {
            JsError::FuelExhausted(fuel_limit)
        } else {
            JsError::ScriptError(format!("{err}"))
        }
    }

    /// Evaluates an inline `onclick` / `onsubmit` attribute string with
    /// `this` bound to the element handle for `target` — the browser
    /// semantics `this.getAttribute(...)` / `this.setAttribute(...)`
    /// rely on. The snippet is wrapped as `(function() { <code> })`
    /// and invoked via `.call(&target_handle, &[], ...)`, with the
    /// bridge's document pointer bound by `DocBindingGuard` (as in
    /// `eval_script`) so DOM mutations inside the handler set
    /// `report.dom_mutated`. Errors are classified exactly like
    /// `eval_script` errors; callers swallow them so a broken inline
    /// handler never fails the dispatch or crashes the renderer.
    ///
    /// Wrapping also makes `var` declarations in the handler
    /// function-scoped (as in a real handler function) and makes a
    /// top-level `return` in the snippet legal, where a bare
    /// `eval_script` would reject it as a syntax error.
    fn eval_inline_handler(
        &mut self,
        doc: &mut Document,
        target: DomNodeId,
        code: &str,
    ) -> Result<bool, JsError> {
        Self::check_script_size(code)?;
        let _guard = DocBindingGuard::bind(&self.bridge, doc as *mut Document);
        self.bridge.mutated.set(false);
        let target_handle =
            build_element_object(&mut self.context, Rc::as_ptr(&self.bridge), target);
        let wrapped = format!("(function() {{ {code} }})");
        let func_value = match self.context.eval(Source::from_bytes(wrapped.as_bytes())) {
            Ok(value) => value,
            Err(err) => {
                return Err(Self::map_eval_error(
                    &mut self.context,
                    self.fuel_limit,
                    err,
                ));
            }
        };
        let Some(func) = func_value.as_object() else {
            return Err(JsError::ScriptError(
                "inline handler did not evaluate to a function".to_string(),
            ));
        };
        match func.call(&JsValue::from(target_handle), &[], &mut self.context) {
            Ok(_) => Ok(self.bridge.mutated.get()),
            Err(err) => Err(Self::map_eval_error(
                &mut self.context,
                self.fuel_limit,
                err,
            )),
        }
    }

    /// Dispatches a synthetic DOM event originating from `PerformAction` or human input.
    pub fn dispatch_synthetic_event(
        &mut self,
        doc: &mut Document,
        event: SyntheticEvent,
    ) -> Result<EventDispatchReport, JsError> {
        let mut report = EventDispatchReport::default();
        let pending_before = self.bridge.pending_history.borrow().len();
        // A fresh dispatch starts with no flags set: a
        // `preventDefault()` / `stopPropagation()` /
        // `stopImmediatePropagation()` from an earlier dispatch must
        // never leak into this one.
        self.bridge.default_prevented.set(false);
        self.bridge.propagation_stopped.set(false);
        self.bridge.immediate_propagation_stopped.set(false);

        match event {
            SyntheticEvent::Click { target } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                // The bubble path (target → parent → … → root) is
                // computed before any handler runs: a listener that
                // detaches a node must not change the path
                // mid-dispatch (browsers snapshot the event path
                // at dispatch time too). The walk is capped at the
                // node count so a corrupted parent cycle can never
                // loop forever. (Task 23.)
                let mut chain = vec![dom_id];
                let mut cursor = doc.get(dom_id).parent;
                while let Some(id) = cursor {
                    if chain.len() > doc.nodes.len() {
                        break;
                    }
                    chain.push(id);
                    cursor = doc.get(id).parent;
                }
                // Find the activation target from the bubble path
                // (Task 24): the nearest <a> with an href, starting
                // at the clicked node — so a click on a descendant
                // inside a link (e.g. a <span> inside
                // <a href="/next">) navigates to the link's href.
                // Previously only the directly clicked node's
                // href was used, so a click on the span
                // navigated nowhere. Only the TARGET is fixed here;
                // its href is resolved after dispatch below, so the
                // report carries the href as a listener left it
                // (Review 1/3 P2, PR #6) — the host re-checks it
                // against the policy-evaluated destination before
                // fetching for agent actions (ADR-0086); human
                // takeover honours the current value.
                let mut activation_anchor: Option<DomNodeId> = None;
                for node in &chain {
                    if let dom_css::NodeKind::Element { tag, attrs, .. } = &doc.get(*node).kind {
                        if tag == "a" && attrs.contains_key("href") {
                            activation_anchor = Some(*node);
                            break;
                        }
                    }
                }
                // Inline onclick handler: run it in the sandboxed engine
                // with `this` bound to the clicked element's handle, and
                // fold its mutation result into the report. A broken or
                // hostile handler must never fail the click dispatch or crash
                // the renderer, so its error is swallowed here.
                if let Some(onclick) = doc.get_attribute(dom_id, "onclick") {
                    if let Ok(mutated) = self.eval_inline_handler(doc, dom_id, &onclick) {
                        report.dom_mutated = report.dom_mutated || mutated;
                    }
                }
                // Registered "click" listeners, target first and
                // then each ancestor up to the root (bubbling, Task
                // 23), in registration order per node. A listener
                // that calls `stopPropagation()` lets the remaining
                // listeners on the current node finish, then stops
                // the walk; `stopImmediatePropagation()` also ends
                // the current node's remaining listeners (handled
                // inside `invoke_listeners`). `event.target` stays
                // the original node throughout; `event.currentTarget`
                // is the node whose listeners are running now.
                // The inline onclick above stays target-only.
                for node in chain {
                    if self.invoke_listeners(doc, node, "click", dom_id) {
                        report.dom_mutated = true;
                    }
                    if self.bridge.propagation_stopped.get() {
                        break;
                    }
                }
                // Apply the default <a href> navigation, unless a
                // listener called `event.preventDefault()` on the
                // target or any ancestor. The href is read from the
                // activation target NOW, not from the pre-dispatch
                // scan: a listener may have updated it during
                // dispatch, and the uncanceled default action must
                // use the current value (Review 1/3 P2, PR #6). If
                // the href is gone by now, there is no navigation.
                // The anchor node stays readable in the arena even
                // if a listener detached it, so the target stays
                // fixed as resolved above.
                if !self.bridge.default_prevented.get() {
                    if let Some(anchor) = activation_anchor {
                        if let dom_css::NodeKind::Element { attrs, .. } = &doc.get(anchor).kind {
                            if let Some(href) = attrs.get("href") {
                                report.requested_navigation = Some(href.clone());
                            }
                        }
                    }
                }
                // The checked change is the click's default
                // action too: a listener that called
                // `preventDefault()` cancels it, so a canceled
                // click leaves `checked` unchanged (Review 1/3
                // P1, PR #6). Checkbox toggles; radio selects
                // exclusively within its form/name group and
                // clicking the selected radio keeps it checked
                // (issue #62). Radios without a name form their
                // own group; group scope is the enclosing form
                // (or the whole document when formless).
                if !self.bridge.default_prevented.get() {
                    let input_type = doc
                        .get_attribute(dom_id, "type")
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if input_type == "radio" && doc.get(dom_id).checked.is_some() {
                        let name = doc.get_attribute(dom_id, "name");
                        // Tree root of a node (PR #69 review P2):
                        // radio groups are same-tree only, so a
                        // retained detached radio never interacts
                        // with connected ones.
                        let tree_root = |doc: &Document, mut cur: DomNodeId| {
                            for _ in 0..=doc.nodes.len() {
                                match doc.get(cur).parent {
                                    Some(parent) => cur = parent,
                                    None => return cur,
                                }
                            }
                            cur
                        };
                        // Form owner: explicit `form="id"`
                        // association wins, else nearest ancestor
                        // form, else none (HTML radio group rule).
                        let form_of = |doc: &Document, id: DomNodeId| {
                            if let Some(form_id) = doc.get_attribute(id, "form") {
                                if let Some(owner) = doc.get_element_by_id(&form_id) {
                                    if matches!(
                                        &doc.get(owner).kind,
                                        dom_css::NodeKind::Element { tag, .. }
                                            if tag == "form"
                                    ) {
                                        return Some(owner);
                                    }
                                }
                                return None;
                            }
                            let mut cur = id;
                            for _ in 0..=doc.nodes.len() {
                                match doc.get(cur).parent {
                                    Some(parent) => {
                                        if matches!(
                                            &doc.get(parent).kind,
                                            dom_css::NodeKind::Element { tag, .. }
                                                if tag == "form"
                                        ) {
                                            return Some(parent);
                                        }
                                        cur = parent;
                                    }
                                    None => return None,
                                }
                            }
                            None
                        };
                        let group_form = form_of(doc, dom_id);
                        let group_tree = tree_root(doc, dom_id);
                        if let Some(name) = name.filter(|n| !n.is_empty()) {
                            let peers: Vec<DomNodeId> = doc
                                .nodes
                                .iter()
                                .filter(|node| {
                                    node.id != dom_id
                                        && node.checked.is_some()
                                        && matches!(
                                            &node.kind,
                                            dom_css::NodeKind::Element { tag, attrs }
                                                if tag == "input"
                                                    && attrs.get("type").is_some_and(|t| {
                                                        t.eq_ignore_ascii_case("radio")
                                                    })
                                                    && attrs.get("name") == Some(&name)
                                        )
                                        && tree_root(doc, node.id) == group_tree
                                        && form_of(doc, node.id) == group_form
                                })
                                .map(|node| node.id)
                                .collect();
                            for peer in peers {
                                doc.get_mut(peer).checked = Some(false);
                            }
                        }
                        doc.get_mut(dom_id).checked = Some(true);
                        report.dom_mutated = true;
                    } else if let Some(checked) = doc.get_mut(dom_id).checked.as_mut() {
                        *checked = !*checked;
                        report.dom_mutated = true;
                    }
                }
                self.focus_node(doc, dom_id);
                report.dom_mutated = true;
            }
            SyntheticEvent::Input { target, new_value } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                doc.get_mut(dom_id).value = Some(new_value.clone());
                // Keep the JS-visible `value` attribute in sync with
                // the dispatched value: the parser seeds the `value`
                // field from the `value` attribute, and an "input"
                // listener can only observe the updated value through
                // the DOM (e.g. `getAttribute('value')`), so the
                // attribute must track the field.
                doc.set_attribute(dom_id, "value".to_string(), new_value);
                // Registered "input" listeners, in registration order.
                // They run after the value is updated, so a listener
                // reading the field from the DOM observes the new value.
                // No bubbling for input events (Task 23 scope):
                // target and currentTarget are both the input.
                if self.invoke_listeners(doc, dom_id, "input", dom_id) {
                    report.dom_mutated = true;
                }
                self.focus_node(doc, dom_id);
                report.dom_mutated = true;
            }
            SyntheticEvent::Submit { target } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                // Walk up the ancestors of the target to find the
                // enclosing <form> element, if any.
                let mut form_id = None;
                let mut cursor = doc.get(dom_id).parent;
                while let Some(id) = cursor {
                    if matches!(&doc.get(id).kind, dom_css::NodeKind::Element { tag, .. } if tag == "form")
                    {
                        form_id = Some(id);
                        break;
                    }
                    cursor = doc.get(id).parent;
                }
                if let Some(form_id) = form_id {
                    // Inline onsubmit handler: run it in the sandboxed
                    // engine with `this` bound to the <form> element's
                    // handle (the element owning the handler, as in a
                    // browser) and fold its mutation result into the
                    // report. A broken or hostile handler must never
                    // fail the submit dispatch, so its error is
                    // swallowed here, just like onclick.
                    if let Some(onsubmit) = doc.get_attribute(form_id, "onsubmit") {
                        if let Ok(mutated) = self.eval_inline_handler(doc, form_id, &onsubmit) {
                            report.dom_mutated = report.dom_mutated || mutated;
                        }
                    }
                }
                // Registered "submit" listeners: target first (in
                // registration order), then the enclosing <form> (if
                // any and distinct from the target — deduplicated when
                // the target IS the form, so its listeners fire once).
                // They run before the GET submission below, so a
                // listener that mutates a field is reflected in the
                // query string, like a real submit handler.
                // `event.target` is the submit target throughout;
                // `event.currentTarget` is the target, then the
                // form (Task 23).
                if self.invoke_listeners(doc, dom_id, "submit", dom_id) {
                    report.dom_mutated = true;
                }
                // A target listener that called
                // `event.stopPropagation()` (or
                // `stopImmediatePropagation()`, which sets the same
                // flag) skips the enclosing form's listeners: the
                // form is the only subsequent target in the current
                // single-target dispatch model. Same-target listeners
                // already ran above. Task 22.
                if let Some(form_id) = form_id {
                    if form_id != dom_id
                        && !self.bridge.propagation_stopped.get()
                        && self.invoke_listeners(doc, form_id, "submit", dom_id)
                    {
                        report.dom_mutated = true;
                    }
                }
                // A listener that called `event.preventDefault()`
                // cancels the default submission: nothing is
                // built and both request fields stay `None`.
                // The ONE shared submission builder (dom_css,
                // ADR-0085) that policy also evaluates decides
                // the rest: GET reports the final URL, POST
                // reports the bare action plus encoded
                // urlencoded body (never sent as GET — field
                // values must not leak into the URL/history),
                // and unsupported shapes (no action,
                // method=dialog, non-urlencoded POST enctype)
                // report nothing, fail-safe. A submitter
                // carrying any form override (formaction/
                // formmethod/formenctype/formtarget, the
                // shared dom_css check) likewise submits
                // nothing: overrides are unsupported and
                // must never silently submit to the form's
                // own action/method/enctype instead
                // (Dot #114 loop1 P2).
                if !self.bridge.default_prevented.get() {
                    if let Some(form_id) = form_id {
                        // Effective submitter: the target
                        // control, or the default button
                        // for implicit submission — the
                        // only submit control serialized,
                        // and its overrides refuse too. A
                        // disabled default button blocks
                        // implicit submission entirely
                        // (Dot #114 loop2): Enter sends
                        // nothing, never an intent-less
                        // body and never via a later
                        // enabled button; no default
                        // button at all still submits.
                        let (submitter, disabled_submitter) =
                            match doc.effective_submitter(form_id, dom_id) {
                                dom_css::EffectiveSubmitter::DisabledSubmitter(_) => (None, true),
                                resolved => (resolved.submitter(), false),
                            };
                        let submitter_overrides = doc.has_submitter_overrides(dom_id)
                            || submitter.is_some_and(|s| doc.has_submitter_overrides(s));
                        if !disabled_submitter && !submitter_overrides {
                            match doc.form_submission_with_submitter(form_id, submitter) {
                                Some(submission)
                                    if submission.method == dom_css::FormMethod::Post =>
                                {
                                    report.requested_form_post = Some(submission);
                                }
                                Some(submission) => {
                                    report.requested_navigation = Some(submission.destination);
                                    report.requested_navigation_is_form = true;
                                }
                                None => {}
                            }
                        }
                    }
                }
                self.focus_node(doc, dom_id);
                report.dom_mutated = true;
            }
            SyntheticEvent::Focus { target } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                // Focus moves first, then handlers run —
                // a focus listener observing the document
                // sees its target already focused.
                self.focus_node(doc, dom_id);
                report.dom_mutated = true;
                if self.fire_simple_event(doc, dom_id, "focus") {
                    report.dom_mutated = true;
                }
            }
            SyntheticEvent::Blur { target } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                if doc.get(dom_id).focused {
                    doc.get_mut(dom_id).focused = false;
                    report.dom_mutated = true;
                }
                if self.fire_simple_event(doc, dom_id, "blur") {
                    report.dom_mutated = true;
                }
            }
            SyntheticEvent::Notify { target, event } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                if self.fire_simple_event(doc, dom_id, event) {
                    report.dom_mutated = true;
                }
            }
            SyntheticEvent::KeyDown { target, key, shift } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                if let Some(handler) = doc.get_attribute(dom_id, "onkeydown") {
                    if let Ok(mutated) = self.eval_inline_handler(doc, dom_id, &handler) {
                        report.dom_mutated = report.dom_mutated || mutated;
                    }
                }
                // keydown bubbles target -> ancestors, path
                // snapshotted before handlers run (click rule).
                let mut chain = vec![dom_id];
                let mut cursor = doc.get(dom_id).parent;
                while let Some(id) = cursor {
                    if chain.len() > doc.nodes.len() {
                        break;
                    }
                    chain.push(id);
                    cursor = doc.get(id).parent;
                }
                for node in chain {
                    if self.invoke_listeners_key(doc, node, "keydown", dom_id, Some((key, shift))) {
                        report.dom_mutated = true;
                    }
                    if self.bridge.propagation_stopped.get() {
                        break;
                    }
                }
            }
            SyntheticEvent::Change { target } => {
                let dom_id = doc
                    .lookup_agent_node(target)
                    .ok_or(JsError::TargetNotFound(target.0))?;
                if self.fire_simple_event(doc, dom_id, "change") {
                    report.dom_mutated = true;
                }
            }
        }

        let _ = self.drain_microtasks()?;
        report.requested_history_push =
            self.bridge.pending_history.borrow()[pending_before..].to_vec();
        self.report_pending_page_request(&mut report);
        report.default_prevented = self.bridge.default_prevented.get();
        Ok(report)
    }

    /// Fire a non-bubbling lifecycle event (`focus` /
    /// `blur` / `change`, ADR-0073): the inline
    /// `on<event>` handler first (same error-swallowing
    /// rule as onclick), then registered listeners on the
    /// target. Focus/blur do not bubble in browsers;
    /// change is kept target-only for consistency with
    /// the existing non-bubbling `input` dispatch.
    /// Returns whether any handler mutated the DOM.
    fn fire_simple_event(&mut self, doc: &mut Document, target: DomNodeId, event: &str) -> bool {
        let mut mutated = false;
        if let Some(handler) = doc.get_attribute(target, &format!("on{event}")) {
            if let Ok(handler_mutated) = self.eval_inline_handler(doc, target, &handler) {
                mutated = mutated || handler_mutated;
            }
        }
        if self.invoke_listeners(doc, target, event, target) {
            mutated = true;
        }
        mutated
    }

    fn focus_node(&self, doc: &mut Document, target: DomNodeId) {
        for n in &mut doc.nodes {
            n.focused = n.id == target;
        }
    }
}
