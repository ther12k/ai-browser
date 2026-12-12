use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    js_string, Context, JsArgs, JsNativeError, JsNativeErrorKind, JsObject, JsResult, JsString,
    JsValue, NativeFunction, Source,
};
use dom_css::{Document, DomNodeId};
use ipc_proto::types::AgentNodeId;

#[derive(Debug, thiserror::Error)]
pub enum JsError {
    #[error("script exceeded instruction fuel budget ({0})")]
    FuelExhausted(u64),
    #[error("synthetic event target node #{0} not found")]
    TargetNotFound(u32),
    #[error("script error: {0}")]
    ScriptError(String),
}

#[derive(Debug, Clone)]
pub enum SyntheticEvent {
    Click { target: AgentNodeId },
    Input { target: AgentNodeId, new_value: String },
    Submit { target: AgentNodeId },
    Focus { target: AgentNodeId },
}

#[derive(Debug, Clone, Default)]
pub struct EventDispatchReport {
    pub dom_mutated: bool,
    pub requested_navigation: Option<String>,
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
}

/// Shared slot between the persistent Boa `Context` and the Rust host.
///
/// The `Context` outlives a single `eval_script` call, so the host
/// closures registered on it cannot capture a per-call `&mut Document`.
/// Instead they capture a raw pointer to this bridge (a `Copy` capture,
/// so `NativeFunction::from_copy_closure` still applies) and read the
/// active document pointer out of the `Cell` on every call. The pointer
/// is only non-null while an `eval_script` is running: `eval_script`
/// binds it on entry and an RAII guard clears it on exit, even on error
/// or panic, so a stale or dangling pointer can never be dereferenced
/// by a later script.
struct HostBridge {
    doc: Cell<*mut Document>,
    mutated: Cell<bool>,
    /// Registered `addEventListener` callbacks, keyed by
    /// (`DomNodeId`, event type) in registration order. Each entry
    /// carries its registration ID (see `next_listener_id`): the ID
    /// distinguishes one registration from another of the SAME
    /// callback, so `invoke_listeners` can tell a re-registered
    /// copy apart from the registration it snapshotted (Review 2/3
    /// P2, PR #6). Lives on the bridge (not inside the Boa
    /// `Context`) so the `addEventListener` host closure — which
    /// captures only the bridge pointer — can register callbacks,
    /// and so `JsRuntime` can clear it in
    /// `reset_for_navigation`. `RefCell` is enough: the runtime is
    /// single-threaded (`Rc` bridge, `Cell` slots already), and the
    /// `JsObject` handles keep callbacks rooted in Rust memory so
    /// Boa's GC cannot collect them between `eval_script` and a later
    /// `dispatch_synthetic_event`. `removeEventListener` (Task 21)
    /// removes entries by JS object identity; otherwise listeners
    /// accumulate for the current document until
    /// `reset_for_navigation` clears them.
    listeners: RefCell<HashMap<(DomNodeId, String), Vec<(u64, JsObject)>>>,
    /// Monotonically increasing ID handed out to each
    /// `addEventListener` registration (Review 2/3 P2, PR #6).
    /// Never reset: IDs stay unique for the bridge's lifetime, so
    /// a callback removed and re-registered during a dispatch (a
    /// new ID) is never mistaken for the registration that
    /// dispatch snapshotted. `u64` overflow is not a practical
    /// concern.
    next_listener_id: Cell<u64>,
    /// Set when any `addEventListener` callback in the current
    /// dispatch calls `event.preventDefault()`. Reset to `false` at
    /// the start of each `dispatch_synthetic_event` call; read by
    /// the Click/Submit arms to suppress the default navigation or
    /// GET submission. Task 21.
    default_prevented: Cell<bool>,
    /// Set when any `addEventListener` callback in the current
    /// dispatch calls `event.stopPropagation()`. Reset to `false`
    /// at the start of each `dispatch_synthetic_event` call. The
    /// remaining listeners on the same target still run; only
    /// subsequent targets are skipped — in the current
    /// single-target dispatch model that is the enclosing
    /// `<form>`'s "submit" listeners, which the Submit arm skips
    /// when this flag is set. Task 22.
    propagation_stopped: Cell<bool>,
    /// Set when any callback calls
    /// `event.stopImmediatePropagation()`; also sets
    /// `propagation_stopped`. Reset to `false` at the start of
    /// each `dispatch_synthetic_event` call; read by
    /// `invoke_listeners` to skip the remaining listeners on the
    /// same target immediately. Task 22.
    immediate_propagation_stopped: Cell<bool>,
    /// The realm's intrinsic `Proxy` constructor, captured in
    /// `build_context` before any page script runs (Task 48).
    /// The `dataset` getter constructs its proxy through this
    /// handle instead of reading `globalThis.Proxy` at access
    /// time, so a page that overwrites or deletes the global
    /// cannot break or hijack `element.dataset`. Refreshed on
    /// every `build_context` (the handle belongs to that
    /// context, like the listener callbacks); `None` only
    /// before the first context is built.
    proxy_ctor: RefCell<Option<JsObject>>,
}

impl HostBridge {
    /// Returns the active document, or `None` when no `eval_script` is
    /// currently running (host called outside an eval).
    fn active_doc(&self) -> Option<*mut Document> {
        let ptr = self.doc.get();
        if ptr.is_null() {
            None
        } else {
            Some(ptr)
        }
    }
}

/// RAII guard: clears the bridge's document pointer when it drops, so
/// the pointer is unconditionally cleared when `eval_script` exits — on
/// success, on error, or on panic unwinding.
struct DocBindingGuard<'a> {
    bridge: &'a HostBridge,
}

impl Drop for DocBindingGuard<'_> {
    fn drop(&mut self) {
        self.bridge.doc.set(std::ptr::null_mut());
    }
}

impl JsRuntime {
    pub fn new(fuel_limit: u64) -> Self {
        let bridge = Rc::new(HostBridge {
            doc: Cell::new(std::ptr::null_mut()),
            mutated: Cell::new(false),
            listeners: RefCell::new(HashMap::new()),
            next_listener_id: Cell::new(0),
            default_prevented: Cell::new(false),
            propagation_stopped: Cell::new(false),
            immediate_propagation_stopped: Cell::new(false),
            proxy_ctor: RefCell::new(None),
        });
        let context = Self::build_context(fuel_limit, &bridge);
        Self {
            fuel_limit,
            context,
            bridge,
            microtasks: VecDeque::new(),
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
        let document = build_document_object(&mut context, Rc::as_ptr(bridge));
        // Registering a property on a freshly built context cannot fail
        // in practice; there is no caller that could recover from it.
        context
            .register_global_property(js_string!("document"), document, Attribute::all())
            .expect("registering the document host object on a fresh context");
        context
    }

    /// Replaces the persistent `Context` with a fresh one and clears any
    /// queued microtasks, so no JS globals can leak across navigations
    /// or origins. Dropping the old `Context` also drops its Boa job
    /// queue. The bridge slot is cleared too, so no stale document
    /// pointer survives the reset.
    pub fn reset_for_navigation(&mut self) {
        self.microtasks.clear();
        self.bridge.doc.set(std::ptr::null_mut());
        self.bridge.mutated.set(false);
        // Drop every registered listener with the old context: the
        // `JsObject` handles belong to the replaced `Context`, and no
        // callback may leak across navigations or origins.
        self.bridge.listeners.borrow_mut().clear();
        self.context = Self::build_context(self.fuel_limit, &self.bridge);
    }

    pub fn enqueue_microtask(&mut self, script: String) {
        self.microtasks.push_back(script);
    }

    pub fn drain_microtasks(&mut self) -> Result<usize, JsError> {
        let mut executed = 0usize;
        let mut fuel_used = 0u64;
        while let Some(task) = self.microtasks.pop_front() {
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
        // Bind the active document for the duration of this synchronous
        // eval. The guard clears the pointer when it drops, even if the
        // script errors or panics, so the persistent Context never
        // retains a pointer to a `Document` that may have moved or been
        // dropped.
        self.bridge.doc.set(doc as *mut Document);
        self.bridge.mutated.set(false);
        let _guard = DocBindingGuard {
            bridge: &self.bridge,
        };

        match self.context.eval(Source::from_bytes(source)) {
            Ok(_) => Ok(self.bridge.mutated.get()),
            Err(err) => Err(Self::map_eval_error(
                &mut self.context,
                self.fuel_limit,
                err,
            )),
        }
    }

    /// Classifies a Boa eval/call error exactly as `eval_script` does:
    /// runtime-limit errors (loop/recursion fuel) become
    /// [`JsError::FuelExhausted`]; anything else becomes
    /// [`JsError::ScriptError`]. Shared by `eval_script` and
    /// `eval_inline_handler` so the two paths can never drift apart.
    fn map_eval_error(
        context: &mut Context,
        fuel_limit: u64,
        err: boa_engine::JsError,
    ) -> JsError {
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
        self.bridge.doc.set(doc as *mut Document);
        self.bridge.mutated.set(false);
        let _guard = DocBindingGuard {
            bridge: &self.bridge,
        };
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
                // its href is resolved after dispatch below, so a
                // listener that updates the href during dispatch is
                // honoured (Review 1/3 P2, PR #6).
                let mut activation_anchor: Option<DomNodeId> = None;
                for node in &chain {
                    if let dom_css::NodeKind::Element { tag, attrs, .. } = &doc.get(*node).kind
                    {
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
                        if let dom_css::NodeKind::Element { attrs, .. } =
                            &doc.get(anchor).kind
                        {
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
                        if let Ok(mutated) = self.eval_inline_handler(doc, form_id, &onsubmit)
                        {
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
                // cancels the default GET submission: no query is
                // built and `requested_navigation` stays `None`.
                // The form's `method` defaults to GET per HTML
                // (absent or invalid values submit as GET); only
                // GET is submitted here. A POST form must never be
                // sent as a GET: its field values would leak into
                // the URL and history. POST submission is not
                // supported in this codebase, so a POST form does
                // not submit at all — fail safe, no navigation and
                // no query string. (Review 1/3 on PR #4.)
                if !self.bridge.default_prevented.get() {
                    if let Some(form_id) = form_id {
                        let is_post = doc
                            .get_attribute(form_id, "method")
                            .map(|m| m.trim().eq_ignore_ascii_case("post"))
                            .unwrap_or(false);
                        if !is_post {
                            if let Some(action) = doc.get_attribute(form_id, "action") {
                                let query = self.form_query_string(doc, form_id);
                                // Fields go in the query component,
                                // before any fragment (bug #55):
                                // split the fragment off, append to
                                // the query, then re-attach it.
                                let url_with_query = if query.is_empty() {
                                    action.clone()
                                } else {
                                    let (base, fragment) = match action.split_once('#') {
                                        Some((base, frag)) => {
                                            (base.to_string(), format!("#{frag}"))
                                        }
                                        None => (action.clone(), String::new()),
                                    };
                                    // Separator from the existing
                                    // query component (PR #68
                                    // reviews): no query -> `?`;
                                    // empty query or trailing `&`
                                    // -> none; otherwise `&`. A
                                    // `?`/`&` in the path or inside
                                    // a query value is not a
                                    // separator.
                                    let sep = match base.split_once('?') {
                                        None => "?",
                                        Some((_, q)) if q.is_empty() || q.ends_with('&') => "",
                                        Some(_) => "&",
                                    };
                                    format!("{base}{sep}{query}{fragment}")
                                };
                                report.requested_navigation = Some(url_with_query);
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
                self.focus_node(doc, dom_id);
                report.dom_mutated = true;
            }
        }

        let _ = self.drain_microtasks()?;
        Ok(report)
    }

    /// Invokes the `addEventListener` callbacks registered for
    /// (`target`, `event_type`) in registration order, with the
    /// bridge's document pointer bound so host calls inside a
    /// callback (`setText`, `addClass`, ...) mutate `doc` and set
    /// `report.dom_mutated`. Each callback receives a lightweight
    /// event object as argument 0 (`type` + `target` +
    /// `currentTarget` + `preventDefault()` + `defaultPrevented`
    /// getter + `stopPropagation()` +
    /// `stopImmediatePropagation()`; Tasks 21–23) — existing
    /// zero-argument callbacks stay compatible because JS ignores
    /// extra arguments. `target` is the node whose listeners are
    /// running (`currentTarget`); `event_target` is the originally
    /// dispatched node (`target`) — the two differ once a click
    /// bubbles to an ancestor. A callback that calls
    /// `stopImmediatePropagation()` ends the loop immediately, so
    /// the remaining listeners on the same target never run;
    /// `stopPropagation()` does not stop them. `this` inside a
    /// callback is the `currentTarget` element handle (Task 24).
    ///
    /// Returns whether any callback mutated the DOM. Errors from a
    /// broken listener — including fuel exhaustion — are swallowed: a
    /// broken listener must never fail the dispatch or crash the
    /// renderer. The listener list is cloned out of the registry
    /// before invoking, so a callback that registers another listener
    /// (re-entrant `addEventListener`) cannot panic on the registry's
    /// `RefCell` borrow; each snapshotted entry carries its
    /// registration ID, and the live registry is checked by ID
    /// before the call, so a callback removed (and possibly
    /// re-registered) during the dispatch is skipped in this
    /// dispatch but runs on later ones (Review 1/3 P2 and Review
    /// 2/3 P2, PR #6).
    fn invoke_listeners(
        &mut self,
        doc: &mut Document,
        target: DomNodeId,
        event_type: &str,
        event_target: DomNodeId,
    ) -> bool {
        let registry_key = (target, event_type.to_string());
        let listeners = self
            .bridge
            .listeners
            .borrow()
            .get(&registry_key)
            .cloned()
            .unwrap_or_default();
        let mut mutated_any = false;
        for (registration_id, callback) in &listeners {
            // A callback removed by an earlier listener in this
            // same dispatch must not run: the snapshot above was
            // taken before dispatch, so check the live registry
            // still holds THIS registration before invoking it
            // (Review 1/3 P2, PR #6). The check is by
            // registration ID, not callback identity: a callback
            // removed and then re-registered during this dispatch
            // is a NEW registration (new ID) and must not run in
            // this dispatch — it runs on later dispatches, when a
            // fresh snapshot includes its new ID (Review 2/3 P2,
            // PR #6). The borrow is dropped before the call, so
            // a callback that registers or removes listeners
            // cannot panic on the registry's `RefCell` borrow. A
            // callback added during dispatch is not in the
            // snapshot, so it still cannot run in this dispatch.
            let still_registered = self
                .bridge
                .listeners
                .borrow()
                .get(&registry_key)
                .is_some_and(|live| {
                    live.iter().any(|(id, _)| id == registration_id)
                });
            if !still_registered {
                continue;
            }
            // Bind the active document for the duration of this
            // synchronous call; the guard clears the pointer when it
            // drops, even if the callback errors or panics.
            self.bridge.doc.set(doc as *mut Document);
            self.bridge.mutated.set(false);
            let _guard = DocBindingGuard {
                bridge: &self.bridge,
            };
            // A fresh event object per callback: `preventDefault()`
            // on any of them sets the shared bridge flag read by
            // the dispatch arms. `target` is the originally
            // dispatched node; `currentTarget` is the node whose
            // listeners are running now (Task 23). The
            // `target` / `currentTarget` element handles are
            // built before the `ObjectInitializer` borrows
            // `context` mutably (same borrow order as the Task
            // 22 `defaultPrevented` getter), and the SAME
            // currentTarget handle is passed as the `this`
            // receiver for the callback below, so a regular
            // `function(e)` listener observes `this ===
            // e.currentTarget`; arrow functions lexically
            // ignore `this`, standard JS behavior. Task 24.
            let target_handle =
                build_element_object(&mut self.context, Rc::as_ptr(&self.bridge), event_target);
            let current_target_handle =
                build_element_object(&mut self.context, Rc::as_ptr(&self.bridge), target);
            let event = build_event_object(
                &mut self.context,
                Rc::as_ptr(&self.bridge),
                event_type,
                target_handle,
                current_target_handle.clone(),
            );
            if callback
                .call(
                    &JsValue::from(current_target_handle),
                    &[JsValue::from(event)],
                    &mut self.context,
                )
                .is_ok()
            {
                mutated_any |= self.bridge.mutated.get();
            }
            // `stopImmediatePropagation()` in any callback skips the
            // remaining listeners on this same target (Task 22);
            // `stopPropagation()` does not — they still run.
            if self.bridge.immediate_propagation_stopped.get() {
                break;
            }
        }
        mutated_any
    }

    fn focus_node(&self, doc: &mut Document, target: DomNodeId) {
        for n in &mut doc.nodes {
            n.focused = n.id == target;
        }
    }

    /// Builds the `name=value&...` query string for a `<form>` GET
    /// submission: every descendant `<input>` / `<textarea>` with a
    /// non-empty `name`, in document order, URL-form-encoded.
    ///
    /// Password fields are NEVER included: `PolicyEngine` hard-denies
    /// AI `TypeText` on password inputs (`PasswordFieldForbidden`) and
    /// `tab_renderer` returns `SensitiveFieldBlocked` for them, so
    /// submitting a password value in a GET query string — where it
    /// would land in the URL, history, and server logs — would
    /// contradict the same invariant. (This is the explicit resolution
    /// of the ambiguous password parenthetical in the Task 13 brief:
    /// exclude `type="password"` inputs unconditionally, include every
    /// other named input.)
    fn form_query_string(&self, doc: &Document, form_id: DomNodeId) -> String {
        let mut pairs: Vec<(String, String)> = Vec::new();
        // Depth-first pre-order walk = document order (bug
        // #52): a nested earlier field serializes before a
        // later direct field. Steps bounded by arena size so
        // a corrupted children cycle terminates.
        let mut stack: Vec<DomNodeId> =
            doc.get(form_id).children.iter().rev().copied().collect();
        let mut steps = 0usize;
        while let Some(id) = stack.pop() {
            steps += 1;
            if steps > doc.nodes.len() {
                break;
            }
            if id.0 >= doc.nodes.len() {
                continue;
            }
            let children = doc.get(id).children.clone();
            if let dom_css::NodeKind::Element { tag, attrs } = &doc.get(id).kind {
                if tag == "input" || tag == "textarea" {
                    let is_password = attrs
                        .get("type")
                        .map(|t| t.as_str() == "password")
                        .unwrap_or(false);
                    if !is_password {
                        if let Some(name) = attrs.get("name") {
                            if !name.is_empty() {
                                // <input> values come from the `value`
                                // attribute; a <textarea>'s value is its
                                // text content (the parser stores no
                                // `value` attribute for it).
                                let value = doc.get(id).value.clone().unwrap_or_else(|| {
                                    if tag == "textarea" {
                                        doc.inner_text(id)
                                    } else {
                                        String::new()
                                    }
                                });
                                pairs.push((name.clone(), value));
                            }
                        }
                    }
                }
            }
            // Push children reversed so they pop in document order.
            stack.extend(children.iter().rev().copied());
        }
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in &pairs {
            serializer.append_pair(name, value);
        }
        serializer.finish()
    }
}

/// Reads argument `index` as a string (coercing via Boa's `ToString`).
/// Missing arguments read as an empty string.
fn arg_string(args: &[JsValue], index: usize, context: &mut Context) -> JsResult<String> {
    match args.get(index) {
        Some(value) => Ok(value.to_string(context)?.to_std_string_lossy()),
        None => Ok(String::new()),
    }
}

/// Reads argument `index` as a string only when it is actually a JS
/// string. Non-string arguments (numbers, objects, `undefined`) and
/// missing arguments read as `None` — unlike `arg_string`, which
/// coerces via `ToString`. `querySelectorAll` (Task 25) returns an
/// empty array for a non-string selector instead of coercing it.
/// Builds the property descriptor object the `dataset`
/// `getOwnPropertyDescriptor` trap returns for a present
/// property (Task 48): a writable, enumerable, configurable
/// data descriptor, so `Object.keys` and spread see the
/// property exactly like a plain object's.
fn build_dataset_descriptor(context: &mut Context, value: JsValue) -> JsObject {
    let mut descriptor = ObjectInitializer::new(context);
    descriptor.property(js_string!("value"), value, Attribute::all());
    descriptor.property(js_string!("writable"), JsValue::from(true), Attribute::all());
    descriptor.property(
        js_string!("enumerable"),
        JsValue::from(true),
        Attribute::all(),
    );
    descriptor.property(
        js_string!("configurable"),
        JsValue::from(true),
        Attribute::all(),
    );
    descriptor.build()
}

fn arg_string_strict(args: &[JsValue], index: usize) -> Option<String> {
    args.get(index)
        .and_then(|v| v.as_string())
        .map(|s| s.to_std_string_lossy())
}

/// Builds a JS Array (`JsArray`) of element handles for `ids`, in
/// order — the return type of `querySelectorAll` (Task 25). A static
/// snapshot: later DOM mutations do not change the array's contents,
/// and each handle is a fresh wrapper around the same `DomNodeId`.
fn build_js_array(
    context: &mut Context,
    bridge: *const HostBridge,
    ids: &[DomNodeId],
) -> JsValue {
    // Collect first: the lazy iterator would hold `context` while
    // `from_iter` also needs it mutably.
    let handles: Vec<JsValue> = ids
        .iter()
        .map(|&id| JsValue::from(build_element_object(context, bridge, id)))
        .collect();
    JsValue::from(JsArray::from_iter(handles, context))
}

/// Minimal `document` host object backed by the bridge's active
/// document: `getElementById`, `createElement`, `createTextNode`
/// (Task 46), `querySelector`,
/// `querySelectorAll` (Task 25), `getElementsByTagName` /
/// `getElementsByClassName` (Task 36), `setTitle` / `getTitle`,
/// plus the live read-only `documentElement` / `body` accessors
/// (Task 34), the live read-only `head` accessor and the live
/// read/write `title` accessor (Task 35), plus the live
/// read-only `activeElement` accessor (Task 43).
///
/// The closures capture only the bridge pointer (a `Copy` capture).
/// The bridge is owned by `JsRuntime` and outlives the `Context` that
/// holds these closures (field drop order in `JsRuntime`), and every
/// closure checks the active-document pointer for null before
/// dereferencing it, so a host call outside an `eval_script` is a
/// harmless no-op instead of a dangling-pointer dereference.
fn build_document_object(context: &mut Context, bridge: *const HostBridge) -> JsObject {
    // The `documentElement` / `body` getters (Task 34) are
    // built before the `ObjectInitializer` borrows `context`
    // mutably: they need `context.realm()` to build a
    // `JsFunction` from their native closure (same constraint
    // as the Task 22 `defaultPrevented` getter in
    // `build_event_object`). Each reads the live DOM at access
    // time and returns the element handle, or `null` with no
    // active document / when not found — never a panic.
    let get_document_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.document_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get documentElement"))
    .length(0)
    .constructor(false)
    .build();
    let get_body = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.body_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get body"))
    .length(0)
    .constructor(false)
    .build();
    let get_head = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.head_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get head"))
    .length(0)
    .constructor(false)
    .build();
    let get_title = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let title = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).document_title() },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(title)))
        }),
    )
    .name(js_string!("get title"))
    .length(0)
    .constructor(false)
    .build();
    let set_title = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // A non-string argument is a safe no-op (Task 33
            // `arg_string_strict` pattern): no coercion, no panic,
            // and the DOM is not marked dirty.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let changed = unsafe { (*doc).set_document_title(val) };
                if changed {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set title"))
    .length(1)
    .constructor(false)
    .build();
    // The `activeElement` getter (Task 43): reads the live DOM
    // at access time, so it tracks focus moves and falls back
    // to <body> when nothing is focused (via
    // `doc.active_element()`); `null` with no active document
    // or when there is no active element at all — never a
    // panic, and never marks the DOM dirty (read-only).
    let get_active_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.active_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get activeElement"))
    .length(0)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let id = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node = unsafe { (*doc).get_element_by_id(&id) };
            match node {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("getElementById"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let tag = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node_id = unsafe { (*doc).create_detached_element(&tag) };
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, node_id).into())
        }),
        js_string!("createElement"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // `document.createTextNode` (Task 46): a non-string
            // or missing argument is a safe no-op returning
            // `null` without creating a node — never `ToString`
            // coercion (`arg_string_strict`). An empty string is
            // a valid argument and creates an empty text node.
            let Some(text) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node_id = unsafe { (*doc).create_text_node(&text) };
            // Same dirty rule as `document.createElement`
            // (Task 17), verified in code: `bridge.mutated` is
            // marked unconditionally, even though the new node
            // is detached.
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, node_id).into())
        }),
        js_string!("createTextNode"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let selector = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node = unsafe { (*doc).query_selector(&selector) };
            match node {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("querySelector"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // A non-string (or missing) selector is an empty array,
            // not a coercion or an error (Task 25); the same holds
            // when there is no active document.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).query_selector_all(&selector) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("querySelectorAll"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `document.getElementsByTagName` (Task 36): all
            // descendant elements matching the tag, in document
            // order, as a static `JsArray` snapshot. A non-string,
            // missing, or empty tag, or no active document, is an
            // empty array — never a panic, and never `ToString`
            // coercion (`arg_string_strict`). Read-only: never
            // marks the DOM dirty.
            let Some(tag) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).get_elements_by_tag_name((*doc).root, &tag) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByTagName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `document.getElementsByClassName` (Task 36): all
            // descendant elements whose `class` attribute contains
            // every whitespace-split token, in document order, as a
            // static `JsArray` snapshot. A non-string, missing, or
            // empty/whitespace-only argument, or no active document,
            // is an empty array — never a panic, and never `ToString`
            // coercion (`arg_string_strict`). Read-only: never
            // marks the DOM dirty.
            let Some(class_names) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).get_elements_by_class_name((*doc).root, &class_names) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByClassName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let title = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    // Route through `set_document_title` so the
                    // <title> element and the cached field stay in
                    // sync (PR #33 review P2); fall back to the
                    // field alone when there is no head/document
                    // element to attach a title to.
                    if !(*doc).set_document_title(title.clone()) {
                        (*doc).title = title;
                    }
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setTitle"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let title = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).title.clone() },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(title)))
        }),
        js_string!("getTitle"),
        0,
    );
    // Live read-only document root accessors (Task 34): the
    // getters above read the DOM at access time, so they track
    // navigation and mutations.
    init.accessor(
        js_string!("documentElement"),
        Some(get_document_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("body"),
        Some(get_body),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live document metadata accessors (Task 35): `head` is
    // read-only like `documentElement` / `body`; `title` is
    // read/write (Task 32 pattern) and only marks the DOM dirty
    // when `set_document_title` reports a real change.
    init.accessor(
        js_string!("head"),
        Some(get_head),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("title"),
        Some(get_title),
        Some(set_title),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live focus accessor (Task 43): `activeElement` reads the
    // DOM at access time, so it tracks focus moves, blur, and
    // removal of the focused element (falling back to <body>).
    init.accessor(
        js_string!("activeElement"),
        Some(get_active_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.build()
}

/// Reads a child element handle's stored `DomNodeId`, or `None` when
/// the value is not a valid element handle object (null, a plain
/// object, a primitive, or a stale/out-of-range id).
fn child_node_id(value: &JsValue, context: &mut Context) -> Option<DomNodeId> {
    let obj = value.as_object()?;
    let raw = obj.get(js_string!("__dom_node_id"), context).ok()?;
    let n = raw.as_number()?;
    if n < 0.0 || n.fract() != 0.0 {
        return None;
    }
    Some(DomNodeId(n as usize))
}

/// Lightweight synthetic event object passed as argument 0 to
/// `addEventListener` callbacks (Task 21, extended in Tasks 22–23):
/// a `type` string ("click", "input", or "submit"), a `preventDefault()`
/// host function that sets the bridge's `default_prevented` flag
/// (which the dispatch arms read to suppress the default navigation
/// or GET submission), a live `defaultPrevented` getter, and
/// `stopPropagation()` / `stopImmediatePropagation()` host
/// functions that set the bridge's propagation flags. `target` is
/// the originally dispatched node and `currentTarget` is the node
/// whose listeners are currently executing — identical while the
/// dispatch is still on the target, different once a click bubbles
/// to an ancestor (Task 23). Both are full element handles, so a
/// listener can call `e.target.getAttribute('id')`. A fresh object
/// is built per callback invocation; inline onclick/onsubmit handlers
/// do not receive one (they keep the Task 20 `this`-binding and no
/// event argument).
fn build_event_object(
    context: &mut Context,
    bridge: *const HostBridge,
    event_type: &str,
    target_handle: JsObject,
    current_target_handle: JsObject,
) -> JsObject {
    // The `defaultPrevented` getter is built before the
    // `ObjectInitializer` borrows `context` mutably: it needs
    // `context.realm()` to build a `JsFunction` from the native
    // closure. It reads the bridge flag at access time, so a
    // listener that calls `e.preventDefault()` and then reads
    // `e.defaultPrevented` observes `true` in the same callback;
    // a snapshot boolean captured at build time would stay
    // `false` forever. The accessor has no setter, so the
    // property is read-only. Task 22.
    let get_default_prevented = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see
            // `build_document_object`.
            let bridge = unsafe { &*bridge };
            Ok(JsValue::from(bridge.default_prevented.get()))
        }),
    )
    .name(js_string!("get defaultPrevented"))
    .length(0)
    .constructor(false)
    .build();
    // The `target` / `currentTarget` element handles arrive
    // pre-built from the caller (before the
    // `ObjectInitializer` borrows `context` mutably, as
    // above); the caller reuses the SAME currentTarget handle
    // as the callback's `this` receiver, so `this ===
    // e.currentTarget` inside a listener. Task 24.
    let mut init = ObjectInitializer::new(context);
    init.property(
        js_string!("type"),
        JsValue::from(JsString::from(event_type)),
        Attribute::all(),
    );
    init.property(
        js_string!("target"),
        JsValue::from(target_handle),
        Attribute::all(),
    );
    init.property(
        js_string!("currentTarget"),
        JsValue::from(current_target_handle),
        Attribute::all(),
    );
    init.accessor(
        js_string!("defaultPrevented"),
        Some(get_default_prevented),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see
            // `build_document_object`.
            let bridge = unsafe { &*bridge };
            bridge.default_prevented.set(true);
            Ok(JsValue::undefined())
        }),
        js_string!("preventDefault"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see
            // `build_document_object`.
            let bridge = unsafe { &*bridge };
            bridge.propagation_stopped.set(true);
            Ok(JsValue::undefined())
        }),
        js_string!("stopPropagation"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see
            // `build_document_object`.
            let bridge = unsafe { &*bridge };
            bridge.immediate_propagation_stopped.set(true);
            bridge.propagation_stopped.set(true);
            Ok(JsValue::undefined())
        }),
        js_string!("stopImmediatePropagation"),
        0,
    );
    init.build()
}


/// Element handle returned by `document.getElementById`,
/// `document.querySelector`, and `document.createElement`: `setText`,
/// `getText`, `setAttribute`, `getAttribute`, `appendChild`, `remove`,
/// `addClass`, `removeClass`, `toggleClass`, plus subtree-scoped
/// `querySelector` / `querySelectorAll` (Task 25) and `matches` /
/// `closest` (Task 26), plus `cloneNode` / `replaceChild`
/// (Task 29), plus `hasAttribute` / `removeAttribute` and the
/// live read-only `tagName` accessor (Task 30), plus `contains`
/// and the live read-only `firstElementChild` /
/// `lastElementChild` accessors (Task 31), plus live read-only
/// `parentElement` / `children` / `nextElementSibling` /
/// `previousElementSibling` accessors (Task 27), plus
/// `insertBefore` / `remove` (Task 28), and the live
/// read/write `id` / `className` / `textContent` accessors
/// (Task 32), and the live read/write `value` / `checked`
/// accessors (Task 33), and the live read-only
/// `childElementCount` accessor (Task 34), and the
/// subtree-scoped `getElementsByTagName` /
/// `getElementsByClassName` (Task 36), plus
/// `toggleAttribute` / `getAttributeNames` (Task 37), plus
/// `before` / `after` (Task 38), plus
/// `prepend` / `replaceWith` (Task 39), plus
/// `append` / `replaceChildren` (Task 40),
/// plus `insertAdjacentElement` / `hasAttributes` (Task 41),
/// plus the live read-only `isConnected` / `nodeType` /
/// `nodeName` accessors (Task 42),
/// plus `focus` / `blur` (Task 43),
/// plus the live read-only `classList` accessor with
/// `add` / `remove` / `toggle` / `contains` (Task 44),
/// plus the live read-only `firstChild` / `lastChild` /
/// `nextSibling` / `previousSibling` accessors, including text
/// nodes (Task 45),
/// plus the live read/write `nodeValue` accessor — a string for
/// text nodes, `null` for elements / the document (Task 47),
/// plus the live read-only `dataset` accessor — a Proxy over
/// the element's `data-*` attributes (Task 48).
///
/// The handle stores its node's `DomNodeId` as the internal numeric
/// property `__dom_node_id`, so host methods can identify child
/// handles passed back from JS.
fn build_element_object(
    context: &mut Context,
    bridge: *const HostBridge,
    id: DomNodeId,
) -> JsObject {
    // The four traversal getters are built before the
    // `ObjectInitializer` borrows `context` mutably: each needs
    // `context.realm()` to build a `JsFunction` from its native
    // closure (same constraint as the Task 22 `defaultPrevented`
    // getter in `build_event_object`). Each reads the live DOM at
    // access time, so a listener that mutates the tree and then
    // reads `this.parentElement` observes the new tree; a snapshot
    // captured at build time would go stale. The accessors have no
    // setters, so the properties are read-only. No active document
    // or a detached element reads as `null` / `[]`, never a panic
    // (Task 27).
    let get_parent_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.parent_element(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get parentElement"))
    .length(0)
    .constructor(false)
    .build();
    let get_children = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            let ids = doc.element_children(id);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
    )
    .name(js_string!("get children"))
    .length(0)
    .constructor(false)
    .build();
    let get_next_element_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.next_element_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get nextElementSibling"))
    .length(0)
    .constructor(false)
    .build();
    let get_previous_element_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.previous_element_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get previousElementSibling"))
    .length(0)
    .constructor(false)
    .build();
    // The `tagName` getter (Task 30) is built here with the
    // traversal getters for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It reads the live DOM at access time and
    // returns the ASCII-uppercase tag name, or `null` with no active
    // document / for a non-element — never a panic.
    let get_tag_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.tag_name(id) {
                None => Ok(JsValue::null()),
                Some(tag) => Ok(JsValue::from(JsString::from(tag))),
            }
        }),
    )
    .name(js_string!("get tagName"))
    .length(0)
    .constructor(false)
    .build();
    // The `firstElementChild` / `lastElementChild` getters (Task
    // 31) are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each reads the
    // live DOM at access time and returns the boundary element
    // child, or `null` with no active document / when there is no
    // element child / when this element is detached — never a
    // panic.
    let get_first_element_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.first_element_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get firstElementChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_last_element_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.last_element_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get lastElementChild"))
    .length(0)
    .constructor(false)
    .build();
    // The `id` / `className` / `textContent` accessors (Task 32)
    // are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each is a live
    // read/write accessor: the getter reads the live DOM at access
    // time (a missing attribute, an out-of-range id, or no active
    // document reads as `""` per the DOM spec), and the setter
    // writes through the matching `dom_css` helper only when the
    // value actually changes, marking the DOM dirty only for
    // connected elements. All of them work on detached elements,
    // consistent with `getAttribute` / `setAttribute` / `getText` /
    // `setText` — only the dirty marking is gated on
    // connectedness. Every access range-checks the arena index
    // first, because `get_attribute` / `set_attribute` /
    // `set_text_content` / `inner_text` index `nodes` directly
    // (Task 30 noted the same for the attribute helpers).
    let get_id = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.get_attribute(id, "id").unwrap_or_default()
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(value)))
        }),
    )
    .name(js_string!("get id"))
    .length(0)
    .constructor(false)
    .build();
    let set_id = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.id = val` (Task 32): a non-string value is a
            // safe no-op (`arg_string_strict`, no `ToString`
            // coercion). A same-value write is a no-op too, so
            // assigning the current id never marks the DOM dirty.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            let previous = unsafe { (*doc).get_attribute(id, "id") };
            if previous.as_deref() == Some(val.as_str()) {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_attribute(id, "id".to_string(), val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set id"))
    .length(1)
    .constructor(false)
    .build();
    let get_class_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.get_attribute(id, "class").unwrap_or_default()
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(value)))
        }),
    )
    .name(js_string!("get className"))
    .length(0)
    .constructor(false)
    .build();
    let set_class_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.className = val` (Task 32): same rules as
            // the `id` setter — non-string is a no-op, a
            // same-value write is a no-op, and the DOM is marked
            // dirty only for a real change on a connected element.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            let previous = unsafe { (*doc).get_attribute(id, "class") };
            if previous.as_deref() == Some(val.as_str()) {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_attribute(id, "class".to_string(), val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set className"))
    .length(1)
    .constructor(false)
    .build();
    let get_text_content = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let text = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.inner_text(id)
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
    )
    .name(js_string!("get textContent"))
    .length(0)
    .constructor(false)
    .build();
    let set_text_content = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.textContent = val` (Task 32): same rules as
            // the `id` setter, with the current text read through
            // `inner_text` (the same helper as `getText`) and the
            // write through `set_text_content`.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            // For the current <title> element, compare against the
            // effective title: an untouched parsed title has empty
            // inner_text (its text lives in the parser cache), so
            // comparing inner_text alone would make clearing it a
            // no-op (PR #33 follow-up review 2 P2).
            let previous = unsafe {
                if (*doc).is_current_title_element(id) {
                    (*doc).document_title()
                } else {
                    (*doc).inner_text(id)
                }
            };
            // Same-value write is a no-op only when the children
            // already are plain text (issue #49): nested element
            // children must still be replaced even when the
            // resulting text is unchanged. The current <title>
            // may hold its parsed text only in the cache, so
            // text-only children suffice there.
            let already_plain = unsafe {
                (*doc).is_plain_text_content(id, &val)
                    || ((*doc).is_current_title_element(id)
                        && (*doc).has_no_element_children(id))
            };
            if previous == val && already_plain {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_text_content(id, val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set textContent"))
    .length(1)
    .constructor(false)
    .build();
    // The `value` / `checked` accessors (Task 33) are built here
    // with the Task 32 accessors for the same reason: they need
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. Each is a live read/write accessor: the
    // getter reads the live DOM at access time, and the setter
    // writes through the matching `dom_css` helper, which returns
    // `true` only when the value actually changes, so a
    // same-value write never marks the DOM dirty. All of them
    // work on detached elements — only the dirty marking is gated
    // on connectedness. The `dom_css` helpers range-check the
    // arena index themselves (`node_value` / `set_node_value` /
    // `node_checked` / `set_node_checked`, plus `is_connected`),
    // so a stale handle can never panic — unlike the Task 32
    // accessors, no explicit range-check is needed here.
    let get_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    doc.node_value(id).unwrap_or("")
                }
                None => "",
            };
            Ok(JsValue::from(JsString::from(value)))
        }),
    )
    .name(js_string!("get value"))
    .length(0)
    .constructor(false)
    .build();
    let set_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.value = val` (Task 33): a non-string value is
            // a safe no-op (`arg_string_strict`, no `ToString`
            // coercion). The `dom_css` helper reports whether the
            // value actually changed, so the DOM is marked dirty
            // only for a real change on a connected element.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_node_value(id, val) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set value"))
    .length(1)
    .constructor(false)
    .build();
    let get_checked = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let checked = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    doc.node_checked(id)
                }
                None => false,
            };
            Ok(JsValue::from(checked))
        }),
    )
    .name(js_string!("get checked"))
    .length(0)
    .constructor(false)
    .build();
    let set_checked = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.checked = val` (Task 33): only a real
            // boolean is accepted (`as_boolean()` on the first
            // argument); numbers, strings, `null`, and other
            // non-boolean values are safe no-ops without coercion
            // and without panic. The `dom_css` helper reports
            // whether the status actually changed, so the DOM is
            // marked dirty only for a real change on a connected
            // element.
            let Some(checked) = args.get_or_undefined(0).as_boolean() else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_node_checked(id, checked) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set checked"))
    .length(1)
    .constructor(false)
    .build();
    // The `childElementCount` getter (Task 34) is built here with
    // the traversal getters for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It reads the live DOM at access time and
    // returns the count of direct element children as a JS number,
    // or `0` with no active document / when this element is
    // detached — never a panic. The `is_connected` guard lives in
    // `child_element_count` (Task 27 contract).
    let get_child_element_count = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let count = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).child_element_count(id) },
                None => 0,
            };
            Ok(JsValue::from(count as u32))
        }),
    )
    .name(js_string!("get childElementCount"))
    .length(0)
    .constructor(false)
    .build();
    // The `isConnected` / `nodeType` / `nodeName` getters (Task
    // 42) are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each reads
    // the live DOM at access time and never marks it dirty, so
    // they track connect/disconnect mutations without causing
    // them. `isConnected` reuses `is_connected` (Task 27),
    // `nodeType` the new `node_type` helper, and `nodeName`
    // `tag_name` (Task 30), which already returns the tag in
    // ASCII uppercase — no second conversion. With no active
    // document they read as `false` / `0` / `""`, never a panic.
    let get_is_connected = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let connected = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).is_connected(id) },
                None => false,
            };
            Ok(JsValue::from(connected))
        }),
    )
    .name(js_string!("get isConnected"))
    .length(0)
    .constructor(false)
    .build();
    let get_node_type = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let code = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).node_type(id) },
                None => 0,
            };
            Ok(JsValue::from(u32::from(code)))
        }),
    )
    .name(js_string!("get nodeType"))
    .length(0)
    .constructor(false)
    .build();
    let get_node_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsString::from("")));
            };
            let doc = unsafe { &*doc };
            match doc.tag_name(id) {
                None => Ok(JsValue::from(JsString::from(""))),
                Some(tag) => Ok(JsValue::from(JsString::from(tag))),
            }
        }),
    )
    .name(js_string!("get nodeName"))
    .length(0)
    .constructor(false)
    .build();
    // The `classList` getter (Task 44) is built here with the
    // other live read-only accessors for the same reason: it
    // needs `context.realm()` before the `ObjectInitializer`
    // borrows `context` mutably. Each access builds a FRESH
    // classList object (no identity is promised across accesses),
    // but every method on it closes over the same `(bridge,
    // element id)` and reads the live arena at call time, so the
    // object behaves like the standard live `DOMTokenList` for
    // our purposes. The methods use the exact closure mechanism
    // as the element methods: `NativeFunction::from_copy_closure`
    // with a `move` closure capturing `bridge` (a `*const
    // HostBridge`) and `id` (a `DomNodeId`) — both `Copy`, so the
    // closure itself is `Copy` — and the `ObjectInitializer`
    // inside the getter builds the four methods with `ctx`, the
    // `&mut Context` the getter receives. No new handle type is
    // needed: the classList object is a plain JS object whose
    // methods capture the element id directly.
    let get_class_list = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let mut init = ObjectInitializer::new(ctx);
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.add(class)` (Task 44): a
                    // non-string, missing, or empty argument is
                    // a safe no-op returning `undefined` (the
                    // helper also rejects invalid tokens). The
                    // DOM is marked dirty only when the class
                    // attribute actually changed on a connected
                    // element.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::undefined());
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    if let Some(doc) = bridge.active_doc() {
                        let changed = unsafe { (*doc).class_list_add(id, &token) };
                        if changed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::undefined())
                }),
                js_string!("add"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.remove(class)` (Task 44): same
                    // shape as `add`, delegating to
                    // `class_list_remove`.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::undefined());
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    if let Some(doc) = bridge.active_doc() {
                        let changed = unsafe { (*doc).class_list_remove(id, &token) };
                        if changed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::undefined())
                }),
                js_string!("remove"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.toggle(class)` (Task 44): returns
                    // a JS boolean `present_after` (`false` for
                    // an invalid token or no active document).
                    // The DOM is marked dirty only when the class
                    // attribute actually changed on a connected
                    // element.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::from(false));
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    let present_after = match bridge.active_doc() {
                        Some(doc) => {
                            let (present_after, mutated) =
                                unsafe { (*doc).class_list_toggle(id, &token) };
                            if mutated && unsafe { (*doc).is_connected(id) } {
                                bridge.mutated.set(true);
                            }
                            present_after
                        }
                        None => false,
                    };
                    Ok(JsValue::from(present_after))
                }),
                js_string!("toggle"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.contains(class)` (Task 44):
                    // read-only, never marks the DOM dirty; a
                    // non-string or missing argument reads as
                    // `false`, like the helper for an invalid
                    // token.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::from(false));
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    let found = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).class_list_contains(id, &token) },
                        None => false,
                    };
                    Ok(JsValue::from(found))
                }),
                js_string!("contains"),
                1,
            );
            Ok(init.build().into())
        }),
    )
    .name(js_string!("get classList"))
    .length(0)
    .constructor(false)
    .build();
    // The `dataset` getter (Task 48) is built here with the
    // other live read-only accessors for the same reason: it
    // needs `context.realm()` before the `ObjectInitializer`
    // borrows `context` mutably. Each access builds a FRESH
    // proxy (no identity is promised across accesses, the
    // `classList` pattern), but every trap closes over the same
    // `(bridge, element id)` and reads/writes the live arena at
    // trap time, so the object is a live two-way view of the
    // element's `data-*` attributes (HTML `DOMStringMap`).
    // The proxy is constructed through the intrinsic `Proxy`
    // constructor captured on the bridge in `build_context`,
    // never through `globalThis.Proxy`, so page script cannot
    // break or hijack it. Symbol properties pass through to
    // the (empty) target object; string properties convert
    // camelCase <-> kebab-case in the `dom_css` helpers. An
    // invalid set name (containing `-` + lowercase) throws
    // `SyntaxError`; writes/deletes mark the DOM dirty only on
    // a real change to a connected element.
    let get_dataset = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let target = ObjectInitializer::new(ctx).build();
            let mut handler = ObjectInitializer::new(ctx);
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `get` trap: `dataset.prop` reads the live
                    // `data-*` attribute, `undefined` when
                    // absent (or no active document). Symbols
                    // pass through to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => target.get(symbol, ctx),
                            None => Ok(JsValue::undefined()),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::undefined());
                    };
                    match bridge.active_doc() {
                        Some(doc) => match unsafe { (*doc).dataset_get(id, &prop) } {
                            Some(value) => Ok(JsValue::from(JsString::from(value))),
                            None => Ok(JsValue::undefined()),
                        },
                        None => Ok(JsValue::undefined()),
                    }
                }),
                js_string!("get"),
                3,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `set` trap: `dataset.prop = value` writes
                    // the converted attribute (`value` coerced
                    // with ToString, per spec). An invalid name
                    // throws `SyntaxError` even with no active
                    // document; the DOM is marked dirty only
                    // when the attribute actually changed on a
                    // connected element. Symbols pass through
                    // to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        let value = args.get(2).cloned().unwrap_or_else(JsValue::undefined);
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => {
                                target.set(symbol, value, false, ctx)?;
                                Ok(JsValue::from(true))
                            }
                            None => Ok(JsValue::from(true)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(true));
                    };
                    let value = args
                        .get(2)
                        .cloned()
                        .unwrap_or_else(JsValue::undefined)
                        .to_string(ctx)?
                        .to_std_string_lossy();
                    // Validate first so the SyntaxError fires
                    // even with no active document.
                    if !Document::dataset_name_valid(&prop) {
                        return Err(JsNativeError::syntax()
                            .with_message(
                                "dataset property name must not contain '-' followed by a lowercase letter",
                            )
                            .into());
                    }
                    if let Some(doc) = bridge.active_doc() {
                        // The name is valid, so `dataset_set`
                        // cannot fail here.
                        if let Ok(changed) =
                            unsafe { (*doc).dataset_set(id, &prop, &value) }
                        {
                            if changed && unsafe { (*doc).is_connected(id) } {
                                bridge.mutated.set(true);
                            }
                        }
                    }
                    Ok(JsValue::from(true))
                }),
                js_string!("set"),
                4,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `has` trap: `'prop' in dataset`. Symbols
                    // pass through to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => {
                                Ok(JsValue::from(target.has_property(symbol, ctx)?))
                            }
                            None => Ok(JsValue::from(false)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(false));
                    };
                    let found = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_has(id, &prop) },
                        None => false,
                    };
                    Ok(JsValue::from(found))
                }),
                js_string!("has"),
                2,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `deleteProperty` trap: `delete
                    // dataset.prop` removes the attribute and
                    // always reports success; dirty only when
                    // an attribute was actually removed from a
                    // connected element. Symbols pass through
                    // to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => Ok(JsValue::from(
                                target.delete_property_or_throw(symbol, ctx)?,
                            )),
                            None => Ok(JsValue::from(true)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(true));
                    };
                    if let Some(doc) = bridge.active_doc() {
                        let removed = unsafe { (*doc).dataset_remove(id, &prop) };
                        if removed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::from(true))
                }),
                js_string!("deleteProperty"),
                2,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `ownKeys` trap: `Object.keys(dataset)`
                    // lists the live data properties (sorted,
                    // the `attribute_names` determinism
                    // pattern), followed by the target's own
                    // symbol keys so symbol properties stored
                    // through this proxy appear in
                    // `Reflect.ownKeys` and spread exactly like
                    // a plain object's (PR #57 review P2).
                    // String keys on the target cannot exist:
                    // string writes always land in attributes.
                    let mut keys: Vec<JsValue> = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_entries(id) }
                            .into_iter()
                            .map(|(prop, _)| JsValue::from(JsString::from(prop)))
                            .collect(),
                        None => Vec::new(),
                    };
                    if let Some(target) = args.first().and_then(|v| v.as_object()) {
                        for key in target.own_property_keys(ctx)? {
                            if let PropertyKey::Symbol(symbol) = key {
                                keys.push(JsValue::from(symbol));
                            }
                        }
                    }
                    Ok(JsValue::from(JsArray::from_iter(keys, ctx)))
                }),
                js_string!("ownKeys"),
                1,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `getOwnPropertyDescriptor` trap: a present
                    // data property reports a writable,
                    // enumerable, configurable descriptor (so
                    // `Object.keys` / spread see it); absent
                    // properties read `undefined`. Symbols pass
                    // through to the target: a symbol stored
                    // there reports its descriptor, an absent
                    // one reads `undefined`.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        let Some(target) = args.first().and_then(|v| v.as_object()) else {
                            return Ok(JsValue::undefined());
                        };
                        if !target.has_own_property(symbol.clone(), ctx)? {
                            return Ok(JsValue::undefined());
                        }
                        let value = target.get(symbol, ctx)?;
                        return Ok(build_dataset_descriptor(ctx, value).into());
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::undefined());
                    };
                    let value = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_get(id, &prop) },
                        None => None,
                    };
                    match value {
                        Some(value) => Ok(build_dataset_descriptor(
                            ctx,
                            JsValue::from(JsString::from(value)),
                        )
                        .into()),
                        None => Ok(JsValue::undefined()),
                    }
                }),
                js_string!("getOwnPropertyDescriptor"),
                2,
            );
            let handler = handler.build();
            // Construct through the captured intrinsic; the
            // plain-object fallback only fires if the capture
            // somehow failed on a fresh context.
            let proxy_ctor = bridge.proxy_ctor.borrow().clone();
            match proxy_ctor {
                Some(ctor) => {
                    let proxy = ctor.construct(
                        &[target.into(), handler.into()],
                        None,
                        ctx,
                    )?;
                    Ok(proxy.into())
                }
                None => Ok(target.into()),
            }
        }),
    )
    .name(js_string!("get dataset"))
    .length(0)
    .constructor(false)
    .build();
    // The `firstChild` / `lastChild` / `nextSibling` /
    // `previousSibling` getters (Task 45) are built here with the
    // traversal getters for the same reason: they need
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. Unlike `firstElementChild` /
    // `lastElementChild` (Task 31) and `nextElementSibling` /
    // `previousElementSibling` (Task 27), they read the RAW
    // children list and so return text nodes as well as elements
    // — a text node reads as a handle built by
    // `build_element_object`, which is safe for text ids (every
    // getter range-checks, the dom helpers no-op for
    // non-elements, `nodeType` is 3, `nodeName` is `""`). Each
    // reads the live DOM at access time and returns the node, or
    // `null` with no active document / when there is no such node
    // / when this element is detached — never a panic.
    let get_first_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.first_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get firstChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_last_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.last_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get lastChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_next_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.next_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get nextSibling"))
    .length(0)
    .constructor(false)
    .build();
    let get_previous_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.previous_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get previousSibling"))
    .length(0)
    .constructor(false)
    .build();
    // The `nodeValue` accessor (Task 47) is built here with the
    // Task 32/33 accessors for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It is a live read/write accessor (getter
    // + setter), NOT read-only — following the Task 33
    // `value` / `checked` pattern, not the Task 42 read-only
    // pattern. The getter reads the live DOM at access time and
    // returns the text of a text node, or `null` for elements /
    // the document / no active document (standard DOM: `nodeValue`
    // is a string for text nodes and `null` for elements).
    // The setter writes through the matching `dom_css` helper,
    // which returns `true` only when the text actually changed,
    // so a same-value write never marks the DOM dirty; setting
    // on an element or the document is a safe no-op (the helper
    // returns `false`). Both work on detached nodes — only the
    // dirty marking is gated on connectedness. The `dom_css`
    // helpers range-check the arena index themselves
    // (`text_node_value` / `set_text_node_value`, plus
    // `is_connected`), so a stale handle can never panic.
    let get_node_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    doc.text_node_value(id)
                }
                None => None,
            };
            match value {
                Some(text) => Ok(JsValue::from(JsString::from(text))),
                None => Ok(JsValue::null()),
            }
        }),
    )
    .name(js_string!("get nodeValue"))
    .length(0)
    .constructor(false)
    .build();
    let set_node_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `node.nodeValue = val` (Task 47): a non-string value
            // is a safe no-op (`arg_string_strict`, no `ToString`
            // coercion). The `dom_css` helper reports whether the
            // text actually changed, so the DOM is marked dirty
            // only for a real change on a connected node.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_text_node_value(id, &val) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set nodeValue"))
    .length(1)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.property(
        js_string!("__dom_node_id"),
        JsValue::from(id.0 as f64),
        Attribute::all(),
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let text = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).set_text_content(id, text);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setText"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let text = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).inner_text(id) },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
        js_string!("getText"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Direct alias of `getText()`: returns the exact same value
            // via `doc.inner_text(id)`. Deliberately NOT coupled to
            // layout CSS visibility (display: none) — `js_runtime`
            // depends only on `dom_css` and `boa_engine`, never on
            // `layout` — so a hidden node's text reads identically here;
            // visibility-aware innerText is a follow-up task.
            let text = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).inner_text(id) },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
        js_string!("getInnerText"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let name = arg_string(args, 0, ctx)?;
            let value = arg_string(args, 1, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).set_attribute(id, name, value);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setAttribute"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let name = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).get_attribute(id, &name) },
                None => None,
            };
            match value {
                Some(value) => Ok(JsValue::from(JsString::from(value))),
                None => Ok(JsValue::null()),
            }
        }),
        js_string!("getAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.hasAttribute(name)` (Task 30): whether this
            // element has the attribute. A non-string, missing, or
            // empty argument is `false` without panic and without
            // `ToString` coercion (`arg_string_strict`). Works on
            // connected and detached elements, consistent with
            // `getAttribute`; no active document is `false`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            if name.is_empty() {
                return Ok(JsValue::from(false));
            }
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.has_attribute(id, &name)))
        }),
        js_string!("hasAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.removeAttribute(name)` (Task 30): removes the
            // attribute and returns `undefined`. A non-string,
            // missing, or empty argument is a safe no-op. The DOM is
            // marked dirty only when a connected element actually
            // lost an attribute (`is_connected(id) &&
            // remove_attribute(id, name)`, the Task 28 `remove()`
            // pattern), so removing a non-existent attribute or
            // removing one on a detached element never raises
            // `DomEpoch`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            if name.is_empty() {
                return Ok(JsValue::undefined());
            }
            if let Some(doc) = bridge.active_doc() {
                let connected = unsafe { (*doc).is_connected(id) };
                let removed = unsafe { (*doc).remove_attribute(id, &name) };
                if connected && removed {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.toggleAttribute(name, force)` (Task 37):
            // toggles the attribute and returns whether it is
            // present afterwards. A non-string, missing, or empty
            // name is `false` without mutation and without
            // `ToString` coercion (`arg_string_strict`). The
            // optional 2nd argument is `force`: `undefined` (or
            // missing) means flip, otherwise it is evaluated with
            // `to_boolean()` — so `0` / `null` coerce to `false`
            // and `'yes'` to `true`. The brief specifies this
            // coercion deliberately, unlike the Task 33 `checked`
            // setter, which used strict `as_boolean()`. The DOM
            // is marked dirty only when a connected element
            // actually gained or lost the attribute (`mutated &&
            // is_connected(id)`), so force no-ops and toggles on
            // detached elements never raise `DomEpoch`. No active
            // document is `false`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            if name.is_empty() {
                return Ok(JsValue::from(false));
            }
            let force_arg = args.get_or_undefined(1);
            let force = if force_arg.is_undefined() {
                None
            } else {
                Some(force_arg.to_boolean())
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let (present, mutated) = unsafe { (*doc).toggle_attribute(id, &name, force) };
            if connected && mutated {
                bridge.mutated.set(true);
            }
            Ok(JsValue::from(present))
        }),
        js_string!("toggleAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.getAttributeNames()` (Task 37): the
            // lexicographically sorted list of this element's
            // attribute names. Works on connected and detached
            // elements, consistent with `getAttribute` /
            // `hasAttribute` / `tagName` (no `is_connected`
            // gate, unlike the Task 27/36 query APIs).
            // Read-only: never marks the DOM dirty. No active
            // document is `[]`.
            let names = match bridge.active_doc() {
                Some(doc) => unsafe { &*doc }.attribute_names(id),
                None => Vec::new(),
            };
            Ok(JsValue::from(JsArray::from_iter(
                names.into_iter().map(|n| JsValue::from(JsString::from(n))),
                ctx,
            )))
        }),
        js_string!("getAttributeNames"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.hasAttributes()` (Task 41): `true` when
            // this element owns at least one attribute. Works on
            // connected and detached elements, consistent with
            // `getAttribute` / `hasAttribute` /
            // `getAttributeNames` (no `is_connected` gate).
            // Read-only: never marks the DOM dirty. No active
            // document is `false`.
            let has = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).has_attributes(id) },
                None => false,
            };
            Ok(JsValue::from(has))
        }),
        js_string!("hasAttributes"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                // Not a valid element handle: safely return undefined
                // without panicking or touching the DOM.
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if child_id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).append_child(id, child_id);
            }
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("appendChild"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.insertBefore(newNode, referenceNode)` (Task
            // 28): inserts `newNode` into this element's children
            // just before `referenceNode` — or at the end when it
            // is null / undefined / missing. A non-handle newNode,
            // an invalid referenceNode, no active document, or an
            // `insert_before` failure (cycle, or the reference is
            // not a child of this element) returns `null` without
            // mutating the DOM and without panicking. On success
            // the DOM is marked dirty like `appendChild` and the
            // handle for the inserted child is returned.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let ref_id = match args.get(1) {
                None => None,
                Some(v) if v.is_null_or_undefined() => None,
                Some(v) => match child_node_id(v, ctx) {
                    Some(ref_id) => Some(ref_id),
                    None => return Ok(JsValue::null()),
                },
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            if child_id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::null());
            }
            let inserted = unsafe { (*doc).insert_before(id, child_id, ref_id) };
            if !inserted {
                return Ok(JsValue::null());
            }
            // Inserting a node before itself is a successful no-op
            // in `insert_before`; it must not mark the DOM dirty or
            // advance the DomEpoch (PR #8 review).
            if ref_id != Some(child_id) {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("insertBefore"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                // The DOM is marked dirty only when a connected node
                // was actually detached, so `tab_renderer` raises
                // `DomEpoch` for visible changes only — removing an
                // already-detached element (or the root) is a safe
                // no-op that leaves the epoch alone (Task 28).
                let connected = unsafe { (*doc).is_connected(id) };
                let detached = unsafe { (*doc).remove_node(id) };
                if connected && detached {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("remove"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.before(node)` (Task 38): inserts `node`
            // just before this element under its parent. A missing
            // or non-handle argument, no active document, or a
            // helper failure (detached target, self, cycle) is a
            // safe no-op returning `undefined` without panicking.
            // The DOM is marked dirty only when the move affects
            // the live tree (connected target or connected
            // incoming node), so detached-to-detached moves never
            // raise `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                // Dirty when either side affects the live tree:
                // moving a connected node into a detached subtree
                // still changes the live tree (PR #43 review).
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).insert_before_sibling(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("before"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.after(node)` (Task 38): the exact same
            // pattern as `before`, inserting `node` just after
            // this element under its parent. Same no-op and
            // dirty rules; returns `undefined`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).insert_after_sibling(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("after"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.prepend(node)` (Task 39): inserts `node`
            // as this element's first child. A missing or
            // non-handle argument, no active document, or a
            // helper failure (out-of-range parent, text parent,
            // cycle, or already-first no-op) is a safe no-op
            // returning `undefined` without panicking. The DOM
            // is marked dirty only when the move affects the
            // live tree (connected parent or connected incoming
            // node), so detached-to-detached moves never raise
            // `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).prepend_child(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("prepend"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceWith(node)` (Task 39): replaces
            // this element under its parent with `node`. A
            // missing or non-handle argument, no active
            // document, or a helper failure (detached target,
            // self, cycle) is a safe no-op returning
            // `undefined` without panicking. Connectivity is
            // captured BEFORE the replacement, because the
            // replaced element is detached afterwards and
            // checking then would always read false; the DOM
            // is marked dirty only when the move affects the
            // live tree (connected target or connected incoming
            // node).
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || unsafe { (*doc).is_connected(child_id) };
                let replaced = unsafe { (*doc).replace_with_node(id, child_id) };
                if affects_live && replaced {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("replaceWith"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.append(node)` (Task 40): inserts `node`
            // as this element's last child. A missing or
            // non-handle argument, no active document, or a
            // helper failure (out-of-range parent, text parent,
            // cycle, or already-last no-op) is a safe no-op
            // returning `undefined` without panicking. The DOM
            // is marked dirty only when the move affects the
            // live tree (connected parent or connected incoming
            // node), so detached-to-detached moves never raise
            // `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || unsafe { (*doc).is_connected(child_id) };
                let appended = unsafe { (*doc).append_child_node(id, child_id) };
                if affects_live && appended {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("append"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceChildren(node)` (Task 40):
            // replaces all of this element's children with
            // `node`, or empties the element when called with
            // no argument. A missing first argument (undefined)
            // means `None`; any other non-handle value (null,
            // a number, a string) is a safe no-op returning
            // `undefined` without mutating the DOM. No active
            // document, or a helper failure (out-of-range
            // parent, text parent, cycle, or no-op), is likewise
            // a safe no-op. The DOM is marked dirty only when
            // the change affects the live tree (connected parent
            // or connected incoming node), so clearing a
            // detached subtree never raises `DomEpoch`.
            let new_child = if args.get_or_undefined(0).is_undefined() {
                None
            } else {
                match child_node_id(args.get_or_undefined(0), ctx) {
                    Some(child_id) => Some(child_id),
                    None => return Ok(JsValue::undefined()),
                }
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || new_child
                        .is_some_and(|nc| unsafe { (*doc).is_connected(nc) });
                let mutated = unsafe { (*doc).replace_children(id, new_child) };
                if affects_live && mutated {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("replaceChildren"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.insertAdjacentElement(position, element)`
            // (Task 41): unifies the Tasks 38–40 insertion
            // helpers under the standard DOM API. A non-string,
            // missing, or empty position, a missing or non-handle
            // element, no active document, or a helper failure
            // (invalid position, detached target for
            // beforebegin/afterend, self, cycle) returns `null`
            // without mutating the DOM and without panicking. On
            // success the DOM is marked dirty only when a
            // connected element was actually changed, and the
            // handle for the inserted element is returned (the
            // first binding in the loop to return a handle on
            // success instead of `undefined`).
            let Some(pos) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            if pos.is_empty() {
                return Ok(JsValue::null());
            }
            let Some(child_id) = child_node_id(args.get_or_undefined(1), ctx) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let affects_live = unsafe { (*doc).is_connected(id) }
                || unsafe { (*doc).is_connected(child_id) };
            let inserted = unsafe { (*doc).insert_adjacent_element(id, &pos, child_id) };
            if !inserted {
                return Ok(JsValue::null());
            }
            if affects_live {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("insertAdjacentElement"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _args, _ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.focus()` (Task 43): moves focus to this
            // element. No active document, or a helper failure
            // (out-of-range, detached, non-element, or an
            // already-focused no-op) is a safe no-op returning
            // `undefined` without panicking. The DOM is marked
            // dirty only when focus actually moved — and the
            // helper only moves focus to a connected element,
            // so a dirty mark always means a connected focus
            // change (which raises `DomEpoch`).
            if let Some(doc) = bridge.active_doc() {
                let moved = unsafe { (*doc).focus_element(id) };
                if moved {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("focus"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _args, _ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.blur()` (Task 43): removes focus from
            // this element. No active document, or a helper
            // failure (out-of-range or not-focused no-op) is a
            // safe no-op returning `undefined` without
            // panicking. The DOM is marked dirty only when a
            // connected element actually lost focus. Removal
            // already clears focus (bug #48), so blurring a
            // detached node is a no-op.
            if let Some(doc) = bridge.active_doc() {
                let blurred = unsafe { (*doc).blur_element(id) };
                if blurred && unsafe { (*doc).is_connected(id) } {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("blur"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).add_class(id, &class);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("addClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).remove_class(id, &class);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let now_present = match bridge.active_doc() {
                Some(doc) => {
                    let present = unsafe { (*doc).toggle_class(id, &class) };
                    bridge.mutated.set(true);
                    present
                }
                None => false,
            };
            Ok(JsValue::from(now_present))
        }),
        js_string!("toggleClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let event_type = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Validate first: an empty event type or a non-callable
            // second argument is a safe no-op — never a panic, and
            // nothing is registered. `JsValue::as_callable` is the
            // verified Boa 0.20 API (the Canvas sketch's
            // `arg.as_object().and_then(|o| o.as_callable()...)` does
            // not exist on `JsObject`).
            if event_type.is_empty() {
                return Ok(JsValue::undefined());
            }
            let Some(callback) = args
                .get(1)
                .and_then(|value| value.as_callable())
                .map(|object| object.clone())
            else {
                return Ok(JsValue::undefined());
            };
            // Each registration gets a fresh, monotonically
            // increasing ID (Review 2/3 P2, PR #6): the ID — not
            // the callback — is what `invoke_listeners` checks
            // for liveness, so a callback removed and then
            // re-registered during a dispatch is a NEW
            // registration and is skipped in that dispatch.
            let registration_id = bridge.next_listener_id.get();
            bridge.next_listener_id.set(registration_id + 1);
            bridge
                .listeners
                .borrow_mut()
                .entry((id, event_type))
                .or_default()
                .push((registration_id, callback));
            Ok(JsValue::undefined())
        }),
        js_string!("addEventListener"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let event_type = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Validate first, mirroring `addEventListener`: an empty
            // event type or a non-callable second argument is a safe
            // no-op — never a panic, and nothing is removed.
            if event_type.is_empty() {
                return Ok(JsValue::undefined());
            }
            let Some(callback) = args.get(1).and_then(|value| value.as_callable()) else {
                return Ok(JsValue::undefined());
            };
            // Remove every matching listener for (node, event type)
            // by JS object identity: `JsObject::equals` is GC-pointer
            // identity (verified against the Boa 0.20 source,
            // `object/jsobject.rs`), so the same function object
            // registered earlier is found, while a fresh
            // `function(){}` — a different object — is not. An
            // unregistered callback simply removes nothing. The
            // removal is by callback identity (all copies), not by
            // registration ID: `invoke_listeners` distinguishes
            // registrations by ID at dispatch time, but removal
            // itself still means "this callback is gone".
            let mut listeners = bridge.listeners.borrow_mut();
            if let Some(list) = listeners.get_mut(&(id, event_type)) {
                list.retain(|(_, registered)| !JsObject::equals(registered, &callback));
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeEventListener"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.querySelector` (Task 25):
            // first matching descendant only — the element itself is
            // never matched. A non-string selector, no active
            // document, or a detached element is `null`, never a
            // panic.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::null());
            }
            match doc.query_selector_within(id, &selector) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("querySelector"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.querySelectorAll` (Task 25):
            // all matching descendants in document order, as a static
            // `JsArray` snapshot. A non-string selector, no active
            // document, or a detached element is an empty array.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.query_selector_all_within(id, &selector);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("querySelectorAll"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.getElementsByTagName`
            // (Task 36): all descendant elements matching the tag,
            // in document order — the element itself is never
            // included. A non-string, missing, or empty tag, no
            // active document, or a detached element is an empty
            // array. Read-only: never marks the DOM dirty.
            let Some(tag) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.get_elements_by_tag_name(id, &tag);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByTagName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.getElementsByClassName`
            // (Task 36): all descendant elements whose `class`
            // attribute contains every whitespace-split token, in
            // document order — the element itself is never included.
            // A non-string, missing, or empty/whitespace-only
            // argument, no active document, or a detached element
            // is an empty array. Read-only: never marks the DOM
            // dirty.
            let Some(class_names) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.get_elements_by_class_name(id, &class_names);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByClassName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.matches` (Task 26): whether this element
            // matches a simple selector. A non-string or missing
            // selector, no active document, or a detached element
            // is `false` — never a panic, and never `ToString`
            // coercion (`arg_string_strict`).
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.matches_selector(id, &selector)))
        }),
        js_string!("matches"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.closest` (Task 26): the nearest ancestor
            // (or the element itself) matching a simple selector,
            // as a fresh element handle — or `null` when nothing
            // matches. A non-string or missing selector, no active
            // document, or a detached element is `null`, never a
            // panic.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.closest(id, &selector) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("closest"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.cloneNode(deep)` (Task 29): a detached copy
            // of this element. `deep` is optional and defaults to
            // false; when given it is evaluated with `to_boolean()`.
            // The DOM is NOT marked dirty — the clone is detached,
            // so the visible tree is unchanged and `tab_renderer`
            // must not raise `DomEpoch`. Listeners are not copied.
            // No active document or a failed clone is `null`, never
            // a panic.
            let deep = args.first().map(|v| v.to_boolean()).unwrap_or(false);
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            match unsafe { (*doc).clone_node(id, deep) } {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("cloneNode"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceChild(newChild, oldChild)` (Task 29):
            // replaces `oldChild` under this element with `newChild`
            // at the same position and returns the replaced node
            // (per the DOM standard). Invalid handles, no active
            // document, or a `replace_child` failure (cycle, or
            // `oldChild` is not a child of this element) returns
            // `null` without mutating the DOM and without panicking.
            // On success the DOM is marked dirty, following the
            // `insertBefore` pattern, and the handle for `oldChild`
            // is returned.
            let Some(new_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let Some(old_id) = args.get(1).and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            if new_id.0 >= unsafe { (*doc).nodes.len() }
                || old_id.0 >= unsafe { (*doc).nodes.len() }
            {
                return Ok(JsValue::null());
            }
            let replaced = unsafe { (*doc).replace_child(id, new_id, old_id) };
            if !replaced {
                return Ok(JsValue::null());
            }
            // Replacing a child with itself is a successful no-op
            // in `replace_child`; it must not mark the DOM dirty or
            // advance the DomEpoch (PR #8 review).
            if new_id != old_id {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, old_id).into())
        }),
        js_string!("replaceChild"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.contains(other)` (Task 31): whether `other`
            // is this element or a descendant of it. A missing,
            // null, undefined, or non-handle argument, or no active
            // document, is `false` — never a panic
            // (`child_node_id` returns `None` for all of those).
            // The `is_connected` gate lives in `doc.contains`, so
            // the Task 27 isolation contract holds: a detached
            // subtree never reports containment.
            let Some(other_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::from(false));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.contains(id, other_id)))
        }),
        js_string!("contains"),
        1,
    );
    // Live read-only traversal accessors (Task 27): the getters
    // above read the DOM at access time, so they track mutations.
    // `tagName` (Task 30), `firstElementChild` /
    // `lastElementChild` (Task 31), `childElementCount`
    // (Task 34), and `isConnected` / `nodeType` / `nodeName`
    // (Task 42) follow the same pattern, as do `firstChild` /
    // `lastChild` / `nextSibling` / `previousSibling` (Task 45)
    // — the text-node-inclusive versions of the Task 27/31
    // accessors.
    init.accessor(
        js_string!("parentElement"),
        Some(get_parent_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("children"),
        Some(get_children),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nextElementSibling"),
        Some(get_next_element_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("previousElementSibling"),
        Some(get_previous_element_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("tagName"),
        Some(get_tag_name),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("firstElementChild"),
        Some(get_first_element_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("lastElementChild"),
        Some(get_last_element_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only child/sibling accessors (Task 45):
    // `firstChild` / `lastChild` / `nextSibling` /
    // `previousSibling` read the RAW children list at access
    // time, so they return text nodes as well as elements —
    // unlike the Task 27/31 element-only accessors above.
    init.accessor(
        js_string!("firstChild"),
        Some(get_first_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("lastChild"),
        Some(get_last_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nextSibling"),
        Some(get_next_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("previousSibling"),
        Some(get_previous_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessors (Task 32): `id`,
    // `className`, and `textContent` are writable (no READONLY),
    // unlike the Task 27/30/31 read-only accessors above.
    init.accessor(
        js_string!("id"),
        Some(get_id),
        Some(set_id),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("className"),
        Some(get_class_name),
        Some(set_class_name),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("textContent"),
        Some(get_text_content),
        Some(set_text_content),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessors (Task 33): `value` and
    // `checked` are writable (no READONLY), like the Task 32
    // accessors above.
    init.accessor(
        js_string!("value"),
        Some(get_value),
        Some(set_value),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("checked"),
        Some(get_checked),
        Some(set_checked),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessor (Task 47): `nodeValue`
    // is writable (no READONLY), like the Task 32/33 accessors
    // above. It reads and writes text-node values only;
    // elements and the document read as `null` and ignore
    // writes (the `dom_css` helper returns `false` for them).
    init.accessor(
        js_string!("nodeValue"),
        Some(get_node_value),
        Some(set_node_value),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("childElementCount"),
        Some(get_child_element_count),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only node identity accessors (Task 42):
    // `isConnected`, `nodeType`, and `nodeName` read the live
    // DOM at access time and never mark it dirty, like the
    // Task 27/30/31/34 read-only accessors above.
    init.accessor(
        js_string!("isConnected"),
        Some(get_is_connected),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nodeType"),
        Some(get_node_type),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nodeName"),
        Some(get_node_name),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only `classList` accessor (Task 44): the getter
    // builds a fresh classList object per access; each of its
    // four methods reads the live arena at call time, so the
    // object behaves like the standard live `DOMTokenList`.
    init.accessor(
        js_string!("classList"),
        Some(get_class_list),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only `dataset` accessor (Task 48): the getter
    // builds a fresh Proxy per access whose traps read/write
    // the live `data-*` attributes, so the object behaves like
    // the standard live `DOMStringMap`.
    init.accessor(
        js_string!("dataset"),
        Some(get_dataset),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom_css::Document;

    fn doc_with(html: &str) -> Document {
        Document::parse_simple_html("https://example.test/", html)
    }

    #[test]
    fn eval_script_mutates_dom_via_get_element_by_id() {
        let mut doc = doc_with("<html><body><div id=\"status\">Unpaid</div></body></html>");
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(&mut doc, "document.getElementById(\"status\").setText(\"Paid\");")
            .expect("script should run");
        assert!(mutated, "setText must report dom_mutated");
        let status = doc.get_element_by_id("status").expect("status node exists");
        assert_eq!(doc.inner_text(status), "Paid");
    }

    #[test]
    fn onclick_handler_mutates_dom() {
        let mut doc = doc_with(
            "<html><body><div id=\"msg\">Waiting</div>\
             <button id=\"pay\" onclick=\"document.getElementById('msg').setText('Done')\">Pay</button>\
             </body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("pay")
            .and_then(|id| doc.get(id).agent_id)
            .expect("pay button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
            .expect("dispatch should succeed");
        assert!(report.dom_mutated, "onclick must set report.dom_mutated");
        let msg = doc.get_element_by_id("msg").expect("msg node exists");
        assert_eq!(doc.inner_text(msg), "Done");
    }

    #[test]
    fn script_with_less_than_operator_executes() {
        let mut doc = doc_with(
            "<html><body><p id=\"status\">Pending</p>\
             <script>for (let i = 0; i < 3; i++) {} document.getElementById(\"status\").setText(\"Ready\");</script>\
             </body></html>",
        );
        assert_eq!(
            doc.scripts.len(),
            1,
            "script containing `i < 3` must parse intact, got {:?}",
            doc.scripts
        );
        assert!(
            doc.scripts[0].contains("i < 3"),
            "script body must keep the `<` operator, got {:?}",
            doc.scripts[0]
        );
        let scripts = std::mem::take(&mut doc.scripts);
        let mut js = JsRuntime::new(100_000);
        let mut mutated = false;
        for script in &scripts {
            mutated |= js
                .eval_script(&mut doc, script)
                .expect("script with `<` operator must execute");
        }
        assert!(mutated, "setText must report dom_mutated");
        let status = doc.get_element_by_id("status").expect("status node exists");
        assert_eq!(doc.inner_text(status), "Ready");
    }

    #[test]
    fn infinite_loop_aborts_with_fuel_exhausted() {
        let mut doc = doc_with("<html><body></body></html>");
        let mut js = JsRuntime::new(100_000);
        let err = js
            .eval_script(&mut doc, "while (true) {}")
            .expect_err("infinite loop must abort cleanly");
        assert!(
            matches!(err, JsError::FuelExhausted(_)),
            "expected FuelExhausted, got {err:?}"
        );
    }

    #[test]
    fn script_state_persists_into_onclick_handler() {
        let mut doc = doc_with(
            "<html><body><p id=\"out\">Count: 0</p>\
             <button id=\"btn\" onclick=\"inc()\">Inc</button>\
             <script>let count = 0; function inc() { count += 1; document.getElementById('out').setText('Count: ' + count); }</script>\
             </body></html>",
        );
        let scripts = std::mem::take(&mut doc.scripts);
        assert_eq!(scripts.len(), 1, "page must carry one inline script");
        let mut js = JsRuntime::new(100_000);
        for script in &scripts {
            js.eval_script(&mut doc, script)
                .expect("inline script must execute");
        }
        let target = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        let out = doc.get_element_by_id("out").expect("out node exists");
        for expected in ["Count: 1", "Count: 2"] {
            js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
                .expect("click dispatch must succeed");
            assert_eq!(
                doc.inner_text(out),
                expected,
                "onclick handler must see the persistent `count` binding"
            );
        }
    }

    #[test]
    fn reset_for_navigation_clears_previous_js_globals() {
        let mut doc1 = doc_with("<html><body><p id=\"out\">?</p></body></html>");
        let mut js = JsRuntime::new(100_000);
        js.eval_script(&mut doc1, "var leaked = 'secret';")
            .expect("first document script must execute");
        js.reset_for_navigation();
        let mut doc2 = doc_with("<html><body><p id=\"out\">?</p></body></html>");
        js.eval_script(
            &mut doc2,
            "document.getElementById('out').setText(typeof leaked);",
        )
        .expect("second document script must execute");
        let out = doc2.get_element_by_id("out").expect("out node exists");
        assert_eq!(
            doc2.inner_text(out),
            "undefined",
            "`leaked` must not survive reset_for_navigation"
        );
    }

    #[test]
    fn runtime_recovers_after_fuel_exhausted() {
        let mut doc = doc_with("<html><body><p id=\"status\">Pending</p></body></html>");
        let mut js = JsRuntime::new(100_000);
        let err = js
            .eval_script(&mut doc, "while (true) {}")
            .expect_err("infinite loop must abort cleanly");
        assert!(
            matches!(err, JsError::FuelExhausted(_)),
            "expected FuelExhausted, got {err:?}"
        );
        let mutated = js
            .eval_script(
                &mut doc,
                "document.getElementById(\"status\").setText(\"Recovered\");",
            )
            .expect("runtime must stay usable after a fuel abort");
        assert!(mutated, "setText must report dom_mutated");
        let status = doc.get_element_by_id("status").expect("status node exists");
        assert_eq!(doc.inner_text(status), "Recovered");
    }

    #[test]
    fn submit_collects_named_inputs_into_get_query() {
        let mut doc = doc_with(
            "<html><body>\
             <form id=\"f\" action=\"/results\" onsubmit=\"document.getElementById('flag').setText('submitted')\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             <textarea name=\"note\">hi</textarea>\
             </form><p id=\"flag\">no</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/results?q=rust&note=hi"),
            "GET submission must append named fields in document order"
        );
        let flag = doc.get_element_by_id("flag").expect("flag node exists");
        assert_eq!(
            doc.inner_text(flag),
            "submitted",
            "onsubmit handler must run and mutate the DOM"
        );
    }


    #[test]
    fn submit_serializes_nested_fields_in_document_order() {
        // Bug #52: form serialization must be depth-first
        // document order. A nested earlier field with the same
        // name must precede a later direct field.
        let mut doc = doc_with(
            "<html><body>\
             <form action=\"/results\">\
             <div><span><input id=\"first\" name=\"tag\" value=\"nested-first\"></span></div>\
             <input name=\"tag\" value=\"direct-second\">\
             </form></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("first")
            .and_then(|id| doc.get(id).agent_id)
            .expect("first input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/results?tag=nested-first&tag=direct-second"),
            "nested earlier field must serialize before the later direct field"
        );
    }

    #[test]
    fn submit_puts_query_before_url_fragment() {
        // Bug #55: GET fields belong in the query, not inside
        // the fragment. Existing query params are kept and the
        // fragment stays last.
        for (action, expected) in [
            ("/results#summary", "/results?q=rust#summary"),
            ("/results?lang=en#summary", "/results?lang=en&q=rust#summary"),
            ("/results?lang=en", "/results?lang=en&q=rust"),
            ("/results?#summary", "/results?q=rust#summary"),
            ("/forms/inbox&", "/forms/inbox&?q=rust"),
            ("/results?text=Really?", "/results?text=Really?&q=rust"),
        ] {
            let mut doc = doc_with(&format!(
                "<html><body><form action=\"{action}\">\
                 <input id=\"q\" name=\"q\" value=\"rust\">\
                 </form></body></html>"
            ));
            let mut js = JsRuntime::new(100_000);
            let target = doc
                .get_element_by_id("q")
                .and_then(|id| doc.get(id).agent_id)
                .expect("q input has an agent id");
            let report = js
                .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
                .expect("submit dispatch must succeed");
            assert_eq!(
                report.requested_navigation.as_deref(),
                Some(expected),
                "action {action} must submit fields in the query before any fragment"
            );
        }
    }

    #[test]
    fn submit_excludes_password_inputs_from_query() {
        let mut doc = doc_with(
            "<html><body>\
             <form action=\"/results\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             <input name=\"pw\" type=\"password\" value=\"hunter2\">\
             <input value=\"novalue\">\
             </form></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/results?q=rust"),
            "password values must never land in the GET query string, and unnamed inputs are skipped"
        );
    }

    #[test]
    fn submit_post_form_does_not_navigate() {
        // Review 1/3 on PR #4: a form asking for POST must never be
        // sent as a GET — its field values would leak into the URL
        // and history. POST submission is unsupported, so the form
        // does not submit at all: no navigation, no query string.
        // The onsubmit handler still runs (it is a script handler,
        // not the submission itself).
        let mut doc = doc_with(
            "<html><body>\
             <form id=\"f\" action=\"/results\" method=\"post\" onsubmit=\"document.getElementById('flag').setText('submitted')\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             </form><p id=\"flag\">no</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "POST form must not navigate anywhere, and its values must not appear in a URL"
        );
        let flag = doc.get_element_by_id("flag").expect("flag node exists");
        assert_eq!(
            doc.inner_text(flag),
            "submitted",
            "onsubmit handler must still run even though the POST does not submit"
        );
    }

    #[test]
    fn submit_post_method_is_case_insensitive() {
        // HTML enumerated attributes are ASCII case-insensitive:
        // method="POST" is a POST form too.
        let mut doc = doc_with(
            "<html><body>\
             <form action=\"/results\" method=\"POST\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             </form></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "method=\"POST\" must not submit as GET either"
        );
    }

    #[test]
    fn submit_invalid_method_defaults_to_get() {
        // Per HTML, an absent or invalid method value submits as
        // GET — only an explicit (case-insensitive) "post" is held
        // back.
        let mut doc = doc_with(
            "<html><body>\
             <form action=\"/results\" method=\"dialog\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             </form></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/results?q=rust"),
            "an invalid method value must fall back to GET submission"
        );
    }

    #[test]
    fn js_create_element_append_child_and_remove_mutates_dom() {
        let mut doc = doc_with("<html><body><div id=\"container\"></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(
                &mut doc,
                "let p = document.createElement('p'); \
                 p.setAttribute('id', 'dyn'); p.setText('Hello'); \
                 document.getElementById('container').appendChild(p);",
            )
            .expect("createElement/appendChild script must run");
        assert!(mutated, "createElement/appendChild must report dom_mutated");
        let dyn_id = doc.get_element_by_id("dyn").expect("dyn node exists");
        let container = doc
            .get_element_by_id("container")
            .expect("container node exists");
        assert!(
            doc.get(container).children.contains(&dyn_id),
            "appended <p> must be a child of #container"
        );
        assert_eq!(doc.inner_text(dyn_id), "Hello");
        // Verify through the JS-side getter, not just the Rust view.
        js.eval_script(
            &mut doc,
            "if (document.getElementById('dyn').getText() !== 'Hello') \
             { throw new Error('dyn text mismatch'); }",
        )
        .expect("getElementById('dyn').getText() must be 'Hello'");

        js.eval_script(&mut doc, "document.getElementById('dyn').remove();")
            .expect("remove() script must run");
        assert!(
            !doc.get(container).children.contains(&dyn_id),
            "removed <p> must leave #container's children"
        );
        assert_eq!(
            doc.get(dyn_id).parent,
            None,
            "removed <p> must be detached"
        );
    }


    #[test]
    fn js_append_child_ignores_invalid_argument_without_panicking() {
        let mut doc = doc_with(
            "<html><body><div id=\"container\"><p id=\"kid\">Kid</p></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let result = js.eval_script(
            &mut doc,
            "let c = document.getElementById('container'); \
             c.appendChild(null); c.appendChild({}); c.appendChild(42); c.appendChild('x');",
        );
        assert!(
            result.is_ok(),
            "appendChild with invalid arguments must complete without error, got {result:?}"
        );
        let container = doc
            .get_element_by_id("container")
            .expect("container node exists");
        let kid = doc.get_element_by_id("kid").expect("kid node exists");
        assert_eq!(
            doc.get(container).children,
            vec![kid],
            "invalid appendChild calls must not corrupt #container's children"
        );
    }

    #[test]
    fn js_query_selector_and_class_toggling_update_dom() {
        let mut doc = doc_with(
            "<html><body><div id=\"box\" class=\"card\">Hi</div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // querySelector by class, id, and tag must all resolve the same
        // element; class helpers must update the class attribute.
        let mutated = js
            .eval_script(
                &mut doc,
                "let el = document.querySelector('.card'); \
                 if (el === null) { throw new Error('.card must resolve'); } \
                 if (document.querySelector('#box') === null) { throw new Error('#box must resolve'); } \
                 if (document.querySelector('div') === null) { throw new Error('div must resolve'); } \
                 if (document.querySelector('DIV') === null) { throw new Error('DIV must resolve case-insensitively'); } \
                 el.addClass('active'); \
                 el.toggleClass('hidden'); \
                 el.removeClass('active');",
            )
            .expect("querySelector/class script must run");
        assert!(mutated, "class toggling must report dom_mutated");
        let box_id = doc.get_element_by_id("box").expect("box node exists");
        assert_eq!(
            doc.get_attribute(box_id, "class").as_deref(),
            Some("card hidden"),
            "class attribute must be 'card hidden' after add/toggle/remove, got {:?}",
            doc.get_attribute(box_id, "class")
        );
        // toggleClass returns a boolean: removing 'hidden' returns
        // false, adding it back returns true.
        js.eval_script(
            &mut doc,
            // NOTE: `el` is still bound from the previous eval in this
            // persistent context — redeclaring `let el` here would be a
            // SyntaxError (lexical redeclaration), so reuse it.
            "if (el.toggleClass('hidden') !== false) { throw new Error('toggling off must return false'); } \
             if (el.toggleClass('hidden') !== true) { throw new Error('toggling on must return true'); }",
        )
        .expect("toggleClass return values must be booleans");
        assert_eq!(
            doc.get_attribute(box_id, "class").as_deref(),
            Some("card hidden"),
            "class attribute must be back to 'card hidden' after two toggles"
        );
    }


    #[test]
    fn js_query_selector_returns_null_for_missing_or_detached() {
        let mut doc = doc_with(
            "<html><body><p id=\"target\">T</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let result = js.eval_script(
            &mut doc,
            "document.getElementById('target').remove(); \
             if (document.getElementById('target') !== null) { throw new Error('getElementById must be null after remove'); } \
             if (document.querySelector('#target') !== null) { throw new Error('querySelector must be null after remove'); } \
             if (document.querySelector('.missing') !== null) { throw new Error('missing class must be null'); } \
             if (document.querySelector('#nope') !== null) { throw new Error('missing id must be null'); } \
             if (document.querySelector('') !== null) { throw new Error('empty selector must be null'); }",
        );
        assert!(
            result.is_ok(),
            "null checks must complete without error, got {result:?}"
        );
        assert_eq!(
            doc.get_element_by_id("target"),
            None,
            "removed #target must be invisible to the Rust-side lookup too"
        );
    }

    #[test]
    fn add_event_listener_click_and_input_fire_multiple_callbacks() {
        let mut doc = doc_with(
            "<html><body><button id=\"btn\">Go</button>\
             <input id=\"field\" value=\"\">\
             <p id=\"log\"></p><p id=\"seen\"></p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Two click listeners on #btn must run in registration order
        // (each appends its marker to #log), and one input listener on
        // #field must observe the updated value.
        js.eval_script(
            &mut doc,
            "document.getElementById('btn').addEventListener('click', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '1'); }); \
             document.getElementById('btn').addEventListener('click', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '2'); }); \
             document.getElementById('field').addEventListener('input', function() { \
             document.getElementById('seen').setText(document.getElementById('field').getAttribute('value')); });",
        )
        .expect("addEventListener registration script must run");
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("click dispatch must succeed");
        assert!(report.dom_mutated, "click listeners must set report.dom_mutated");
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "12",
            "both click listeners must run in registration order, got {:?}",
            doc.inner_text(log)
        );
        // Input: dispatch with a new value; the listener must observe
        // the updated input value and DOM state via getAttribute('value').
        let field = doc
            .get_element_by_id("field")
            .and_then(|id| doc.get(id).agent_id)
            .expect("field input has an agent id");
        let report = js
            .dispatch_synthetic_event(
                &mut doc,
                SyntheticEvent::Input {
                    target: field,
                    new_value: "hello".to_string(),
                },
            )
            .expect("input dispatch must succeed");
        assert!(report.dom_mutated, "input listener must set report.dom_mutated");
        let seen = doc.get_element_by_id("seen").expect("seen node exists");
        assert_eq!(
            doc.inner_text(seen),
            "hello",
            "input listener must observe the updated input value, got {:?}",
            doc.inner_text(seen)
        );
        // The Rust-side view agrees: the `value` field and the
        // `value` attribute stay in sync after an Input dispatch.
        let field_id = doc.get_element_by_id("field").expect("field node exists");
        assert_eq!(doc.get(field_id).value.as_deref(), Some("hello"));
        assert_eq!(
            doc.get_attribute(field_id, "value").as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn add_event_listener_ignores_non_callable_and_resets_on_navigation() {
        let mut doc = doc_with(
            "<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Non-callable callbacks and an empty event type are safe
        // no-ops: they must not error, panic, or register anything.
        let result = js.eval_script(
            &mut doc,
            "let btn = document.getElementById('btn'); \
             btn.addEventListener('click', null); \
             btn.addEventListener('click', 123); \
             btn.addEventListener('click', 'not a function'); \
             btn.addEventListener('', function() {}); \
             btn.addEventListener('click', function() { document.getElementById('out').setText('Fired'); });",
        );
        assert!(
            result.is_ok(),
            "non-callable addEventListener calls must complete without error, got {result:?}"
        );
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("click dispatch must succeed");
        let out = doc.get_element_by_id("out").expect("out node exists");
        assert_eq!(
            doc.inner_text(out),
            "Fired",
            "the valid listener must still fire after the no-op registrations"
        );
        // reset_for_navigation clears all registered listeners: the
        // old listener must no longer fire on the next document.
        js.reset_for_navigation();
        let mut doc2 = doc_with(
            "<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>",
        );
        let btn2 = doc2
            .get_element_by_id("btn")
            .and_then(|id| doc2.get(id).agent_id)
            .expect("doc2 btn button has an agent id");
        js.dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: btn2 })
            .expect("click dispatch on the new document must succeed");
        let out2 = doc2.get_element_by_id("out").expect("doc2 out node exists");
        assert_eq!(
            doc2.inner_text(out2),
            "Idle",
            "registered listener must not survive reset_for_navigation"
        );
    }

    #[test]
    fn add_event_listener_submit_fires_on_target_then_form() {
        // Extra test beyond the brief's three (same Task 13 precedent:
        // the standing test standard requires every new dispatch path
        // to be covered, and the brief's three tests never exercise
        // "submit" listeners). Covers Gemini's clarification 2:
        // target first, then the enclosing <form>.
        //
        // The clarification's dedupe case (target IS the form) is not
        // exercised here: `infer_semantic_role` assigns no role to
        // <form>, so a form has no `AgentNodeId` and can never be a
        // `SyntheticEvent::Submit` target through the dispatch path
        // (targets resolve via `lookup_agent_node`). The
        // `form_id != dom_id` guard in dispatch stays as cheap
        // defense-in-depth for a future form role.
        let mut doc = doc_with(
            "<html><body><form id=\"f\" action=\"/go\">\
             <input id=\"q\" name=\"q\" value=\"x\"></form><p id=\"log\"></p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "document.getElementById('q').addEventListener('submit', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + 'T'); }); \
             document.getElementById('f').addEventListener('submit', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + 'F'); });",
        )
        .expect("submit listener registration must run");
        let q = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
            .expect("submit dispatch must succeed");
        assert!(report.dom_mutated, "submit listeners must set report.dom_mutated");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/go?q=x"),
            "GET submission must still work after listener dispatch"
        );
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "TF",
            "submit listeners must fire target first, then the enclosing form, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn get_attribute_returns_value_or_null_and_tracks_set_attribute() {
        let mut doc = doc_with(
            "<html><body><div id=\"box\" data-state=\"closed\">Box</div>\
             <button id=\"btn\" onclick=\"this.setAttribute('data-state', 'open')\">Go</button>\
             <form id=\"f\" action=\"/go\" onsubmit=\"this.setAttribute('data-submitted', 'yes')\">\
             <input id=\"q\" name=\"q\" value=\"x\"></form>\
             </body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Direct setAttribute/getAttribute round-trip, and a missing
        // attribute must read back as null (not undefined).
        js.eval_script(
            &mut doc,
            "let boxEl = document.getElementById('box'); \
             if (boxEl.getAttribute('data-state') !== 'closed') { throw new Error('initial data-state must be closed'); } \
             boxEl.setAttribute('data-state', 'open'); \
             if (boxEl.getAttribute('data-state') !== 'open') { throw new Error('setAttribute must be visible via getAttribute'); } \
             if (boxEl.getAttribute('data-missing') !== null) { throw new Error('missing attribute must be null, not undefined'); }",
        )
        .expect("attribute round-trip script must run");
        // `this` in an inline onclick binds to the clicked element:
        // the handler's setAttribute must land on #btn itself.
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("click dispatch must succeed");
        assert!(report.dom_mutated, "onclick must set report.dom_mutated");
        js.eval_script(
            &mut doc,
            "if (document.getElementById('btn').getAttribute('data-state') !== 'open') { throw new Error('onclick this.setAttribute must land on the clicked element'); }",
        )
        .expect("onclick this-binding check must run");
        // `this` in an inline onsubmit binds to the <form> element
        // owning the handler (not the submit target inside it).
        let q = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/go?q=x"),
            "GET submission must still work after the onsubmit handler runs"
        );
        js.eval_script(
            &mut doc,
            "if (document.getElementById('f').getAttribute('data-submitted') !== 'yes') { throw new Error('onsubmit this.setAttribute must land on the form'); }",
        )
        .expect("onsubmit this-binding check must run");
        // A detached element keeps its own attributes (browser
        // behavior: removal detaches the node, it does not wipe it),
        // and they must not leak onto the parent it left.
        js.eval_script(
            &mut doc,
            "let el = document.createElement('span'); \
             el.setAttribute('data-x', 'detached'); \
             document.getElementById('box').appendChild(el); \
             el.remove(); \
             if (el.getAttribute('data-x') !== 'detached') { throw new Error('detached element must keep its own attributes'); } \
             if (document.getElementById('box').getAttribute('data-x') !== null) { throw new Error('detached attribute must not leak onto the parent'); }",
        )
        .expect("detached-attribute script must run");
    }

    #[test]
    fn inner_text_and_get_text_reflect_updated_text_content() {
        let mut doc = doc_with("<html><body><p id=\"msg\">Before</p></body></html>");
        let mut js = JsRuntime::new(100_000);
        // setText updates the text; both readers must reflect it, and
        // getInnerText() must be a direct alias of getText() — the same
        // value from doc.inner_text, with no layout-visibility coupling.
        js.eval_script(
            &mut doc,
            "let msg = document.getElementById('msg'); \
             msg.setText('Updated'); \
             if (msg.getText() !== 'Updated') { throw new Error('getText must reflect setText'); } \
             if (msg.getInnerText() !== 'Updated') { throw new Error('getInnerText must reflect setText'); } \
             if (msg.getInnerText() !== msg.getText()) { throw new Error('getInnerText must be a direct alias of getText'); }",
        )
        .expect("innerText script must run");
        let msg = doc.get_element_by_id("msg").expect("msg node exists");
        assert_eq!(doc.inner_text(msg), "Updated");
    }

    #[test]
    fn prevent_default_cancels_link_navigation_and_form_submit() {
        // Per Gemini's clarification answer (2026-12-11 09:45 WIB):
        // the click listener BOTH calls `e.preventDefault()` AND
        // mutates the DOM, so this test asserts
        // `requested_navigation == None` AND `dom_mutated == true`
        // in the same dispatch — NOT `dom_mutated == false`.
        let mut doc = doc_with(
            "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"msg\">Initial</p>\
             <form id=\"f\" action=\"/go\">\
             <input id=\"q\" name=\"q\" value=\"x\"></form></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "document.getElementById('lnk').addEventListener('click', function(e) { \
             if (e.type !== 'click') { throw new Error('event type must be click'); } \
             e.preventDefault(); \
             document.getElementById('msg').setText('Prevented'); }); \
             document.getElementById('q').addEventListener('submit', function(e) { \
             if (e.type !== 'submit') { throw new Error('event type must be submit'); } \
             e.preventDefault(); });",
        )
        .expect("preventDefault listener registration must run");
        let lnk = doc
            .get_element_by_id("lnk")
            .and_then(|id| doc.get(id).agent_id)
            .expect("lnk link has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "preventDefault on a link click must suppress the /next navigation"
        );
        assert!(
            report.dom_mutated,
            "the click listener's DOM update must still set report.dom_mutated"
        );
        let msg = doc.get_element_by_id("msg").expect("msg node exists");
        assert_eq!(
            doc.inner_text(msg),
            "Prevented",
            "the click listener must have run (and observed e.type == 'click'), got {:?}",
            doc.inner_text(msg)
        );
        // Submit: the listener prevents the default GET submission,
        // so no navigation is requested even though the form has an
        // action and a named input.
        let q = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "preventDefault on submit must suppress the /go GET submission"
        );
        // A fresh dispatch starts with default_prevented reset: a
        // second click with no preventing listener must navigate.
        // (The listener is still registered, so re-register the page
        // without it instead — see the reset check below via a new
        // runtime on a plain link.)
        let mut doc2 = doc_with("<html><body><a id=\"lnk\" href=\"/next\">Go</a></body></html>");
        let mut js2 = JsRuntime::new(100_000);
        let lnk2 = doc2
            .get_element_by_id("lnk")
            .and_then(|id| doc2.get(id).agent_id)
            .expect("doc2 lnk link has an agent id");
        let report2 = js2
            .dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: lnk2 })
            .expect("doc2 click dispatch must succeed");
        assert_eq!(
            report2.requested_navigation.as_deref(),
            Some("/next"),
            "without a preventing listener, a link click must still navigate"
        );
    }

    #[test]
    fn remove_event_listener_stops_callback_and_ignores_unknown() {
        let mut doc = doc_with(
            "<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // A named function, registered once: each click appends one
        // '!' so repeated firings are observable (a plain setText
        // would be idempotent and hide a second firing).
        js.eval_script(
            &mut doc,
            "function fn() { \
             document.getElementById('out').setText(document.getElementById('out').getText() + '!'); } \
             document.getElementById('btn').addEventListener('click', fn);",
        )
        .expect("listener registration must run");
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("first click dispatch must succeed");
        let out = doc.get_element_by_id("out").expect("out node exists");
        assert_eq!(
            doc.inner_text(out),
            "Idle!",
            "the listener must fire on the first click, got {:?}",
            doc.inner_text(out)
        );
        // Remove by the same function object: the second click must
        // not fire it again.
        js.eval_script(
            &mut doc,
            "document.getElementById('btn').removeEventListener('click', fn);",
        )
        .expect("removeEventListener must run");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("second click dispatch must succeed");
        let out = doc.get_element_by_id("out").expect("out node exists");
        assert_eq!(
            doc.inner_text(out),
            "Idle!",
            "the removed listener must not fire on the second click, got {:?}",
            doc.inner_text(out)
        );
        // Non-callable, unregistered, and already-removed callbacks
        // are safe no-ops without panicking; a click afterwards must
        // still dispatch cleanly.
        let result = js.eval_script(
            &mut doc,
            "let btn = document.getElementById('btn'); \
             btn.removeEventListener('click', null); \
             btn.removeEventListener('click', function() {}); \
             btn.removeEventListener('click', fn); \
             btn.removeEventListener('', fn);",
        );
        assert!(
            result.is_ok(),
            "removeEventListener no-op calls must complete without error, got {result:?}"
        );
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("third click dispatch must succeed");
        let out = doc.get_element_by_id("out").expect("out node exists");
        assert_eq!(
            doc.inner_text(out),
            "Idle!",
            "no listener must fire after removal, got {:?}",
            doc.inner_text(out)
        );
    }

    #[test]
    fn stop_immediate_propagation_halts_remaining_listeners_same_target() {
        let mut doc = doc_with(
            "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"first\">Idle</p>\
             <p id=\"second\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Listener 1 mutates the DOM, calls `e.preventDefault()`,
        // checks the live `e.defaultPrevented` getter, then halts
        // the dispatch. Listener 2 would set #second to "Second"
        // if it ever ran. A snapshot `defaultPrevented` would fail
        // the `!== true` check and throw before
        // `stopImmediatePropagation()` is reached, so listener 2
        // would run and the test would catch it.
        js.eval_script(
            &mut doc,
            "document.getElementById('lnk').addEventListener('click', function(e) { \
             document.getElementById('first').setText('First'); \
             e.preventDefault(); \
             if (e.defaultPrevented !== true) { throw new Error('defaultPrevented must be true after preventDefault'); } \
             e.stopImmediatePropagation(); }); \
             document.getElementById('lnk').addEventListener('click', function(e) { \
             document.getElementById('second').setText('Second'); });",
        )
        .expect("listener registration must run");
        let lnk = doc
            .get_element_by_id("lnk")
            .and_then(|id| doc.get(id).agent_id)
            .expect("lnk link has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "preventDefault in listener 1 must suppress the /next navigation"
        );
        assert!(
            report.dom_mutated,
            "listener 1's DOM update must set report.dom_mutated"
        );
        let first = doc.get_element_by_id("first").expect("first node exists");
        assert_eq!(
            doc.inner_text(first),
            "First",
            "listener 1 must have run, got {:?}",
            doc.inner_text(first)
        );
        let second = doc.get_element_by_id("second").expect("second node exists");
        assert_eq!(
            doc.inner_text(second),
            "Idle",
            "listener 2 must NOT have run after stopImmediatePropagation, got {:?}",
            doc.inner_text(second)
        );
    }

    #[test]
    fn stop_propagation_and_default_prevented_flag_reset_between_dispatches() {
        let mut doc = doc_with(
            "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Listener 1: `defaultPrevented` starts false, becomes
        // true after `preventDefault()`, then `stopPropagation()`
        // — which must still let listener 2 on the same target
        // run. Listener 2 appends a marker, proving it ran.
        js.eval_script(
            &mut doc,
            "document.getElementById('lnk').addEventListener('click', function(e) { \
             if (e.defaultPrevented !== false) { throw new Error('defaultPrevented must start false'); } \
             e.preventDefault(); \
             if (e.defaultPrevented !== true) { throw new Error('defaultPrevented must be true after preventDefault'); } \
             e.stopPropagation(); \
             document.getElementById('log').setText('One'); }); \
             document.getElementById('lnk').addEventListener('click', function(e) { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+Two'); });",
        )
        .expect("listener registration must run");
        let lnk = doc
            .get_element_by_id("lnk")
            .and_then(|id| doc.get(id).agent_id)
            .expect("lnk link has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "preventDefault must suppress the /next navigation"
        );
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "One+Two",
            "stopPropagation must let the second listener on the same target run, got {:?}",
            doc.inner_text(log)
        );
        // The propagation flag itself was set by listener 1. It is
        // not JS-visible, so it is checked Rust-side here (in-crate
        // test); `stopPropagation()` must not set the immediate
        // flag, which would have halted listener 2.
        assert!(
            js.bridge.propagation_stopped.get(),
            "stopPropagation must set the propagation flag"
        );
        assert!(
            js.bridge.default_prevented.get(),
            "preventDefault must set the default-prevented flag"
        );
        assert!(
            !js.bridge.immediate_propagation_stopped.get(),
            "stopPropagation must not set the immediate flag"
        );
        // A subsequent dispatch on a fresh runtime/doc without
        // listeners restores normal behavior: the link navigates
        // and no flag leaks across dispatches.
        let mut doc2 = doc_with("<html><body><a id=\"lnk\" href=\"/next\">Go</a></body></html>");
        let mut js2 = JsRuntime::new(100_000);
        let lnk2 = doc2
            .get_element_by_id("lnk")
            .and_then(|id| doc2.get(id).agent_id)
            .expect("doc2 lnk link has an agent id");
        let report2 = js2
            .dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: lnk2 })
            .expect("doc2 click dispatch must succeed");
        assert_eq!(
            report2.requested_navigation.as_deref(),
            Some("/next"),
            "without a preventing listener, a link click must still navigate"
        );
        assert!(
            !js2.bridge.default_prevented.get(),
            "default_prevented must not leak into a fresh dispatch"
        );
        assert!(
            !js2.bridge.propagation_stopped.get(),
            "propagation_stopped must not leak into a fresh dispatch"
        );
        assert!(
            !js2.bridge.immediate_propagation_stopped.get(),
            "immediate_propagation_stopped must not leak into a fresh dispatch"
        );
    }

    #[test]
    fn click_bubbles_from_child_to_parent_with_target_and_current_target() {
        let mut doc = doc_with(
            "<html><body><div id=\"parent\"><button id=\"child\">Tap</button></div>\
             <p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // The #child listener runs first and must see
        // target == currentTarget == #child; the #parent listener
        // runs second (bubbling) and must see target == #child
        // but currentTarget == #parent. A dispatch that never
        // bubbled would leave #log at "child"; a dispatch that
        // passed the wrong nodes would throw inside a listener
        // and the DOM update after the throw would never land.
        js.eval_script(
            &mut doc,
            "document.getElementById('child').addEventListener('click', function(e) { \
             if (e.target.getAttribute('id') !== 'child') { throw new Error('child listener: event.target must be #child'); } \
             if (e.currentTarget.getAttribute('id') !== 'child') { throw new Error('child listener: event.currentTarget must be #child'); } \
             document.getElementById('log').setText('child'); }); \
             document.getElementById('parent').addEventListener('click', function(e) { \
             if (e.target.getAttribute('id') !== 'child') { throw new Error('parent listener: event.target must be #child'); } \
             if (e.currentTarget.getAttribute('id') !== 'parent') { throw new Error('parent listener: event.currentTarget must be #parent'); } \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
        )
        .expect("listener registration must run");
        let child = doc
            .get_element_by_id("child")
            .and_then(|id| doc.get(id).agent_id)
            .expect("child button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
            .expect("click dispatch must succeed");
        assert!(
            report.dom_mutated,
            "bubbling listeners must set report.dom_mutated"
        );
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "child+parent",
            "click must run #child first then bubble to #parent, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn click_stop_propagation_halts_ancestor_bubbling_and_resets_on_next_dispatch() {
        let mut doc = doc_with(
            "<html><body><div id=\"parent\"><button id=\"child\">A</button><button id=\"sibling\">B</button></div>\
             <p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // #child stops propagation (parent must not run); #sibling
        // does not, so its click must bubble to #parent. Both
        // dispatches run on this SAME JsRuntime instance: the
        // second dispatch proves the propagation flag was reset
        // at dispatch entry (Gemini's non-blocking note on Task
        // 22 — the reset check there ran on a fresh runtime).
        js.eval_script(
            &mut doc,
            "document.getElementById('child').addEventListener('click', function(e) { \
             e.stopPropagation(); document.getElementById('log').setText('child'); }); \
             document.getElementById('sibling').addEventListener('click', function(e) { \
             document.getElementById('log').setText('sibling'); }); \
             document.getElementById('parent').addEventListener('click', function(e) { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
        )
        .expect("listener registration must run");
        let child = doc
            .get_element_by_id("child")
            .and_then(|id| doc.get(id).agent_id)
            .expect("child button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
            .expect("first click dispatch must succeed");
        assert!(
            report.dom_mutated,
            "first click must set report.dom_mutated"
        );
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "child",
            "stopPropagation on #child must halt ancestor bubbling, got {:?}",
            doc.inner_text(log)
        );
        assert!(
            js.bridge.propagation_stopped.get(),
            "stopPropagation must have set the propagation flag"
        );
        // Second dispatch on the SAME runtime: click #sibling,
        // whose listener does not stop propagation — the click
        // must bubble to #parent cleanly.
        let sibling = doc
            .get_element_by_id("sibling")
            .and_then(|id| doc.get(id).agent_id)
            .expect("sibling button has an agent id");
        let report2 = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: sibling })
            .expect("second click dispatch must succeed");
        assert!(
            report2.dom_mutated,
            "second click must set report.dom_mutated"
        );
        assert_eq!(
            doc.inner_text(log),
            "sibling+parent",
            "second dispatch on the same runtime must bubble to #parent after the flag reset, got {:?}",
            doc.inner_text(log)
        );
        assert!(
            !js.bridge.propagation_stopped.get(),
            "propagation_stopped must be false after the second dispatch"
        );
    }

    #[test]
    fn add_event_listener_binds_this_to_current_target_during_bubbling() {
        let mut doc = doc_with(
            "<html><body><div id=\"parent\"><button id=\"child\">Tap</button></div>\
             <p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `this` inside a regular function(e) listener must be
        // the currentTarget element handle: #child on the target
        // node, #parent once the click bubbles — and it must be
        // the SAME object as e.currentTarget, not a second
        // handle for the same node. A listener that saw `this`
        // as undefined/global would throw on `this.getAttribute`
        // and the DOM update after the throw would never land.
        js.eval_script(
            &mut doc,
            "document.getElementById('child').addEventListener('click', function(e) { \
             if (this.getAttribute('id') !== 'child') { throw new Error('child listener: this must be #child'); } \
             if (this !== e.currentTarget) { throw new Error('child listener: this must be e.currentTarget'); } \
             if (e.target.getAttribute('id') !== 'child') { throw new Error('child listener: event.target must be #child'); } \
             document.getElementById('log').setText('child'); }); \
             document.getElementById('parent').addEventListener('click', function(e) { \
             if (this.getAttribute('id') !== 'parent') { throw new Error('parent listener: this must be #parent'); } \
             if (this !== e.currentTarget) { throw new Error('parent listener: this must be e.currentTarget'); } \
             if (e.target.getAttribute('id') !== 'child') { throw new Error('parent listener: event.target must be #child'); } \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
        )
        .expect("listener registration must run");
        let child = doc
            .get_element_by_id("child")
            .and_then(|id| doc.get(id).agent_id)
            .expect("child button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
            .expect("click dispatch must succeed");
        assert!(
            report.dom_mutated,
            "bubbling listeners must set report.dom_mutated"
        );
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "child+parent",
            "click must run #child first then bubble to #parent, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn click_on_child_inside_anchor_navigates_unless_prevented() {
        let mut doc = doc_with(
            "<html><body><a id=\"lnk\" href=\"/next\"><span id=\"lbl\">Go</span></a></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let lbl = doc
            .get_element_by_id("lbl")
            .and_then(|id| doc.get(id).agent_id)
            .expect("span has an agent id");
        // No listeners: clicking the span inside the link must
        // resolve the navigation from the nearest ancestor <a>
        // with an href (Task 24) — previously only the directly
        // clicked node's href was used, so this click navigated
        // nowhere.
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lbl })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/next"),
            "click on a child inside <a href> must navigate to the link, got {:?}",
            report.requested_navigation
        );
        // With a preventDefault listener on the span itself, the
        // same click on the SAME runtime/doc must navigate nowhere.
        js.eval_script(
            &mut doc,
            "document.getElementById('lbl').addEventListener('click', function(e) { e.preventDefault(); });",
        )
        .expect("listener registration must run");
        let report2 = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lbl })
            .expect("second click dispatch must succeed");
        assert_eq!(
            report2.requested_navigation, None,
            "preventDefault on the child listener must cancel the ancestor link navigation, got {:?}",
            report2.requested_navigation
        );
    }

    #[test]
    fn canceled_checkbox_click_keeps_checked_state() {
        // Review 1/3 P1 (PR #6): the checked flip is the click's
        // default action, so a listener that calls
        // `preventDefault()` must cancel it. `checked` is not
        // JS-visible, so it is asserted Rust-side here.
        let mut doc = doc_with(
            "<html><body><input type=\"checkbox\" id=\"box\"><p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "document.getElementById('box').addEventListener('click', function(e) { \
             e.preventDefault(); \
             document.getElementById('log').setText('Prevented'); });",
        )
        .expect("listener registration must run");
        let box_id = doc.get_element_by_id("box").expect("box node exists");
        assert_eq!(
            doc.get(box_id).checked,
            Some(false),
            "the checkbox starts unchecked"
        );
        let target = doc
            .get(box_id)
            .agent_id
            .expect("box checkbox has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
            .expect("click dispatch must succeed");
        assert_eq!(
            doc.get(box_id).checked,
            Some(false),
            "a canceled checkbox click must leave checked unchanged, got {:?}",
            doc.get(box_id).checked
        );
        // The preventing listener itself still ran.
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "Prevented",
            "the listener must have run, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn uncanceled_checkbox_click_toggles_checked_state() {
        // Review 1/3 P1 (PR #6): without `preventDefault()`, a
        // click flips `checked` — unchecked -> checked, and a
        // second click flips it back.
        let mut doc = doc_with(
            "<html><body><input type=\"checkbox\" id=\"box\"></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let box_id = doc.get_element_by_id("box").expect("box node exists");
        assert_eq!(
            doc.get(box_id).checked,
            Some(false),
            "the checkbox starts unchecked"
        );
        let target = doc
            .get(box_id)
            .agent_id
            .expect("box checkbox has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
            .expect("first click dispatch must succeed");
        assert_eq!(
            doc.get(box_id).checked,
            Some(true),
            "an uncanceled click must check the checkbox, got {:?}",
            doc.get(box_id).checked
        );
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
            .expect("second click dispatch must succeed");
        assert_eq!(
            doc.get(box_id).checked,
            Some(false),
            "a second uncanceled click must uncheck the checkbox, got {:?}",
            doc.get(box_id).checked
        );
    }

    #[test]
    fn radio_click_selects_exclusively_within_form_name_group() {
        // Bug #62: radios are not checkboxes. Selecting one
        // checks it and clears same form/name peers; clicking
        // the selected one keeps it checked; a canceled click
        // changes nothing; another form's group is untouched.
        let mut doc = doc_with(
            "<html><body>\
             <form id=\"f1\">\
             <input type=\"radio\" id=\"r1\" name=\"size\" value=\"s\">\
             <input type=\"radio\" id=\"r2\" name=\"size\" value=\"m\" checked>\
             </form>\
             <form id=\"f2\">\
             <input type=\"radio\" id=\"r3\" name=\"size\" value=\"s\" checked>\
             </form>\
             <input type=\"radio\" id=\"r4\" name=\"size\" value=\"l\">\
             <input type=\"radio\" id=\"r5\" name=\"size\" value=\"xl\" form=\"f1\" checked>\
             </body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let ids: Vec<_> = ["r1", "r2", "r3"]
            .iter()
            .map(|id| doc.get_element_by_id(id).expect("radio exists"))
            .collect();
        let targets: Vec<_> = ids
            .iter()
            .map(|id| doc.get(*id).agent_id.expect("radio has agent id"))
            .collect();
        assert_eq!(doc.get(ids[1]).checked, Some(true), "r2 starts checked");

        js.dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Click { target: targets[0] },
        )
        .expect("click r1");
        assert_eq!(doc.get(ids[0]).checked, Some(true), "r1 selected");
        assert_eq!(
            doc.get(ids[1]).checked,
            Some(false),
            "r2 peer in same form/name group must clear"
        );
        assert_eq!(
            doc.get(ids[2]).checked,
            Some(true),
            "r3 in another form must stay checked"
        );

        js.dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Click { target: targets[0] },
        )
        .expect("click selected r1 again");
        assert_eq!(
            doc.get(ids[0]).checked,
            Some(true),
            "clicking the selected radio must not clear it"
        );

        // Canceled click: selection unchanged.
        js.eval_script(
            &mut doc,
            "document.getElementById('r2').addEventListener('click', function(e) { e.preventDefault(); });",
        )
        .expect("register cancel listener");
        js.dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Click { target: targets[1] },
        )
        .expect("canceled click r2");
        assert_eq!(doc.get(ids[0]).checked, Some(true), "cancel keeps r1");
        assert_eq!(doc.get(ids[1]).checked, Some(false), "cancel keeps r2 off");

        // Same tree + form owner rules (PR #69 review P2): a
        // retained detached formless radio is a different tree
        // and must not be cleared by a connected formless
        // click; a radio associated via form="f1" belongs to
        // f1's group even though it sits outside the form.
        let r4 = doc.get_element_by_id("r4").expect("r4");
        let r5 = doc.get_element_by_id("r5").expect("r5");
        // r5 (form="f1") was already cleared by the first r1
        // click above — owner-group exclusivity. Re-check it
        // to prove the final r1 click clears it again.
        assert_eq!(doc.get(r5).checked, Some(false), "r5 cleared via owner");
        doc.set_node_checked(r5, true);
        let detached = doc.create_detached_element("input");
        doc.set_attribute(detached, "type".to_string(), "radio".to_string());
        doc.set_attribute(detached, "name".to_string(), "size".to_string());
        doc.set_node_checked(detached, true);
        let r4_target = doc.get(r4).agent_id.expect("r4 agent id");
        js.dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Click { target: r4_target },
        )
        .expect("click formless r4");
        assert_eq!(doc.get(r4).checked, Some(true), "r4 selected");
        assert_eq!(
            doc.get(detached).checked,
            Some(true),
            "detached radio is another tree; must not clear"
        );
        assert_eq!(
            doc.get(ids[0]).checked,
            Some(true),
            "formless click must not clear f1 group"
        );
        // Clicking r1 (f1) must clear r5 (form="f1" owner).
        js.dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Click { target: targets[0] },
        )
        .expect("click r1 again");
        assert_eq!(
            doc.get(r5).checked,
            Some(false),
            "form= associated peer must clear with its owner group"
        );
        assert_eq!(doc.get(r4).checked, Some(true), "formless r4 untouched");
    }

    #[test]
    fn removed_later_listener_does_not_run_during_dispatch() {
        // Review 1/3 P2 (PR #6): the listener list is snapshotted
        // before dispatch, so a callback removed by an earlier
        // listener in the same dispatch must not run. A callback
        // added during dispatch must not run in that dispatch
        // either (snapshot semantics are kept).
        let mut doc = doc_with(
            "<html><body><button id=\"btn\">Go</button><p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "function second() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+Second'); } \
             document.getElementById('btn').addEventListener('click', function(e) { \
             document.getElementById('log').setText('First'); \
             document.getElementById('btn').removeEventListener('click', second); \
             document.getElementById('btn').addEventListener('click', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+Late'); }); }); \
             document.getElementById('btn').addEventListener('click', second); \
             document.getElementById('btn').addEventListener('click', function() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+Third'); });",
        )
        .expect("listener registration must run");
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("click dispatch must succeed");
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "First+Third",
            "the removed second listener and the listener added mid-dispatch must not run, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn removed_then_reregistered_callback_skips_current_dispatch_but_runs_later() {
        // Review 2/3 P2 (PR #6): removing and then re-registering
        // the same callback during dispatch must not run it in THAT
        // dispatch — the re-registered copy is a new registration —
        // but it must run on a later dispatch. The `readded` guard
        // is a top-level `let`, which persists in the shared global
        // lexical environment, so the first listener re-registers
        // only on the first dispatch.
        let mut doc = doc_with(
            "<html><body><button id=\"btn\">Go</button><p id=\"log\">Idle</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "let readded = false; \
             function second() { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+Second'); } \
             document.getElementById('btn').addEventListener('click', function(e) { \
             document.getElementById('log').setText(document.getElementById('log').getText() + '+First'); \
             if (!readded) { readded = true; \
             document.getElementById('btn').removeEventListener('click', second); \
             document.getElementById('btn').addEventListener('click', second); } }); \
             document.getElementById('btn').addEventListener('click', second);",
        )
        .expect("listener registration must run");
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("first click dispatch must succeed");
        let log = doc.get_element_by_id("log").expect("log node exists");
        assert_eq!(
            doc.inner_text(log),
            "Idle+First",
            "the re-registered callback must not run in the dispatch that re-registered it, got {:?}",
            doc.inner_text(log)
        );
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("second click dispatch must succeed");
        assert_eq!(
            doc.inner_text(log),
            "Idle+First+First+Second",
            "the re-registered callback must run on a later dispatch, got {:?}",
            doc.inner_text(log)
        );
    }

    #[test]
    fn click_listener_updating_href_navigates_to_new_href() {
        // Review 1/3 P2 (PR #6): the default action must resolve
        // the anchor's CURRENT href at apply time, not the href
        // captured before dispatch.
        let mut doc = doc_with("<html><body><a id=\"lnk\" href=\"/old\">Go</a></body></html>");
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "document.getElementById('lnk').addEventListener('click', function(e) { \
             this.setAttribute('href', '/new'); });",
        )
        .expect("listener registration must run");
        let lnk = doc
            .get_element_by_id("lnk")
            .and_then(|id| doc.get(id).agent_id)
            .expect("lnk link has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some("/new"),
            "the default action must use the href as updated by the listener, got {:?}",
            report.requested_navigation
        );
    }

    #[test]
    fn click_inside_link_without_href_requests_no_navigation() {
        // Review 1/3 P2 (PR #6): the late href resolution must
        // yield no navigation when the activation anchor has no
        // href. (An <a> without href has no agent id, so the click
        // targets the button nested inside it, as in Task 24.)
        let mut doc = doc_with(
            "<html><body><a id=\"lnk\"><button id=\"btn\">Go</button></a></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let btn = doc
            .get_element_by_id("btn")
            .and_then(|id| doc.get(id).agent_id)
            .expect("btn button has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
            .expect("click dispatch must succeed");
        assert_eq!(
            report.requested_navigation, None,
            "an anchor without href must not request navigation, got {:?}",
            report.requested_navigation
        );
    }

    #[test]
    fn query_selector_all_returns_matching_connected_elements_in_order() {
        let mut doc = doc_with(
            "<html><body><div id=\"a\"><p class=\"item\">One</p><p class=\"item\">Two</p></div>\
             <p class=\"item\">Three</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // All three connected .item nodes, in document order; the
        // dynamically created but unattached <p class="item"> must
        // NOT be included. Mutating each item via a for loop must
        // update all three in the DOM.
        let mutated = js
            .eval_script(
                &mut doc,
                "let detached = document.createElement('p'); \
                 detached.setAttribute('class', 'item'); detached.setText('Detached'); \
                 let items = document.querySelectorAll('.item'); \
                 if (items.length !== 3) { throw new Error('querySelectorAll .item must find 3 connected, got ' + items.length); } \
                 if (items[0].getText() !== 'One' || items[1].getText() !== 'Two' || items[2].getText() !== 'Three') { throw new Error('querySelectorAll must return One, Two, Three in document order'); } \
                 for (let i = 0; i < items.length; i++) { items[i].setText('Updated ' + (i + 1)); } \
                 if (items[0].getText() !== 'Updated 1' || items[1].getText() !== 'Updated 2' || items[2].getText() !== 'Updated 3') { throw new Error('for-loop mutation must update all three items'); } \
                 if (document.querySelectorAll('.missing').length !== 0) { throw new Error('missing class must be an empty array'); } \
                 if (document.querySelectorAll('').length !== 0) { throw new Error('empty selector must be an empty array'); } \
                 if (document.querySelectorAll('div p').length !== 0) { throw new Error('invalid selector must be an empty array'); } \
                 if (document.querySelectorAll(123).length !== 0) { throw new Error('non-string selector must be an empty array'); } \
                 if (document.querySelectorAll().length !== 0) { throw new Error('missing selector must be an empty array'); }",
            )
            .expect("querySelectorAll script must run");
        assert!(mutated, "setText mutations must report dom_mutated");
        // The detached <p> was never appended, so it stays invisible
        // to the Rust-side lookup too.
        assert_eq!(
            doc.query_selector_all(".item").len(),
            3,
            "Rust-side query_selector_all must also find exactly 3 connected .item nodes"
        );
    }


    #[test]
    fn element_query_selector_and_all_scope_to_descendants_only() {
        let mut doc = doc_with(
            "<html><body><div id=\"box1\" class=\"box\"><span class=\"tag\">A</span><span class=\"tag\">B</span></div>\
             <div id=\"box2\" class=\"box\"><span class=\"tag\">C</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // box1's scoped queries must see only A and B — never C from
        // box2 — and must exclude box1 itself; a detached element's
        // scoped queries return null / [] cleanly.
        let result = js.eval_script(
            &mut doc,
            "let box1 = document.getElementById('box1'); \
             if (box1.querySelector('.tag').getText() !== 'A') { throw new Error('box1.querySelector .tag must be A'); } \
             let tags = box1.querySelectorAll('.tag'); \
             if (tags.length !== 2) { throw new Error('box1.querySelectorAll .tag must be 2, got ' + tags.length); } \
             if (tags[0].getText() !== 'A' || tags[1].getText() !== 'B') { throw new Error('box1 tags must be A, B in order'); } \
             if (box1.querySelector('.box') !== null) { throw new Error('element.querySelector must exclude self'); } \
             if (box1.querySelector('.missing') !== null) { throw new Error('missing descendant must be null'); } \
             if (box1.querySelectorAll('.missing').length !== 0) { throw new Error('missing descendants must be an empty array'); } \
             let box2 = document.getElementById('box2'); \
             if (box2.querySelector('.tag').getText() !== 'C') { throw new Error('box2.querySelector .tag must be C'); } \
             let d = document.createElement('div'); \
             if (d.querySelector('.tag') !== null) { throw new Error('detached querySelector must be null'); } \
             if (d.querySelectorAll('.tag').length !== 0) { throw new Error('detached querySelectorAll must be an empty array'); }",
        );
        assert!(
            result.is_ok(),
            "element-scoped queries must complete without error, got {result:?}"
        );
    }


    #[test]
    fn element_matches_and_closest_resolve_self_and_ancestors() {
        let mut doc = doc_with(
            "<html><body><div id=\"outer\" class=\"panel\"><section id=\"mid\">\
             <button id=\"btn\" class=\"action\">Go</button></section></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `matches` checks the element itself; `closest` starts at
        // the element itself and walks up. Invalid and non-string
        // selectors are `false` / `null`, never an error (Task 26).
        let result = js.eval_script(
            &mut doc,
            "let btn = document.getElementById('btn'); \
             if (btn.matches('.action') !== true) { throw new Error('btn must match .action'); } \
             if (btn.matches('#btn') !== true) { throw new Error('btn must match #btn'); } \
             if (btn.matches('button') !== true) { throw new Error('btn must match button'); } \
             if (btn.matches('.panel') !== false) { throw new Error('btn must not match .panel'); } \
             if (btn.closest('.action').getAttribute('id') !== 'btn') { throw new Error('closest .action must be self'); } \
             if (btn.closest('.panel').getAttribute('id') !== 'outer') { throw new Error('closest .panel must be #outer'); } \
             if (btn.closest('.missing') !== null) { throw new Error('closest .missing must be null'); } \
             if (btn.matches('') !== false) { throw new Error('empty selector matches must be false'); } \
             if (btn.matches(123) !== false) { throw new Error('non-string matches must be false'); } \
             if (btn.closest('') !== null) { throw new Error('empty selector closest must be null'); } \
             if (btn.closest(123) !== null) { throw new Error('non-string closest must be null'); }",
        );
        assert!(
            result.is_ok(),
            "matches/closest must resolve self and ancestors, got {result:?}"
        );
    }


    #[test]
    fn element_matches_and_closest_return_false_or_null_when_detached() {
        let mut doc = doc_with("<html><body><div id=\"root\"></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // A dynamically created, never-appended element matches
        // nothing and has no ancestor to climb to — even though its
        // own id/class attributes are set (Task 26).
        let result = js.eval_script(
            &mut doc,
            "let ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); ghost.setAttribute('class', 'panel'); \
             if (ghost.matches('.panel') !== false) { throw new Error('detached matches must be false'); } \
             if (ghost.closest('.panel') !== null) { throw new Error('detached closest must be null'); }",
        );
        assert!(
            result.is_ok(),
            "detached matches/closest must be false/null, got {result:?}"
        );
    }


    #[test]
    fn element_traversal_resolves_parent_children_and_siblings() {
        let mut doc = doc_with(
            "<html><body><div id=\"wrap\">leading text<span id=\"first\">A</span> mid text \
             <button id=\"second\">B</button><p id=\"third\">C</p></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `children` must skip the "leading text" / " mid text "
        // text nodes (3 element children, in DOM order), siblings
        // must skip text too, and `wrap.parentElement` is the
        // <body> element — never #wrap itself and never a panic
        // (Task 27).
        let result = js.eval_script(
            &mut doc,
            "let wrap = document.getElementById('wrap'); \
             let first = document.getElementById('first'); \
             let second = document.getElementById('second'); \
             let third = document.getElementById('third'); \
             if (wrap.children.length !== 3) { throw new Error('wrap.children must be 3, got ' + wrap.children.length); } \
             if (wrap.children[0].getAttribute('id') !== 'first') { throw new Error('children[0] must be first'); } \
             if (wrap.children[1].getAttribute('id') !== 'second') { throw new Error('children[1] must be second'); } \
             if (wrap.children[2].getAttribute('id') !== 'third') { throw new Error('children[2] must be third'); } \
             if (second.parentElement.getAttribute('id') !== 'wrap') { throw new Error('second.parentElement must be wrap'); } \
             if (second.previousElementSibling.getAttribute('id') !== 'first') { throw new Error('second.previousElementSibling must be first'); } \
             if (second.nextElementSibling.getAttribute('id') !== 'third') { throw new Error('second.nextElementSibling must be third'); } \
             if (first.previousElementSibling !== null) { throw new Error('first.previousElementSibling must be null'); } \
             if (third.nextElementSibling !== null) { throw new Error('third.nextElementSibling must be null'); } \
             if (wrap.parentElement !== null && wrap.parentElement.getAttribute('id') === 'wrap') { throw new Error('wrap.parentElement must be null or another element, never wrap itself'); }",
        );
        assert!(
            result.is_ok(),
            "traversal must resolve parent/children/siblings, got {result:?}"
        );
        // Rust-side proof of the actual behaviour: #wrap's parent
        // is the <body> element (an element node), so
        // `parent_element` returns it — not null, not #wrap.
        let wrap = doc.get_element_by_id("wrap").expect("wrap node exists");
        let parent = doc
            .parent_element(wrap)
            .expect("wrap.parent_element must be Some(body)");
        if let dom_css::NodeKind::Element { tag, .. } = &doc.get(parent).kind {
            assert_eq!(tag, "body", "wrap's parent element must be <body>");
        } else {
            panic!("wrap's parent must be an element node");
        }
    }


    #[test]
    fn element_traversal_returns_null_or_empty_when_detached() {
        let mut doc = doc_with("<html><body><div id=\"root\"></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // A dynamically created, never-appended element — even with
        // a child appended to it — must expose no tree relations:
        // the `is_connected` guard means the detached subtree never
        // leaks parent/children/sibling links (Task 27).
        let result = js.eval_script(
            &mut doc,
            "let ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             let kid = document.createElement('span'); \
             kid.setAttribute('id', 'kid'); \
             ghost.appendChild(kid); \
             if (ghost.parentElement !== null) { throw new Error('detached parentElement must be null'); } \
             if (ghost.children.length !== 0) { throw new Error('detached children must be empty'); } \
             if (ghost.nextElementSibling !== null) { throw new Error('detached nextElementSibling must be null'); } \
             if (ghost.previousElementSibling !== null) { throw new Error('detached previousElementSibling must be null'); } \
             if (kid.parentElement !== null) { throw new Error('detached child parentElement must be null'); } \
             if (kid.children.length !== 0) { throw new Error('detached child children must be empty'); } \
             if (kid.nextElementSibling !== null) { throw new Error('detached child nextElementSibling must be null'); } \
             if (kid.previousElementSibling !== null) { throw new Error('detached child previousElementSibling must be null'); }",
        );
        assert!(
            result.is_ok(),
            "detached traversal must return null/empty without error, got {result:?}"
        );
    }


    #[test]
    fn element_insert_before_and_remove_update_child_order() {
        let mut doc = doc_with(
            "<html><body><div id=\"list\"><span id=\"a\">A</span><span id=\"c\">C</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `insertBefore` places a new child before its reference,
        // appends at the end for a null reference, and moves an
        // existing child (never duplicates it); `remove()` detaches
        // it again, leaving `parentElement` null (Task 28).
        let mutated = js
            .eval_script(
                &mut doc,
                "let list = document.getElementById('list'); \
                 let a = document.getElementById('a'); \
                 let c = document.getElementById('c'); \
                 let b = document.createElement('span'); \
                 b.setAttribute('id', 'b'); b.setText('B'); \
                 list.insertBefore(b, c); \
                 if (list.children.length !== 3) { throw new Error('insertBefore(b, c) must give 3 children'); } \
                 if (list.children[0].getAttribute('id') !== 'a') { throw new Error('children[0] must be a'); } \
                 if (list.children[1].getAttribute('id') !== 'b') { throw new Error('children[1] must be b'); } \
                 if (list.children[2].getAttribute('id') !== 'c') { throw new Error('children[2] must be c'); } \
                 let d = document.createElement('span'); \
                 d.setAttribute('id', 'd'); d.setText('D'); \
                 list.insertBefore(d, null); \
                 if (list.children.length !== 4 || list.children[3].getAttribute('id') !== 'd') { throw new Error('insertBefore(d, null) must append d at the end'); } \
                 list.insertBefore(d, a); \
                 if (list.children.length !== 4) { throw new Error('moving d must not duplicate it'); } \
                 if (list.children[0].getAttribute('id') !== 'd') { throw new Error('children[0] must be d after the move'); } \
                 if (list.children[1].getAttribute('id') !== 'a') { throw new Error('children[1] must be a after the move'); } \
                 if (list.children[2].getAttribute('id') !== 'b') { throw new Error('children[2] must be b after the move'); } \
                 if (list.children[3].getAttribute('id') !== 'c') { throw new Error('children[3] must be c after the move'); } \
                 b.remove(); \
                 if (list.children.length !== 3) { throw new Error('remove() must leave 3 children'); } \
                 if (list.children[0].getAttribute('id') !== 'd') { throw new Error('children[0] must be d after remove'); } \
                 if (list.children[1].getAttribute('id') !== 'a') { throw new Error('children[1] must be a after remove'); } \
                 if (list.children[2].getAttribute('id') !== 'c') { throw new Error('children[2] must be c after remove'); } \
                 if (b.parentElement !== null) { throw new Error('removed b.parentElement must be null'); }",
            )
            .expect("insertBefore/remove script must run");
        assert!(mutated, "insertBefore/remove must report dom_mutated");
        // Rust-side proof of the final order: d, a, c.
        let list = doc.get_element_by_id("list").expect("list node exists");
        let a = doc.get_element_by_id("a").expect("a node exists");
        let c = doc.get_element_by_id("c").expect("c node exists");
        let d = doc.get_element_by_id("d").expect("d node exists");
        assert_eq!(
            doc.get(list).children,
            vec![d, a, c],
            "final child order must be d, a, c"
        );
    }


    #[test]
    fn element_insert_before_and_remove_handle_invalid_and_cycle_guards() {
        let mut doc = doc_with(
            "<html><body><div id=\"list\"><span id=\"child\">C</span></div>\
             <div id=\"other\"><span id=\"unrelated\">U</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Cycle and reference guards must return null without
        // mutating; a non-handle argument must return null without
        // error; `remove()` on a detached element is a safe no-op
        // (Task 28).
        let result = js.eval_script(
            &mut doc,
            "let list = document.getElementById('list'); \
             let child = document.getElementById('child'); \
             let other = document.getElementById('other'); \
             let unrelated = document.getElementById('unrelated'); \
             if (child.insertBefore(list, null) !== null) { throw new Error('inserting an ancestor must return null'); } \
             if (list.insertBefore(list, null) !== null) { throw new Error('inserting self must return null'); } \
             let fresh = document.createElement('span'); \
             fresh.setAttribute('id', 'fresh'); \
             if (list.insertBefore(fresh, unrelated) !== null) { throw new Error('inserting before a non-child must return null'); } \
             if (list.insertBefore(123, null) !== null) { throw new Error('insertBefore(123) must return null'); } \
             if (list.children.length !== 1 || list.children[0].getAttribute('id') !== 'child') { throw new Error('list children must stay intact'); } \
             if (other.children.length !== 1 || other.children[0].getAttribute('id') !== 'unrelated') { throw new Error('other children must stay intact'); } \
             if (fresh.parentElement !== null) { throw new Error('fresh must stay detached'); } \
             fresh.remove(); \
             if (fresh.parentElement !== null) { throw new Error('fresh must stay detached after remove()'); }",
        );
        assert!(
            result.is_ok(),
            "invalid insertBefore/remove guards must hold without error, got {result:?}"
        );
        // Rust-side proof the tree is intact.
        let list = doc.get_element_by_id("list").expect("list node exists");
        let child = doc.get_element_by_id("child").expect("child node exists");
        assert_eq!(
            doc.get(list).children,
            vec![child],
            "list must still have exactly one child after the failed inserts"
        );
    }


    #[test]
    fn element_clone_node_and_replace_child_update_dom_structure() {
        let mut doc = doc_with(
            "<html><body><div id=\"list\"><span id=\"first\">One</span><div id=\"orig\" class=\"card\"><span id=\"inner\">Hello</span></div><span id=\"last\">Three</span></div></body></html>",
        );
        // The original #orig id is captured before the script runs:
        // after the replacement, `get_element_by_id("orig")` finds
        // the connected deep copy instead (same id attribute), while
        // the original is detached.
        let list = doc.get_element_by_id("list").expect("list node exists");
        let orig = doc.get_element_by_id("orig").expect("orig node exists");
        let first = doc.get_element_by_id("first").expect("first node exists");
        let last = doc.get_element_by_id("last").expect("last node exists");
        let mut js = JsRuntime::new(100_000);
        // Script 1 — clone creation and detached checks (Task 29,
        // Option (b), Gemini 2026-12-11 11:48 WIB): `cloneNode(false)`
        // is a detached copy that keeps the class attribute;
        // `cloneNode(true)` copies the subtree, proven here via
        // `getText()` (no connectedness gate) instead of the gated
        // `children` accessor. The deep clone is stashed on
        // `globalThis` so the second script can reach it — detached
        // nodes are unreachable from the document, and
        // `eval_script` shares one persistent Boa context, so
        // `globalThis` properties survive across calls. Cloning
        // alone must not mark the DOM dirty.
        let mutated1 = js
            .eval_script(
                &mut doc,
                "let list = document.getElementById('list'); \
                 let orig = document.getElementById('orig'); \
                 let shallow = orig.cloneNode(false); \
                 if (shallow === null) { throw new Error('shallow clone must not be null'); } \
                 if (shallow.parentElement !== null) { throw new Error('shallow clone must be detached'); } \
                 if (shallow.getAttribute('class') !== 'card') { throw new Error('shallow clone must keep class card'); } \
                 let deepCopy = orig.cloneNode(true); \
                 if (deepCopy === null) { throw new Error('deep clone must not be null'); } \
                 if (deepCopy.parentElement !== null) { throw new Error('deep clone must be detached'); } \
                 if (deepCopy.getAttribute('class') !== 'card') { throw new Error('deep clone must keep class card'); } \
                 if (deepCopy.getText() !== 'Hello') { throw new Error('deep clone text must be Hello'); } \
                 globalThis.__deepCopy = deepCopy;",
            )
            .expect("cloneNode script must run");
        assert!(!mutated1, "cloneNode/getText must not report dom_mutated");
        // Rust-side child counts on the arena, BEFORE any `setText`
        // mutation (`set_text_content` appends a text child to the
        // clone). The two clones are the only detached nodes
        // carrying id "orig" — the original is still connected
        // under #list at this point. `children` is deliberately NOT
        // read through JS here: the Task 27 gate reports
        // `children.length === 0` for any detached node, so a
        // JS-side count would be vacuous for the shallow clone and
        // wrong for the deep one. The clones are told apart by
        // their text: only the deep clone carries "Hello".
        let clones: Vec<DomNodeId> = (0..doc.nodes.len())
            .map(DomNodeId)
            .filter(|&id| {
                doc.get(id).parent.is_none()
                    && doc.get_attribute(id, "id").as_deref() == Some("orig")
            })
            .collect();
        assert_eq!(
            clones.len(),
            2,
            "exactly two detached clones of #orig must exist"
        );
        for &clone in &clones {
            match doc.inner_text(clone).as_str() {
                "Hello" => assert_eq!(
                    doc.get(clone).children.len(),
                    1,
                    "deep clone must have exactly 1 child"
                ),
                "" => assert_eq!(
                    doc.get(clone).children.len(),
                    0,
                    "shallow clone must have no children"
                ),
                other => panic!("unexpected detached clone text: {other:?}"),
            }
        }
        // Script 2 — mutate the clone's text and swap it in:
        // changing the deep copy via `setText` must leave #orig
        // untouched (independence), and `replaceChild` returns the
        // detached original with the deep copy exactly between
        // #first and #last (Task 29). Bindings are renamed
        // (`list2`, `orig2`, `deep2`): top-level `let` bindings
        // persist in the shared Boa global lexical environment
        // across `eval_script` calls, so redeclaring `list` /
        // `orig` / `deepCopy` here is a SyntaxError.
        let mutated = js
            .eval_script(
                &mut doc,
                "let list2 = document.getElementById('list'); \
                 let orig2 = document.getElementById('orig'); \
                 let deep2 = globalThis.__deepCopy; \
                 if (deep2 === undefined || deep2 === null) { throw new Error('deep clone must survive on globalThis'); } \
                 deep2.setText('Changed'); \
                 if (orig2.getText() !== 'Hello') { throw new Error('changing the clone must not change #orig'); } \
                 const replaced = list2.replaceChild(deep2, orig2); \
                 if (replaced === null) { throw new Error('replaceChild must return the replaced node'); } \
                 if (replaced.getAttribute('id') !== 'orig') { throw new Error('replaced must be #orig'); } \
                 if (replaced.parentElement !== null) { throw new Error('replaced #orig must be detached'); } \
                 if (list2.children.length !== 3) { throw new Error('list must still have 3 children'); } \
                 if (list2.children[0].getAttribute('id') !== 'first') { throw new Error('children[0] must be #first'); } \
                 if (list2.children[1].getAttribute('id') !== 'orig') { throw new Error('children[1] must be the deep copy'); } \
                 if (list2.children[2].getAttribute('id') !== 'last') { throw new Error('children[2] must be #last'); }",
            )
            .expect("cloneNode/replaceChild script must run");
        assert!(mutated, "cloneNode/replaceChild must report dom_mutated");
        // Rust-side proof of the final order: first, deep copy, last;
        // the original #orig is detached. `get_element_by_id("orig")`
        // now resolves to the connected deep copy (same id attribute).
        let deep_copy = doc.get_element_by_id("orig").expect("deep copy exists");
        assert_ne!(deep_copy, orig, "deep copy must be a different node than #orig");
        assert_eq!(
            doc.get(list).children,
            vec![first, deep_copy, last],
            "final child order must be first, deep copy, last"
        );
        assert_eq!(doc.get(orig).parent, None, "original #orig must be detached");
    }


    #[test]
    fn element_replace_child_and_clone_node_enforce_guards() {
        let mut doc = doc_with(
            "<html><body><div id=\"list\"><span id=\"child\">C</span></div>\
             <div id=\"outer\"><div id=\"mid\"><span id=\"leaf\">L</span></div></div>\
             <div id=\"other\"><span id=\"unrelated\">U</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Cycle and reference guards must return null without
        // mutating; a non-handle argument must return null without
        // error; replacing a node with itself is a safe no-op that
        // returns the node (Task 29).
        let result = js.eval_script(
            &mut doc,
            "let list = document.getElementById('list'); \
             let child = document.getElementById('child'); \
             let outer = document.getElementById('outer'); \
             let mid = document.getElementById('mid'); \
             let leaf = document.getElementById('leaf'); \
             let other = document.getElementById('other'); \
             let unrelated = document.getElementById('unrelated'); \
             if (child.replaceChild(list, child) !== null) { throw new Error('replacing with an ancestor must return null'); } \
             if (list.replaceChild(list, child) !== null) { throw new Error('replacing with self must return null'); } \
             if (mid.replaceChild(outer, leaf) !== null) { throw new Error('replacing with an ancestor of the parent must return null'); } \
             let fresh = document.createElement('span'); \
             fresh.setAttribute('id', 'fresh'); \
             if (list.replaceChild(fresh, unrelated) !== null) { throw new Error('replacing a non-child must return null'); } \
             if (list.replaceChild(123, child) !== null) { throw new Error('replaceChild(123, child) must return null'); } \
             if (list.replaceChild(fresh, 123) !== null) { throw new Error('replaceChild(fresh, 123) must return null'); } \
             let selfReplaced = list.replaceChild(child, child); \
             if (selfReplaced === null || selfReplaced.getAttribute('id') !== 'child') { throw new Error('replacing a node with itself must return the node'); } \
             if (list.children.length !== 1 || list.children[0].getAttribute('id') !== 'child') { throw new Error('list children must stay intact'); } \
             if (mid.children.length !== 1 || mid.children[0].getAttribute('id') !== 'leaf') { throw new Error('mid children must stay intact'); } \
             if (other.children.length !== 1 || other.children[0].getAttribute('id') !== 'unrelated') { throw new Error('other children must stay intact'); } \
             if (fresh.parentElement !== null) { throw new Error('fresh must stay detached'); }",
        );
        assert!(
            result.is_ok(),
            "invalid replaceChild guards must hold without error, got {result:?}"
        );
        // `orig.cloneNode()` with no argument is a safe shallow clone
        // and does not mark the DOM dirty (Task 29).
        let mutated = js
            .eval_script(
                &mut doc,
                "let orig = document.getElementById('child'); \
                 let copy = orig.cloneNode(); \
                 if (copy === null) { throw new Error('cloneNode() must not be null'); } \
                 if (copy.parentElement !== null) { throw new Error('cloneNode() must be detached'); } \
                 if (copy.children.length !== 0) { throw new Error('cloneNode() with no argument must be shallow'); }",
            )
            .expect("cloneNode() script must run");
        assert!(!mutated, "cloneNode() must not report dom_mutated");
        // Rust-side proof the tree is intact.
        let list = doc.get_element_by_id("list").expect("list node exists");
        let child = doc.get_element_by_id("child").expect("child node exists");
        assert_eq!(
            doc.get(list).children,
            vec![child],
            "list must still have exactly one child after the failed replacements"
        );
    }


    #[test]
    fn element_has_remove_attribute_and_tag_name_work_accurately() {
        let mut doc = doc_with(
            "<html><body><div id=\"wrap\"><button id=\"btn\" data-role=\"primary\">Click</button></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `tagName` is ASCII-uppercase; `hasAttribute` sees present
        // and missing attributes; removing an existing attribute on
        // a connected element marks the DOM dirty (Task 30).
        let mutated = js
            .eval_script(
                &mut doc,
                "let wrap = document.getElementById('wrap'); \
                 let btn = document.getElementById('btn'); \
                 if (wrap.tagName !== 'DIV') { throw new Error('wrap.tagName must be DIV'); } \
                 if (btn.tagName !== 'BUTTON') { throw new Error('btn.tagName must be BUTTON'); } \
                 if (btn.hasAttribute('data-role') !== true) { throw new Error('btn must have data-role'); } \
                 if (btn.hasAttribute('data-missing') !== false) { throw new Error('btn must not have data-missing'); } \
                 btn.removeAttribute('data-role'); \
                 if (btn.hasAttribute('data-role') !== false) { throw new Error('data-role must be gone after removeAttribute'); } \
                 if (btn.getAttribute('data-role') !== null) { throw new Error('getAttribute(data-role) must be null after removeAttribute'); }",
            )
            .expect("hasAttribute/removeAttribute/tagName script must run");
        assert!(
            mutated,
            "removeAttribute on a connected element must report dom_mutated"
        );
        // Removing an attribute that does not exist is a safe no-op
        // that must not mark the DOM dirty (separate eval: the flag
        // resets per call, Task 29; binding renamed to `btn2`
        // because top-level `let` bindings persist across
        // `eval_script` calls).
        let mutated = js
            .eval_script(
                &mut doc,
                "let btn2 = document.getElementById('btn'); \
                 btn2.removeAttribute('data-missing'); \
                 if (btn2.hasAttribute('data-missing') !== false) { throw new Error('btn must still not have data-missing'); }",
            )
            .expect("removeAttribute of a missing attribute must run");
        assert!(
            !mutated,
            "removing a non-existent attribute must not report dom_mutated"
        );
        // Rust-side proof the attribute is really gone.
        let btn = doc.get_element_by_id("btn").expect("btn node exists");
        assert_eq!(
            doc.get_attribute(btn, "data-role"),
            None,
            "data-role must be removed from #btn"
        );
    }


    #[test]
    fn element_attribute_helpers_handle_invalid_args_and_detached_nodes() {
        let mut doc = doc_with(
            "<html><body><div id=\"wrap\"><button id=\"btn\" data-role=\"primary\">Click</button></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments are safe no-ops: non-string and missing
        // names read as `false` for `hasAttribute` and do nothing
        // for `removeAttribute` (Task 30).
        let result = js.eval_script(
            &mut doc,
            "let btn = document.getElementById('btn'); \
             if (btn.hasAttribute(123) !== false) { throw new Error('hasAttribute(123) must be false'); } \
             if (btn.hasAttribute() !== false) { throw new Error('hasAttribute() must be false'); } \
             btn.removeAttribute(123); \
             btn.removeAttribute(); \
             if (btn.hasAttribute('data-role') !== true) { throw new Error('data-role must survive invalid removeAttribute calls'); }",
        );
        assert!(
            result.is_ok(),
            "invalid hasAttribute/removeAttribute args must not error, got {result:?}"
        );
        // A detached element still exposes `tagName` /
        // `hasAttribute` (consistent with `getAttribute`). The
        // ghost is created and given its attribute in this eval and
        // stashed on `globalThis` so the removal can run in a
        // separate eval: `setAttribute` marks the DOM dirty
        // unconditionally (pre-existing binding behaviour), so the
        // `dom_mutated == false` check for the detached removal
        // below only reads cleanly in its own eval (the flag resets
        // per call, Task 29).
        js.eval_script(
            &mut doc,
            "let ghost = document.createElement('section'); \
             ghost.setAttribute('data-temp', '1'); \
             if (ghost.tagName !== 'SECTION') { throw new Error('ghost.tagName must be SECTION'); } \
             if (ghost.hasAttribute('data-temp') !== true) { throw new Error('ghost must have data-temp'); } \
             globalThis.__ghost = ghost;",
        )
        .expect("detached element attribute script must run");
        // Removing the attribute on the detached element must not
        // mark the DOM dirty — it is not connected, so no `DomEpoch`
        // may be raised (Task 30).
        let mutated = js
            .eval_script(
                &mut doc,
                "let ghost2 = globalThis.__ghost; \
                 ghost2.removeAttribute('data-temp'); \
                 if (ghost2.hasAttribute('data-temp') !== false) { throw new Error('data-temp must be gone after removeAttribute'); }",
            )
            .expect("detached removeAttribute script must run");
        assert!(
            !mutated,
            "removing an attribute on a detached element must not report dom_mutated"
        );
    }


    #[test]
    fn element_contains_and_boundary_children_resolve_correctly() {
        let mut doc = doc_with(
            "<html><body><div id=\"outer\">lead<section id=\"mid\"><button id=\"btn\">Go</button></section><p id=\"tail\">End</p>trail</div><div id=\"sibling\">Other</div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Boundary children skip the "lead" and "trail" text nodes;
        // `contains` is reflexive, reaches deep descendants, and
        // is one-directional across subtrees (Task 31).
        js.eval_script(
            &mut doc,
            "let outer = document.getElementById('outer'); \
             let mid = document.getElementById('mid'); \
             let btn = document.getElementById('btn'); \
             let sibling = document.getElementById('sibling'); \
             if (outer.firstElementChild.getAttribute('id') !== 'mid') { throw new Error('outer.firstElementChild must be mid'); } \
             if (outer.lastElementChild.getAttribute('id') !== 'tail') { throw new Error('outer.lastElementChild must be tail'); } \
             if (sibling.firstElementChild !== null) { throw new Error('sibling.firstElementChild must be null'); } \
             if (sibling.lastElementChild !== null) { throw new Error('sibling.lastElementChild must be null'); } \
             if (outer.contains(outer) !== true) { throw new Error('outer must contain itself'); } \
             if (outer.contains(mid) !== true) { throw new Error('outer must contain mid'); } \
             if (outer.contains(btn) !== true) { throw new Error('outer must contain btn'); } \
             if (mid.contains(outer) !== false) { throw new Error('mid must not contain outer'); } \
             if (outer.contains(sibling) !== false) { throw new Error('outer must not contain sibling'); }",
        )
        .expect("contains/boundary children script must run");
    }


    #[test]
    fn element_contains_and_boundary_children_handle_invalid_and_detached() {
        let mut doc = doc_with(
            "<html><body><div id=\"outer\"><section id=\"mid\"></section></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments are safe `false` results, never an
        // error (Task 31).
        let result = js.eval_script(
            &mut doc,
            "let outer = document.getElementById('outer'); \
             if (outer.contains(null) !== false) { throw new Error('contains(null) must be false'); } \
             if (outer.contains(undefined) !== false) { throw new Error('contains(undefined) must be false'); } \
             if (outer.contains(123) !== false) { throw new Error('contains(123) must be false'); } \
             if (outer.contains() !== false) { throw new Error('contains() must be false'); }",
        );
        assert!(
            result.is_ok(),
            "invalid contains args must not error, got {result:?}"
        );
        // A detached subtree stays gated on connectedness: its
        // boundary children read as `null` and it contains nothing
        // — not even itself — and no connected element contains it
        // (Task 27 `is_connected` contract, Task 31).
        js.eval_script(
            &mut doc,
            "let ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             let kid = document.createElement('span'); \
             kid.setAttribute('id', 'kid'); \
             ghost.appendChild(kid); \
             if (ghost.firstElementChild !== null) { throw new Error('detached firstElementChild must be null'); } \
             if (ghost.lastElementChild !== null) { throw new Error('detached lastElementChild must be null'); } \
             if (ghost.contains(ghost) !== false) { throw new Error('detached ghost must not contain itself'); } \
             if (ghost.contains(kid) !== false) { throw new Error('detached ghost must not contain kid'); } \
             let outer2 = document.getElementById('outer'); \
             if (outer2.contains(ghost) !== false) { throw new Error('outer must not contain detached ghost'); }",
        )
        .expect("detached contains script must run");
    }


    #[test]
    fn deep_clone_preserves_sibling_order_with_nested_content() {
        // PR #8 review (Dot, P2): the deep-clone walk pushed clones
        // onto the destination children list while iterating the
        // source children in reverse, reversing sibling order. The
        // clone must keep source order for mixed text/element
        // children and nested content.
        let mut doc = doc_with(
            "<html><body><div id=\"host\"></div><div id=\"orig\"><span id=\"a\">A</span>mid<div id=\"b\"><span id=\"b1\">B1</span><span id=\"b2\">B2</span></div><span id=\"c\">C</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "let host = document.getElementById('host'); \
             let orig = document.getElementById('orig'); \
             let copy = orig.cloneNode(true); \
             if (copy === null) { throw new Error('deep clone must not be null'); } \
             host.appendChild(copy); \
             if (copy.children.length !== 3) { throw new Error('clone must have 3 element children'); } \
             if (copy.children[0].getAttribute('id') !== 'a') { throw new Error('clone children[0] must be a'); } \
             if (copy.children[1].getAttribute('id') !== 'b') { throw new Error('clone children[1] must be b'); } \
             if (copy.children[2].getAttribute('id') !== 'c') { throw new Error('clone children[2] must be c'); } \
             if (copy.children[1].children.length !== 2) { throw new Error('cloned b must have 2 children'); } \
             if (copy.children[1].children[0].getAttribute('id') !== 'b1') { throw new Error('cloned b children[0] must be b1'); } \
             if (copy.children[1].children[1].getAttribute('id') !== 'b2') { throw new Error('cloned b children[1] must be b2'); } \
             if (copy.getText() !== orig.getText()) { throw new Error('clone text order must match source'); }",
        )
        .expect("deep clone order script must run");
    }

    #[test]
    fn structural_noop_insert_and_replace_do_not_mark_dom_dirty() {
        // PR #8 review (Dot, P3): inserting a node before itself and
        // replacing a child with itself are successful no-ops in the
        // dom helpers; the JS bindings must not mark the DOM dirty
        // for them, so the DomEpoch does not advance. Real mutations
        // in the same shape still mark dirty.
        let mut doc = doc_with(
            "<html><body><div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let noop_insert = js
            .eval_script(
                &mut doc,
                "let list = document.getElementById('list'); \
                 let a = document.getElementById('a'); \
                 let returned = list.insertBefore(a, a); \
                 if (returned === null) { throw new Error('insertBefore(a, a) must succeed'); } \
                 if (list.children.length !== 2) { throw new Error('no-op insert must keep 2 children'); } \
                 if (list.children[0].getAttribute('id') !== 'a') { throw new Error('children[0] must stay a'); }",
            )
            .expect("no-op insertBefore script must run");
        assert!(
            !noop_insert,
            "insertBefore(node, node) must not report dom_mutated"
        );
        let noop_replace = js
            .eval_script(
                &mut doc,
                "let list2 = document.getElementById('list'); \
                 let b2 = document.getElementById('b'); \
                 let replaced = list2.replaceChild(b2, b2); \
                 if (replaced === null) { throw new Error('replaceChild(b, b) must succeed'); } \
                 if (list2.children.length !== 2) { throw new Error('no-op replace must keep 2 children'); } \
                 if (list2.children[1].getAttribute('id') !== 'b') { throw new Error('children[1] must stay b'); }",
            )
            .expect("no-op replaceChild script must run");
        assert!(
            !noop_replace,
            "replaceChild(node, node) must not report dom_mutated"
        );
        let real = js
            .eval_script(
                &mut doc,
                "let list3 = document.getElementById('list'); \
                 let a3 = document.getElementById('a'); \
                 let b3 = document.getElementById('b'); \
                 list3.insertBefore(b3, a3); \
                 if (list3.children[0].getAttribute('id') !== 'b') { throw new Error('real move must put b first'); }",
            )
            .expect("real insertBefore script must run");
        assert!(real, "a real insertBefore move must report dom_mutated");
    }


    #[test]
    fn element_id_classname_and_textcontent_read_and_write_live() {
        let mut doc = doc_with(
            "<html><body><div id=\"box\" class=\"card\"><p id=\"msg\">Initial</p></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Initial reads: a missing attribute reads as "" per the
        // DOM spec; writes go through the properties and are
        // visible via `getAttribute` and `getElementById` (Task 32).
        let mutated = js
            .eval_script(
                &mut doc,
                "let box = document.getElementById('box'); \
                 let msg = document.getElementById('msg'); \
                 if (box.id !== 'box') { throw new Error('box.id must be box'); } \
                 if (box.className !== 'card') { throw new Error('box.className must be card'); } \
                 if (msg.className !== '') { throw new Error('msg.className must be empty'); } \
                 if (msg.textContent !== 'Initial') { throw new Error('msg.textContent must be Initial'); } \
                 box.id = 'panel'; \
                 box.className = 'card active'; \
                 msg.textContent = 'Updated'; \
                 if (box.id !== 'panel') { throw new Error('box.id must re-read as panel'); } \
                 if (box.className !== 'card active') { throw new Error('box.className must re-read as card active'); } \
                 if (msg.textContent !== 'Updated') { throw new Error('msg.textContent must re-read as Updated'); } \
                 if (box.getAttribute('id') !== 'panel') { throw new Error('getAttribute id must be panel'); } \
                 if (box.getAttribute('class') !== 'card active') { throw new Error('getAttribute class must be card active'); } \
                 if (document.getElementById('panel') === null) { throw new Error('getElementById(panel) must resolve'); } \
                 if (document.getElementById('panel').className !== 'card active') { throw new Error('getElementById(panel) must return the renamed box'); } \
                 if (document.getElementById('box') !== null) { throw new Error('old id box must no longer resolve'); }",
            )
            .expect("id/className/textContent script must run");
        assert!(mutated, "accessor writes must report dom_mutated");
        // Same-value writes in a separate eval are no-ops and must
        // not mark the DOM dirty (Task 32). `box2` is re-fetched by
        // the new id, since `box.id` is now 'panel'; bindings are
        // renamed because top-level `let` persists across
        // `eval_script` calls (Tasks 29-31).
        let mutated = js
            .eval_script(
                &mut doc,
                "let box2 = document.getElementById('panel'); \
                 let msg2 = document.getElementById('msg'); \
                 box2.id = 'panel'; \
                 box2.className = 'card active'; \
                 msg2.textContent = 'Updated';",
            )
            .expect("same-value accessor script must run");
        assert!(!mutated, "same-value writes must not mark dom_mutated");
    }


    #[test]
    fn element_property_accessors_handle_invalid_and_detached_mutations() {
        let mut doc = doc_with(
            "<html><body><div id=\"box\" class=\"card\"><p id=\"msg\">Initial</p></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Non-string assignments are safe no-ops: old values stay
        // intact and the DOM is not marked dirty (Task 32).
        let mutated = js
            .eval_script(
                &mut doc,
                "let box = document.getElementById('box'); \
                 let msg = document.getElementById('msg'); \
                 box.id = 123; \
                 box.className = null; \
                 msg.textContent = 456; \
                 if (box.id !== 'box') { throw new Error('box.id must stay box'); } \
                 if (box.className !== 'card') { throw new Error('box.className must stay card'); } \
                 if (msg.textContent !== 'Initial') { throw new Error('msg.textContent must stay Initial'); }",
            )
            .expect("invalid accessor script must run");
        assert!(
            !mutated,
            "non-string writes must not mark dom_mutated"
        );
        // Accessors work on detached elements too, but mutations
        // there never mark the DOM dirty (Task 32). The creation
        // and the writes run in separate evals: `createElement`
        // marks the DOM dirty unconditionally (pre-existing binding
        // behaviour, like `setAttribute` in the Task 30 judgement
        // call), so creating the ghost in the same eval would read
        // `true` from the creation alone. The ghost is stashed on
        // `globalThis.__ghost` (Task 29 pattern) and written in
        // the next eval (`ghost2`, renamed because top-level `let`
        // bindings persist across `eval_script` calls).
        js.eval_script(
            &mut doc,
            "let ghost = document.createElement('div'); \
             globalThis.__ghost = ghost;",
        )
        .expect("create detached ghost script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "let ghost2 = globalThis.__ghost; \
                 ghost2.id = 'ghost'; \
                 ghost2.className = 'hidden'; \
                 ghost2.textContent = 'Shadow'; \
                 if (ghost2.id !== 'ghost') { throw new Error('ghost.id must be ghost'); } \
                 if (ghost2.className !== 'hidden') { throw new Error('ghost.className must be hidden'); } \
                 if (ghost2.textContent !== 'Shadow') { throw new Error('ghost.textContent must be Shadow'); }",
            )
            .expect("detached accessor script must run");
        assert!(
            !mutated,
            "detached writes must not mark dom_mutated"
        );
    }


    #[test]
    fn element_value_and_checked_read_and_write_live() {
        let mut doc = doc_with(
            "<html><body><input id=\"name\" type=\"text\" value=\"Alice\"><input id=\"agree\" type=\"checkbox\"></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Initial reads come from the `value` attribute and the
        // checkbox state parsed by `dom_css` (Task 33); writes go
        // through the properties and re-read live.
        let mutated = js
            .eval_script(
                &mut doc,
                "let name = document.getElementById('name'); \
                 let agree = document.getElementById('agree'); \
                 if (name.value !== 'Alice') { throw new Error('name.value must be Alice'); } \
                 if (agree.checked !== false) { throw new Error('agree.checked must be false'); } \
                 name.value = 'Bob'; \
                 agree.checked = true; \
                 if (name.value !== 'Bob') { throw new Error('name.value must re-read as Bob'); } \
                 if (agree.checked !== true) { throw new Error('agree.checked must re-read as true'); }",
            )
            .expect("value/checked script must run");
        assert!(mutated, "accessor writes must report dom_mutated");
        // Same-value writes in a separate eval are no-ops and must
        // not mark the DOM dirty (Task 33). `name2` / `agree2` are
        // re-fetches with renamed bindings because top-level `let`
        // persists across `eval_script` calls (Tasks 29-32).
        let mutated = js
            .eval_script(
                &mut doc,
                "let name2 = document.getElementById('name'); \
                 let agree2 = document.getElementById('agree'); \
                 name2.value = 'Bob'; \
                 agree2.checked = true;",
            )
            .expect("same-value accessor script must run");
        assert!(!mutated, "same-value writes must not mark dom_mutated");
    }


    #[test]
    fn element_value_and_checked_handle_invalid_and_detached_mutations() {
        let mut doc = doc_with(
            "<html><body><input id=\"name\" type=\"text\" value=\"Alice\"><input id=\"agree\" type=\"checkbox\"></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Non-string `value` and non-boolean `checked`
        // assignments are safe no-ops: old values stay intact and
        // the DOM is not marked dirty (Task 33).
        let mutated = js
            .eval_script(
                &mut doc,
                "let name = document.getElementById('name'); \
                 let agree = document.getElementById('agree'); \
                 name.value = 123; \
                 name.value = null; \
                 agree.checked = 'yes'; \
                 agree.checked = 1; \
                 if (name.value !== 'Alice') { throw new Error('name.value must stay Alice'); } \
                 if (agree.checked !== false) { throw new Error('agree.checked must stay false'); }",
            )
            .expect("invalid accessor script must run");
        assert!(
            !mutated,
            "invalid writes must not mark dom_mutated"
        );
        // Accessors work on detached elements too, but mutations
        // there never mark the DOM dirty (Task 33). The creation
        // and the writes run in separate evals: `createElement`
        // marks the DOM dirty unconditionally (pre-existing binding
        // behaviour, Tasks 30/32), so creating the ghost in the
        // same eval would read `true` from the creation alone. The
        // ghost is stashed on `globalThis.__ghost` (Task 29
        // pattern) and written in the next eval (`ghost2`,
        // renamed because top-level `let` bindings persist across
        // `eval_script` calls).
        js.eval_script(
            &mut doc,
            "let ghost = document.createElement('input'); \
             globalThis.__ghost = ghost;",
        )
        .expect("create detached ghost script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "let ghost2 = globalThis.__ghost; \
                 ghost2.value = 'Hidden'; \
                 ghost2.checked = true; \
                 if (ghost2.value !== 'Hidden') { throw new Error('ghost.value must be Hidden'); } \
                 if (ghost2.checked !== true) { throw new Error('ghost.checked must be true'); }",
            )
            .expect("detached accessor script must run");
        assert!(
            !mutated,
            "detached writes must not mark dom_mutated"
        );
    }


    #[test]
    fn document_root_accessors_and_child_element_count_resolve_live() {
        let mut doc = doc_with(
            "<html><body><div id=\"wrap\">lead<span id=\"a\">A</span> mid <span id=\"b\">B</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `documentElement` is the <html> element and `body` is
        // the <body> element; `childElementCount` skips the "lead"
        // and " mid " text nodes, and re-reads live after an
        // append (Task 34). The brief's DOM snippet omits the
        // <html><body> wrappers that `parse_simple_html` requires
        // (it never synthesizes them), so they are included here.
        js.eval_script(
            &mut doc,
            "let wrap = document.getElementById('wrap'); \
             if (document.documentElement === null) { throw new Error('documentElement must not be null'); } \
             if (document.documentElement.tagName !== 'HTML') { throw new Error('documentElement.tagName must be HTML'); } \
             if (document.body === null) { throw new Error('document.body must not be null'); } \
             if (document.body.tagName !== 'BODY') { throw new Error('document.body.tagName must be BODY'); } \
             if (document.body.contains(wrap) !== true) { throw new Error('body must contain wrap'); } \
             if (wrap.childElementCount !== 2) { throw new Error('wrap.childElementCount must be 2'); } \
             let c = document.createElement('p'); \
             c.setAttribute('id', 'c'); \
             c.setText('C'); \
             wrap.appendChild(c); \
             if (wrap.childElementCount !== 3) { throw new Error('wrap.childElementCount must be 3 after append'); }",
        )
        .expect("document root accessors script must run");
    }


    #[test]
    fn element_child_element_count_returns_zero_when_detached_or_empty() {
        let mut doc = doc_with(
            "<html><body><p id=\"empty\">Just text</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // A connected element with only a text node has no element
        // children, and merely reading the document root accessors
        // never marks the DOM dirty (Task 34).
        let mutated = js
            .eval_script(
                &mut doc,
                "let empty = document.getElementById('empty'); \
                 if (empty.childElementCount !== 0) { throw new Error('empty.childElementCount must be 0'); } \
                 if (document.documentElement === null) { throw new Error('documentElement must not be null'); } \
                 if (document.body === null) { throw new Error('document.body must not be null'); }",
            )
            .expect("read-only root accessors script must run");
        assert!(
            !mutated,
            "reading documentElement/body must not mark dom_mutated"
        );
        // A detached subtree stays gated on connectedness: a ghost
        // with an appended kid still counts 0 element children
        // (Task 27 `is_connected` contract, Task 34).
        js.eval_script(
            &mut doc,
            "let ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             let kid = document.createElement('span'); \
             kid.setAttribute('id', 'kid'); \
             ghost.appendChild(kid); \
             if (ghost.childElementCount !== 0) { throw new Error('detached ghost.childElementCount must be 0'); }",
        )
        .expect("detached childElementCount script must run");
    }


    #[test]
    fn document_head_and_title_read_and_write_live() {
        let mut doc = doc_with(
            "<html><head><title>Initial</title></head><body><p id=\"p\">Hi</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // `head` is the <head> element and `title` reads the
        // <title> text; writing `title` updates it live and marks
        // the DOM dirty (Task 35). The parsed title text lives in
        // the `Document::title` field, not a text node, so the
        // initial read exercises the `document_title` fallback.
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.head === null) { throw new Error('document.head must not be null'); } \
                 if (document.head.tagName !== 'HEAD') { throw new Error('document.head.tagName must be HEAD'); } \
                 if (document.title !== 'Initial') { throw new Error('document.title must be Initial'); } \
                 document.title = 'Updated'; \
                 if (document.title !== 'Updated') { throw new Error('document.title must be Updated after write'); }",
            )
            .expect("document head/title script must run");
        assert!(mutated, "title write must report dom_mutated");
        // A same-value write in a separate eval is a no-op: the
        // change-detection in `set_document_title` returns false.
        let mutated = js
            .eval_script(&mut doc, "document.title = 'Updated';")
            .expect("same-value title write must run");
        assert!(
            !mutated,
            "same-value title write must not mark dom_mutated"
        );
    }


    #[test]
    fn document_title_creates_missing_title_and_ignores_invalid_args() {
        let mut doc = doc_with(
            "<html><head></head><body><p>Body</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // No <title> yet: the title reads empty, the head has no
        // element children, and non-string writes are safe no-ops
        // (Task 35).
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.title !== '') { throw new Error('document.title must be empty without a title element'); } \
                 if (document.head.childElementCount !== 0) { throw new Error('document.head.childElementCount must be 0'); } \
                 document.title = 123; \
                 document.title = null; \
                 if (document.title !== '') { throw new Error('invalid title writes must be no-ops'); } \
                 if (document.head.childElementCount !== 0) { throw new Error('invalid title writes must not create a title element'); }",
            )
            .expect("invalid title writes script must run");
        assert!(
            !mutated,
            "invalid title writes must not mark dom_mutated"
        );
        // In the next eval, a valid write creates a <title> under
        // <head>: the title reads back and the head gains one
        // element child (Task 35).
        let mutated = js
            .eval_script(
                &mut doc,
                "document.title = 'Created'; \
                 if (document.title !== 'Created') { throw new Error('document.title must be Created'); } \
                 if (document.head.childElementCount !== 1) { throw new Error('document.head.childElementCount must be 1 after creating the title'); }",
            )
            .expect("title creation script must run");
        assert!(
            mutated,
            "creating the missing title must report dom_mutated"
        );
    }


    #[test]
    fn get_elements_by_tag_and_class_resolve_document_and_subtree() {
        let mut doc = doc_with(
            "<html><body><div id=\"a\" class=\"box primary\"><span id=\"s1\" class=\"item active\">1</span><span id=\"s2\" class=\"item\">2</span></div><div id=\"b\" class=\"box\"><p id=\"p1\" class=\"item active\">3</p></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Tag queries resolve in document order, case-insensitively
        // ('SPAN' matches the lowercase-stored tag), '*' counts
        // every element node, and subtree queries never include
        // the element itself; class queries match all tokens
        // (Task 36). All reads: the DOM must stay clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const a = document.getElementById('a'); \
                 const b = document.getElementById('b'); \
                 const spans = document.getElementsByTagName('span'); \
                 if (spans.length !== 2) { throw new Error('getElementsByTagName(span) must find 2, got ' + spans.length); } \
                 if (spans[0].id !== 's1' || spans[1].id !== 's2') { throw new Error('getElementsByTagName(span) must be s1, s2 in order'); } \
                 const spansUpper = document.getElementsByTagName('SPAN'); \
                 if (spansUpper.length !== 2 || spansUpper[0].id !== 's1' || spansUpper[1].id !== 's2') { throw new Error('getElementsByTagName(SPAN) must match case-insensitively in order s1, s2'); } \
                 if (document.getElementsByTagName('*').length !== 7) { throw new Error('getElementsByTagName(*) must find 7 element nodes'); } \
                 if (a.getElementsByTagName('span').length !== 2) { throw new Error('a.getElementsByTagName(span) must find 2'); } \
                 if (b.getElementsByTagName('span').length !== 0) { throw new Error('b.getElementsByTagName(span) must find 0'); } \
                 if (a.getElementsByTagName('div').length !== 0) { throw new Error('a.getElementsByTagName(div) must not include a itself'); } \
                 const active = document.getElementsByClassName('item active'); \
                 if (active.length !== 2 || active[0].id !== 's1' || active[1].id !== 'p1') { throw new Error('getElementsByClassName(item active) must be s1, p1 in order'); } \
                 const aActive = a.getElementsByClassName('item active'); \
                 if (aActive.length !== 1 || aActive[0].id !== 's1') { throw new Error('a.getElementsByClassName(item active) must be s1 only'); } \
                 const boxes = document.getElementsByClassName('box'); \
                 if (boxes.length !== 2 || boxes[0].id !== 'a' || boxes[1].id !== 'b') { throw new Error('getElementsByClassName(box) must be a, b in order'); }",
            )
            .expect("tag/class query script must run");
        assert!(
            !mutated,
            "tag/class queries must not mark dom_mutated"
        );
    }


    #[test]
    fn get_elements_by_tag_and_class_handle_invalid_and_detached() {
        let mut doc = doc_with("<html><body><p>Hi</p></body></html>");
        let mut js = JsRuntime::new(100_000);
        // Invalid/empty arguments are empty arrays, never an
        // error or a coercion (Task 36).
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.getElementsByTagName(123).length !== 0) { throw new Error('non-string tag must be an empty array'); } \
                 if (document.getElementsByTagName('').length !== 0) { throw new Error('empty tag must be an empty array'); } \
                 if (document.getElementsByClassName(null).length !== 0) { throw new Error('null classNames must be an empty array'); } \
                 if (document.getElementsByClassName('   ').length !== 0) { throw new Error('whitespace-only classNames must be an empty array'); }",
            )
            .expect("invalid tag/class script must run");
        assert!(
            !mutated,
            "invalid tag/class queries must not mark dom_mutated"
        );
        // Detached subtree: a ghost div with a span child is
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern); the queries run in
        // the next eval, so the ghost handle is re-fetched under
        // a distinct name (top-level `let`/`const` bindings
        // persist across evals).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const kid = document.createElement('span'); \
             kid.setAttribute('class', 'item'); \
             kid.setText('x'); \
             ghost.appendChild(kid); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 if (ghost2.getElementsByTagName('span').length !== 0) { throw new Error('detached ghost.getElementsByTagName(span) must be empty'); } \
                 if (ghost2.getElementsByClassName('item').length !== 0) { throw new Error('detached ghost.getElementsByClassName(item) must be empty'); }",
            )
            .expect("detached ghost query script must run");
        assert!(
            !mutated,
            "detached ghost queries must not mark dom_mutated"
        );
    }



    #[test]
    fn document_title_cleared_via_text_content_does_not_resurrect_old_title() {
        // PR #33 review P2: clearing the live <title> element's
        // text must clear `document.title` too — the cached
        // `Document::title` field must not resurrect the old value.
        let mut doc = doc_with(
            "<html><head><title>Initial</title></head><body><p>Hi</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "if (document.title !== 'Initial') { throw new Error('document.title must start as Initial'); } \
             document.title = 'Updated'; \
             if (document.title !== 'Updated') { throw new Error('document.title must be Updated after write'); } \
             const titleEl = document.getElementsByTagName('title')[0]; \
             if (!titleEl) { throw new Error('title element must exist'); } \
             titleEl.textContent = ''; \
             if (document.title !== '') { throw new Error('document.title must stay cleared, got: ' + document.title); } \
             if (document.getTitle() !== '') { throw new Error('getTitle must stay cleared, got: ' + document.getTitle()); } \
             document.setTitle('Legacy'); \
             if (document.title !== 'Legacy') { throw new Error('document.title must track setTitle, got: ' + document.title); }",
        )
        .expect("cleared title script must run");
    }




    #[test]
    fn detached_title_edit_does_not_change_document_title() {
        // PR #33 follow-up review P2: editing a detached <title>
        // element must not overwrite the active document's title
        // state or suppress the parsed-title fallback.
        let mut doc = doc_with(
            "<html><head><title>Parsed</title></head><body><p>Hi</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "if (document.title !== 'Parsed') { throw new Error('document.title must start as Parsed'); } \
             const ghost = document.createElement('title'); \
             ghost.textContent = 'Ghost'; \
             if (document.title !== 'Parsed') { throw new Error('detached title edit must not change document.title, got: ' + document.title); } \
             if (document.getTitle() !== 'Parsed') { throw new Error('detached title edit must not change getTitle, got: ' + document.getTitle()); } \
             const ghost2 = document.createElement('title'); \
             ghost2.textContent = ''; \
             if (document.title !== 'Parsed') { throw new Error('clearing a detached title must not clear document.title, got: ' + document.title); }",
        )
        .expect("detached title script must run");
    }




    #[test]
    fn parsed_title_cleared_directly_via_text_content() {
        // PR #33 follow-up review 2 P2: clearing the untouched
        // parsed <title> through its textContent setter must clear
        // document.title — the setter's no-op check must compare
        // against the effective title, not the (empty) inner_text
        // of a not-yet-materialized parsed title.
        let mut doc = doc_with(
            "<html><head><title>Parsed</title></head><body><p>Hi</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.title !== 'Parsed') { throw new Error('document.title must start as Parsed'); } \
                 const titleEl = document.getElementsByTagName('title')[0]; \
                 titleEl.textContent = ''; \
                 if (document.title !== '') { throw new Error('document.title must be cleared, got: ' + document.title); } \
                 if (document.getTitle() !== '') { throw new Error('getTitle must be cleared, got: ' + document.getTitle()); }",
            )
            .expect("parsed title clear script must run");
        assert!(mutated, "clearing the parsed title must mark dom_mutated");
    }



    #[test]
    fn element_toggle_attribute_and_get_attribute_names_work_accurately() {
        let mut doc = doc_with("<div id=\"card\" data-open=\"\">Hi</div>");
        let mut js = JsRuntime::new(100_000);
        // Read-only eval: the attribute names are sorted
        // ('data-open' < 'id') and reading never marks the DOM
        // dirty (Task 37).
        let mutated = js
            .eval_script(
                &mut doc,
                "const card = document.getElementById('card'); \
                 const names = card.getAttributeNames(); \
                 if (names.length !== 2 || names[0] !== 'data-open' || names[1] !== 'id') { throw new Error('getAttributeNames() must be [data-open, id] in order, got ' + names.join(',')); }",
            )
            .expect("getAttributeNames read script must run");
        assert!(
            !mutated,
            "getAttributeNames read must not mark dom_mutated"
        );
        // Toggle without force flips presence: 'data-open' is
        // removed, 'hidden' is added with the empty value; the
        // name list follows the change and the DOM is dirty.
        // `card` (a top-level `const`) persists across evals.
        let mutated = js
            .eval_script(
                &mut doc,
                "if (card.toggleAttribute('data-open') !== false) { throw new Error('toggling present data-open must return false'); } \
                 if (card.hasAttribute('data-open') !== false) { throw new Error('data-open must be gone after the toggle'); } \
                 if (card.toggleAttribute('hidden') !== true) { throw new Error('toggling absent hidden must return true'); } \
                 if (card.getAttribute('hidden') !== '') { throw new Error('toggled-in hidden must have the empty value'); } \
                 const names2 = card.getAttributeNames(); \
                 if (names2.length !== 2 || names2[0] !== 'hidden' || names2[1] !== 'id') { throw new Error('getAttributeNames() must be [hidden, id] after the toggles, got ' + names2.join(',')); }",
            )
            .expect("toggleAttribute script must run");
        assert!(
            mutated,
            "toggling attributes on a connected element must mark dom_mutated"
        );
        // Force no-ops: forcing 'hidden' on (already present)
        // and 'data-open' off (already absent) change nothing,
        // so the DOM stays clean. `card2` is a re-fetch under a
        // distinct name (top-level bindings persist across
        // evals).
        let mutated = js
            .eval_script(
                &mut doc,
                "const card2 = document.getElementById('card'); \
                 if (card2.toggleAttribute('hidden', true) !== true) { throw new Error('forcing present hidden on must return true'); } \
                 if (card2.toggleAttribute('data-open', false) !== false) { throw new Error('forcing absent data-open off must return false'); }",
            )
            .expect("force no-op script must run");
        assert!(
            !mutated,
            "force no-op toggles must not mark dom_mutated"
        );
        // Forcing 'hidden' off removes it and marks the DOM
        // dirty again.
        let mutated = js
            .eval_script(
                &mut doc,
                "const card3 = document.getElementById('card'); \
                 if (card3.toggleAttribute('hidden', false) !== false) { throw new Error('forcing present hidden off must return false'); } \
                 if (card3.hasAttribute('hidden') !== false) { throw new Error('hidden must be gone after forcing it off'); }",
            )
            .expect("force removal script must run");
        assert!(
            mutated,
            "forcing hidden off must mark dom_mutated"
        );
    }


    #[test]
    fn element_toggle_attribute_handles_invalid_args_and_detached_nodes() {
        let mut doc = doc_with("<div id=\"card\">Hi</div>");
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments are safe no-ops returning `false`,
        // never an error, a coercion, or a dirty mark (Task 37).
        let mutated = js
            .eval_script(
                &mut doc,
                "const card = document.getElementById('card'); \
                 if (card.toggleAttribute(123) !== false) { throw new Error('non-string toggleAttribute must return false'); } \
                 if (card.toggleAttribute('') !== false) { throw new Error('empty toggleAttribute must return false'); } \
                 if (card.toggleAttribute() !== false) { throw new Error('missing toggleAttribute argument must return false'); }",
            )
            .expect("invalid toggleAttribute script must run");
        assert!(
            !mutated,
            "invalid toggleAttribute calls must not mark dom_mutated"
        );
        // Detached element: a ghost button is created in one
        // eval and stashed on `globalThis` (Tasks 30/32
        // split-eval pattern); the toggles run in the next eval,
        // so the handle is re-fetched under a distinct name.
        // Toggling works on the detached node, but — because it
        // is not connected — never marks the DOM dirty.
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('button'); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 if (ghost2.toggleAttribute('disabled') !== true) { throw new Error('toggling absent disabled on the detached ghost must return true'); } \
                 const ghostNames = ghost2.getAttributeNames(); \
                 if (ghostNames.length !== 1 || ghostNames[0] !== 'disabled') { throw new Error('detached ghost getAttributeNames() must be [disabled], got ' + ghostNames.join(',')); } \
                 if (ghost2.toggleAttribute('disabled') !== false) { throw new Error('toggling present disabled on the detached ghost must return false'); }",
            )
            .expect("detached ghost toggle script must run");
        assert!(
            !mutated,
            "toggles on a detached element must not mark dom_mutated"
        );
    }


    #[test]
    fn element_before_and_after_insert_and_move_siblings() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"mid\">Mid</span></div>");
        let mut js = JsRuntime::new(100_000);
        // `before` inserts just before the target and `after`
        // just after it: [mid] -> [first, mid] -> [first, mid,
        // last]. Each insertion marks the DOM dirty (Task 38).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const mid = document.getElementById('mid'); \
                 const first = document.createElement('span'); \
                 first.setAttribute('id', 'first'); first.textContent = 'First'; \
                 mid.before(first); \
                 const kids1 = list.children; \
                 if (kids1.length !== 2 || kids1[0].getAttribute('id') !== 'first' || kids1[1].getAttribute('id') !== 'mid') { throw new Error('mid.before(first) must give [first, mid]'); } \
                 const last = document.createElement('span'); \
                 last.setAttribute('id', 'last'); last.textContent = 'Last'; \
                 mid.after(last); \
                 const kids2 = list.children; \
                 if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'first' || kids2[1].getAttribute('id') !== 'mid' || kids2[2].getAttribute('id') !== 'last') { throw new Error('mid.after(last) must give [first, mid, last]'); }",
            )
            .expect("before/after insert script must run");
        assert!(
            mutated,
            "before/after inserts on connected elements must mark dom_mutated"
        );
        // Moving `last` before `first` is a move, not a copy:
        // [first, mid, last] -> [last, first, mid] with the
        // child count still 3. The handles are re-fetched under
        // distinct names (top-level bindings persist across
        // evals).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list2 = document.getElementById('list'); \
                 const first2 = document.getElementById('first'); \
                 const last2 = document.getElementById('last'); \
                 first2.before(last2); \
                 const kids3 = list2.children; \
                 if (kids3.length !== 3 || kids3[0].getAttribute('id') !== 'last' || kids3[1].getAttribute('id') !== 'first' || kids3[2].getAttribute('id') !== 'mid') { throw new Error('first.before(last) must move last to [last, first, mid]'); }",
            )
            .expect("before move script must run");
        assert!(
            mutated,
            "moving a sibling must mark dom_mutated"
        );
    }


    #[test]
    fn element_before_and_after_enforce_guards_and_detached_noop() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"mid\">Mid</span></div>");
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments, self-insertion, and inserting an
        // ancestor are all safe no-ops: the tree stays [mid]
        // and the DOM stays clean (Task 38).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const mid = document.getElementById('mid'); \
                 mid.before(123); \
                 mid.after(null); \
                 mid.before(mid); \
                 mid.after(mid); \
                 mid.before(list); \
                 const kids = list.children; \
                 if (kids.length !== 1 || kids[0].getAttribute('id') !== 'mid') { throw new Error('guard no-ops must leave [mid] intact'); }",
            )
            .expect("before/after guard script must run");
        assert!(
            !mutated,
            "before/after guard no-ops must not mark dom_mutated"
        );
        // Detached elements: a ghost div and an extra span are
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern); the before/after
        // calls run in the next eval under distinct names.
        // `ghost2` has no parent, so both calls are safe no-ops
        // and never mark the DOM dirty.
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const extra = document.createElement('span'); \
             extra.setAttribute('id', 'extra'); \
             globalThis.__ghost = ghost; \
             globalThis.__extra = extra;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 const extra2 = globalThis.__extra; \
                 ghost2.before(extra2); \
                 ghost2.after(extra2);",
            )
            .expect("detached ghost before/after script must run");
        assert!(
            !mutated,
            "before/after on a detached element must not mark dom_mutated"
        );
    }


    #[test]
    fn element_prepend_and_replace_with_update_dom_order() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"b\">B</span><span id=\"c\">C</span></div>");
        let mut js = JsRuntime::new(100_000);
        // `prepend` inserts at the front and moves an existing
        // child without duplicating it: [b, c] -> [a, b, c] ->
        // [c, a, b]. `replaceWith` swaps an element in place:
        // [c, a, b] -> [c, x, b] with `a` detached. Each
        // mutation marks the DOM dirty (Task 39).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const a = document.createElement('span'); \
                 a.setAttribute('id', 'a'); a.textContent = 'A'; \
                 list.prepend(a); \
                 const kids1 = list.children; \
                 if (kids1.length !== 3 || kids1[0].getAttribute('id') !== 'a' || kids1[1].getAttribute('id') !== 'b' || kids1[2].getAttribute('id') !== 'c') { throw new Error('list.prepend(a) must give [a, b, c]'); } \
                 const c = document.getElementById('c'); \
                 list.prepend(c); \
                 const kids2 = list.children; \
                 if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'c' || kids2[1].getAttribute('id') !== 'a' || kids2[2].getAttribute('id') !== 'b') { throw new Error('list.prepend(c) must move c to [c, a, b]'); } \
                 const x = document.createElement('span'); \
                 x.setAttribute('id', 'x'); x.textContent = 'X'; \
                 a.replaceWith(x); \
                 const kids3 = list.children; \
                 if (kids3.length !== 3 || kids3[0].getAttribute('id') !== 'c' || kids3[1].getAttribute('id') !== 'x' || kids3[2].getAttribute('id') !== 'b') { throw new Error('a.replaceWith(x) must give [c, x, b]'); } \
                 if (a.parentElement !== null) { throw new Error('replaced a must be detached (parentElement null)'); } \
                 if (x.parentElement.getAttribute('id') !== 'list') { throw new Error('x parentElement must be list'); }",
            )
            .expect("prepend/replaceWith order script must run");
        assert!(
            mutated,
            "prepend/replaceWith on connected elements must mark dom_mutated"
        );
        // No-ops in a separate eval (handles re-fetched under
        // distinct names, top-level bindings persist across
        // evals): `c2` is already first, so `list2.prepend(c2)`
        // changes nothing, and `x2` replacing itself is a safe
        // self no-op. The DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const list2 = document.getElementById('list'); \
                 const c2 = document.getElementById('c'); \
                 const x2 = document.getElementById('x'); \
                 list2.prepend(c2); \
                 x2.replaceWith(x2); \
                 const kids4 = list2.children; \
                 if (kids4.length !== 3 || kids4[0].getAttribute('id') !== 'c' || kids4[1].getAttribute('id') !== 'x' || kids4[2].getAttribute('id') !== 'b') { throw new Error('prepend/replaceWith no-ops must leave [c, x, b] intact'); }",
            )
            .expect("prepend/replaceWith no-op script must run");
        assert!(
            !mutated,
            "prepend/replaceWith no-ops must not mark dom_mutated"
        );
    }


    #[test]
    fn element_prepend_and_replace_with_enforce_guards_and_detached_noop() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"b\">B</span></div>");
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments, self-insertion, and inserting or
        // replacing with an ancestor are all safe no-ops: the
        // tree stays [b] and the DOM stays clean (Task 39).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const b = document.getElementById('b'); \
                 list.prepend(123); \
                 list.prepend(list); \
                 b.prepend(list); \
                 b.replaceWith(null); \
                 b.replaceWith(list); \
                 const kids = list.children; \
                 if (kids.length !== 1 || kids[0].getAttribute('id') !== 'b') { throw new Error('guard no-ops must leave [b] intact'); }",
            )
            .expect("prepend/replaceWith guard script must run");
        assert!(
            !mutated,
            "prepend/replaceWith guard no-ops must not mark dom_mutated"
        );
        // Detached elements: a ghost div and an extra span are
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern); the calls run in the
        // next eval under distinct names. `ghost2` has no parent,
        // so `replaceWith` is a safe no-op; `prepend` succeeds
        // inside the detached subtree (extra becomes ghost's
        // child) but, because ghost is not connected, neither
        // call marks the DOM dirty.
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const extra = document.createElement('span'); \
             extra.setAttribute('id', 'extra'); \
             globalThis.__ghost = ghost; \
             globalThis.__extra = extra;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 const extra2 = globalThis.__extra; \
                 ghost2.replaceWith(extra2); \
                 ghost2.prepend(extra2);",
            )
            .expect("detached ghost prepend/replaceWith script must run");
        assert!(
            !mutated,
            "prepend/replaceWith on detached elements must not mark dom_mutated"
        );
        // The detached prepend really attached extra under ghost:
        // `children` / `parentElement` are gated by connectedness
        // (Task 27), so they read empty while detached — attach
        // ghost to the connected list in a final eval and the
        // subtree becomes observable as [extra].
        let mutated = js
            .eval_script(
                &mut doc,
                "const list2 = document.getElementById('list'); \
                 const ghost3 = globalThis.__ghost; \
                 list2.appendChild(ghost3); \
                 const gkids = ghost3.children; \
                 if (gkids.length !== 1 || gkids[0].getAttribute('id') !== 'extra') { throw new Error('detached ghost.prepend(extra) must leave ghost with [extra] once attached'); }",
            )
            .expect("detached ghost attach script must run");
        assert!(
            mutated,
            "attaching the ghost to the connected list must mark dom_mutated"
        );
    }


    #[test]
    fn element_append_and_replace_children_update_dom_order() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>");
        let mut js = JsRuntime::new(100_000);
        // `append` adds at the end and moves an existing child
        // without duplicating it: [a, b] -> [a, b, c] -> [b, c,
        // a]. `replaceChildren` swaps the whole child list for
        // one new element: [b, c, a] -> [solo] with a, b, and c
        // all detached. Each mutation marks the DOM dirty
        // (Task 40).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const a = document.getElementById('a'); \
                 const b = document.getElementById('b'); \
                 const c = document.createElement('span'); \
                 c.setAttribute('id', 'c'); c.textContent = 'C'; \
                 list.append(c); \
                 const kids1 = list.children; \
                 if (kids1.length !== 3 || kids1[0].getAttribute('id') !== 'a' || kids1[1].getAttribute('id') !== 'b' || kids1[2].getAttribute('id') !== 'c') { throw new Error('list.append(c) must give [a, b, c]'); } \
                 list.append(a); \
                 const kids2 = list.children; \
                 if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'b' || kids2[1].getAttribute('id') !== 'c' || kids2[2].getAttribute('id') !== 'a') { throw new Error('list.append(a) must move a to [b, c, a]'); } \
                 const solo = document.createElement('span'); \
                 solo.setAttribute('id', 'solo'); solo.textContent = 'Solo'; \
                 list.replaceChildren(solo); \
                 const kids3 = list.children; \
                 if (kids3.length !== 1 || kids3[0].getAttribute('id') !== 'solo') { throw new Error('list.replaceChildren(solo) must give [solo]'); } \
                 if (a.parentElement !== null || b.parentElement !== null || c.parentElement !== null) { throw new Error('replaced a, b, c must all be detached (parentElement null)'); }",
            )
            .expect("append/replaceChildren order script must run");
        assert!(
            mutated,
            "append/replaceChildren on connected elements must mark dom_mutated"
        );
        // No-ops in a separate eval (handles re-fetched under
        // distinct names, top-level bindings persist across
        // evals): `solo2` is already last, so `list2.append
        // (solo2)` changes nothing, and it is already the only
        // child, so `list2.replaceChildren(solo2)` is a safe
        // no-op too. The DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const list2 = document.getElementById('list'); \
                 const solo2 = document.getElementById('solo'); \
                 list2.append(solo2); \
                 list2.replaceChildren(solo2); \
                 const kids4 = list2.children; \
                 if (kids4.length !== 1 || kids4[0].getAttribute('id') !== 'solo') { throw new Error('append/replaceChildren no-ops must leave [solo] intact'); }",
            )
            .expect("append/replaceChildren no-op script must run");
        assert!(
            !mutated,
            "append/replaceChildren no-ops must not mark dom_mutated"
        );
        // Emptying with no argument in a further eval:
        // `list3.replaceChildren()` clears [solo] and detaches
        // it, so the DOM is dirty.
        let mutated = js
            .eval_script(
                &mut doc,
                "const list3 = document.getElementById('list'); \
                 const solo3 = document.getElementById('solo'); \
                 list3.replaceChildren(); \
                 if (list3.childElementCount !== 0) { throw new Error('list.replaceChildren() must empty the list'); } \
                 if (solo3.parentElement !== null) { throw new Error('emptied solo must be detached (parentElement null)'); }",
            )
            .expect("replaceChildren() empty script must run");
        assert!(
            mutated,
            "replaceChildren() on a non-empty list must mark dom_mutated"
        );
        // Emptying an already-empty container is a no-op.
        let mutated = js
            .eval_script(
                &mut doc,
                "const list4 = document.getElementById('list'); \
                 list4.replaceChildren(); \
                 if (list4.childElementCount !== 0) { throw new Error('replaceChildren() on an empty list must stay empty'); }",
            )
            .expect("replaceChildren() empty no-op script must run");
        assert!(
            !mutated,
            "replaceChildren() on an empty list must not mark dom_mutated"
        );
    }


    #[test]
    fn element_append_and_replace_children_enforce_guards_and_detached_noop() {
        let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>");
        let mut js = JsRuntime::new(100_000);
        // Invalid arguments, self-insertion, and inserting or
        // replacing with an ancestor are all safe no-ops: the
        // tree stays [a, b] and the DOM stays clean (Task 40).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list = document.getElementById('list'); \
                 const a = document.getElementById('a'); \
                 list.append(123); \
                 list.append(list); \
                 a.append(list); \
                 list.replaceChildren(null); \
                 list.replaceChildren(123); \
                 a.replaceChildren(list); \
                 const kids = list.children; \
                 if (kids.length !== 2 || kids[0].getAttribute('id') !== 'a' || kids[1].getAttribute('id') !== 'b') { throw new Error('guard no-ops must leave [a, b] intact'); }",
            )
            .expect("append/replaceChildren guard script must run");
        assert!(
            !mutated,
            "append/replaceChildren guard no-ops must not mark dom_mutated"
        );
        // Detached elements: a ghost div and an extra span are
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern); the calls run in the
        // next eval under distinct names. `ghost2.append(extra2)`
        // succeeds inside the detached subtree (extra becomes
        // ghost's child) and `ghost2.replaceChildren()` empties
        // it again — but because ghost is not connected, neither
        // call marks the DOM dirty.
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const extra = document.createElement('span'); \
             extra.setAttribute('id', 'extra'); \
             globalThis.__ghost = ghost; \
             globalThis.__extra = extra;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 const extra2 = globalThis.__extra; \
                 ghost2.append(extra2); \
                 ghost2.replaceChildren();",
            )
            .expect("detached ghost append/replaceChildren script must run");
        assert!(
            !mutated,
            "append/replaceChildren on detached elements must not mark dom_mutated"
        );
        // The detached append really attached extra under ghost
        // and the detached replaceChildren really emptied it:
        // `children` / `parentElement` are gated by connectedness
        // (Task 27), so they read empty while detached — attach
        // ghost to the connected list in a final eval and the
        // subtree becomes observable as [] (Task 39 pattern).
        let mutated = js
            .eval_script(
                &mut doc,
                "const list2 = document.getElementById('list'); \
                 const ghost3 = globalThis.__ghost; \
                 list2.appendChild(ghost3); \
                 const gkids = ghost3.children; \
                 if (gkids.length !== 0) { throw new Error('detached ghost.replaceChildren() must leave ghost with no children once attached'); }",
            )
            .expect("detached ghost attach script must run");
        assert!(
            mutated,
            "attaching the ghost to the connected list must mark dom_mutated"
        );
    }


    #[test]
    fn moving_connected_node_into_detached_subtree_marks_dom_dirty() {
        // PR #43 review P2: the modern mutation bindings checked
        // only the destination's connectivity, so moving a
        // connected node into a detached container changed the
        // live tree without marking the DOM dirty. Each binding
        // must mark dirty when either side affects the live tree,
        // while detached-to-detached moves stay clean.
        let cases: [(&str, &str); 6] = [
            // (setup eval, move eval)
            (
                "const g = document.createElement('div'); globalThis.__g = g;",
                "const g2 = globalThis.__g; \
                 g2.append(document.getElementById('a'));",
            ),
            (
                "const g = document.createElement('div'); globalThis.__g = g;",
                "const g2 = globalThis.__g; \
                 g2.prepend(document.getElementById('a'));",
            ),
            (
                "const g = document.createElement('div'); \
                 const anchor = document.createElement('span'); \
                 g.appendChild(anchor); globalThis.__anchor = anchor;",
                "const anchor2 = globalThis.__anchor; \
                 anchor2.before(document.getElementById('a'));",
            ),
            (
                "const g = document.createElement('div'); \
                 const anchor = document.createElement('span'); \
                 g.appendChild(anchor); globalThis.__anchor = anchor;",
                "const anchor2 = globalThis.__anchor; \
                 anchor2.after(document.getElementById('a'));",
            ),
            (
                "const g = document.createElement('div'); \
                 const anchor = document.createElement('span'); \
                 g.appendChild(anchor); globalThis.__anchor = anchor;",
                "const anchor2 = globalThis.__anchor; \
                 anchor2.replaceWith(document.getElementById('a'));",
            ),
            (
                "const g = document.createElement('div'); globalThis.__g = g;",
                "const g2 = globalThis.__g; \
                 g2.replaceChildren(document.getElementById('a'));",
            ),
        ];
        for (setup, mv) in cases {
            let mut doc = doc_with(
                "<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>",
            );
            let mut js = JsRuntime::new(100_000);
            js.eval_script(&mut doc, setup)
                .expect("detached setup script must run");
            let mutated = js
                .eval_script(&mut doc, mv)
                .expect("connected-to-detached move script must run");
            assert!(
                mutated,
                "moving a connected node into a detached subtree must mark dom_mutated: {mv}"
            );
            // The live tree really lost #a.
            let mutated = js
                .eval_script(
                    &mut doc,
                    "if (document.getElementById('a') !== null) { throw new Error('moved node must leave the live tree'); }",
                )
                .expect("live tree check script must run");
            assert!(!mutated, "read-only check must not mark dom_mutated");
        }
        // Detached-to-detached stays clean.
        let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span></div>");
        let mut js = JsRuntime::new(100_000);
        js.eval_script(
            &mut doc,
            "const g = document.createElement('div'); \
             const extra = document.createElement('span'); \
             globalThis.__g = g; globalThis.__extra = extra;",
        )
        .expect("detached setup script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const g2 = globalThis.__g; \
                 g2.append(globalThis.__extra);",
            )
            .expect("detached-to-detached move script must run");
        assert!(
            !mutated,
            "detached-to-detached move must not mark dom_mutated"
        );
    }


    #[test]
    fn element_insert_adjacent_element_and_has_attributes_work_accurately() {
        let mut doc = doc_with("<div id=\"wrap\"><div id=\"box\"><span id=\"mid\">Mid</span></div></div>");
        let mut js = JsRuntime::new(100_000);
        // `hasAttributes()` reflects attribute presence on
        // connected and detached elements, and the four
        // `insertAdjacentElement` positions (two of them
        // mixed-case, proving the ASCII case-insensitive match)
        // place elements exactly where the standard API says,
        // each returning the inserted element's handle. The
        // creation/setAttribute calls mark the DOM dirty
        // unconditionally (Tasks 29–37), so this eval is dirty
        // by construction (Task 41).
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 const box = document.getElementById('box'); \
                 if (box.hasAttributes() !== true) { throw new Error('box must have attributes (id)'); } \
                 const plain = document.createElement('span'); \
                 if (plain.hasAttributes() !== false) { throw new Error('plain span must have no attributes'); } \
                 plain.setAttribute('data-k', '1'); \
                 if (plain.hasAttributes() !== true) { throw new Error('plain must have attributes after setAttribute'); } \
                 const pre = document.createElement('span'); \
                 pre.setAttribute('id', 'pre'); pre.textContent = 'Pre'; \
                 const first = document.createElement('span'); \
                 first.setAttribute('id', 'first'); first.textContent = 'First'; \
                 const last = document.createElement('span'); \
                 last.setAttribute('id', 'last'); last.textContent = 'Last'; \
                 const post = document.createElement('span'); \
                 post.setAttribute('id', 'post'); post.textContent = 'Post'; \
                 const rPre = box.insertAdjacentElement('beforebegin', pre); \
                 if (rPre === null || rPre.getAttribute('id') !== 'pre') { throw new Error('beforebegin must return the pre handle'); } \
                 const rFirst = box.insertAdjacentElement('AFTERBEGIN', first); \
                 if (rFirst === null || rFirst.getAttribute('id') !== 'first') { throw new Error('AFTERBEGIN must return the first handle'); } \
                 const rLast = box.insertAdjacentElement('beforeend', last); \
                 if (rLast === null || rLast.getAttribute('id') !== 'last') { throw new Error('beforeend must return the last handle'); } \
                 const rPost = box.insertAdjacentElement('AfterEnd', post); \
                 if (rPost === null || rPost.getAttribute('id') !== 'post') { throw new Error('AfterEnd must return the post handle'); } \
                 const wkids = wrap.children; \
                 if (wkids.length !== 3 || wkids[0].getAttribute('id') !== 'pre' || wkids[1].getAttribute('id') !== 'box' || wkids[2].getAttribute('id') !== 'post') { throw new Error('wrap.children must be [pre, box, post]'); } \
                 const bkids = box.children; \
                 if (bkids.length !== 3 || bkids[0].getAttribute('id') !== 'first' || bkids[1].getAttribute('id') !== 'mid' || bkids[2].getAttribute('id') !== 'last') { throw new Error('box.children must be [first, mid, last]'); }",
            )
            .expect("insertAdjacentElement/hasAttributes script must run");
        assert!(
            mutated,
            "insertAdjacentElement on connected elements must mark dom_mutated"
        );
    }


    #[test]
    fn element_insert_adjacent_element_enforces_guards_and_detached_behavior() {
        let mut doc = doc_with("<div id=\"wrap\"><div id=\"box\"><span id=\"mid\">Mid</span></div></div>");
        let mut js = JsRuntime::new(100_000);
        // The guard eval must not create anything itself:
        // `createElement` marks the DOM dirty unconditionally
        // (Tasks 29–37), so the `extra` handle is created in
        // this setup eval and stashed on `globalThis`.
        js.eval_script(
            &mut doc,
            "const guardExtra = document.createElement('span'); \
             guardExtra.setAttribute('id', 'extra'); \
             globalThis.__guardExtra = guardExtra;",
        )
        .expect("guard extra creation script must run");
        // Invalid positions, non-string arguments, self
        // insertion, and inserting an ancestor are all safe
        // no-ops returning null: the tree stays [box] / [mid]
        // and the DOM stays clean (Task 41).
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 const box = document.getElementById('box'); \
                 const mid = document.getElementById('mid'); \
                 const extra2 = globalThis.__guardExtra; \
                 if (box.insertAdjacentElement('invalid', extra2) !== null) { throw new Error('invalid position must return null'); } \
                 if (box.insertAdjacentElement(123, extra2) !== null) { throw new Error('non-string position must return null'); } \
                 if (box.insertAdjacentElement('beforeend', 123) !== null) { throw new Error('non-handle element must return null'); } \
                 if (box.insertAdjacentElement('afterbegin', box) !== null) { throw new Error('self insertion must return null'); } \
                 if (mid.insertAdjacentElement('beforeend', box) !== null) { throw new Error('ancestor insertion must return null'); } \
                 const wkids = wrap.children; \
                 if (wkids.length !== 1 || wkids[0].getAttribute('id') !== 'box') { throw new Error('guard no-ops must leave wrap [box] intact'); } \
                 const bkids = box.children; \
                 if (bkids.length !== 1 || bkids[0].getAttribute('id') !== 'mid') { throw new Error('guard no-ops must leave box [mid] intact'); }",
            )
            .expect("insertAdjacentElement guard script must run");
        assert!(
            !mutated,
            "insertAdjacentElement guard no-ops must not mark dom_mutated"
        );
        // Detached elements: a ghost div (with an id, so
        // `hasAttributes()` is true) and a plain span (no
        // attributes) are created in one eval and stashed on
        // `globalThis` (Tasks 30/32 split-eval pattern).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const extra = document.createElement('span'); \
             globalThis.__ghost = ghost; \
             globalThis.__extra = extra;",
        )
        .expect("ghost creation script must run");
        // `beforebegin` on a parentless ghost returns null
        // (`insert_before_sibling` guard), while `beforeend`
        // succeeds inside the detached subtree and returns a
        // handle — but because ghost is not connected, neither
        // call marks the DOM dirty.
        // `extra3`, not `extra2`: top-level `const` bindings
        // persist across evals in the shared Boa global lexical
        // environment, and `extra2` was already declared in the
        // guard eval above — redeclaring it is a SyntaxError
        // (Tasks 29–40 pitfall).
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 const extra3 = globalThis.__extra; \
                 if (ghost2.hasAttributes() !== true) { throw new Error('ghost must have attributes (id)'); } \
                 if (extra3.hasAttributes() !== false) { throw new Error('plain extra must have no attributes'); } \
                 if (ghost2.insertAdjacentElement('beforebegin', extra3) !== null) { throw new Error('beforebegin on a detached ghost must return null'); } \
                 if (ghost2.insertAdjacentElement('beforeend', extra3) === null) { throw new Error('beforeend on a detached ghost must return a handle'); }",
            )
            .expect("detached ghost insertAdjacentElement script must run");
        assert!(
            !mutated,
            "insertAdjacentElement on detached elements must not mark dom_mutated"
        );
        // The detached `beforeend` really attached extra under
        // ghost: `children` / `parentElement` are gated by
        // connectedness (Task 27), so they read empty while
        // detached — attach ghost to the connected wrap in a
        // final eval and the subtree becomes observable as one
        // child (Task 39/40 pattern).
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap2 = document.getElementById('wrap'); \
                 const ghost3 = globalThis.__ghost; \
                 wrap2.appendChild(ghost3); \
                 const gkids = ghost3.children; \
                 if (gkids.length !== 1) { throw new Error('detached ghost insertAdjacentElement(beforeend) must leave ghost with one child once attached'); }",
            )
            .expect("detached ghost attach script must run");
        assert!(
            mutated,
            "attaching the ghost to the connected wrap must mark dom_mutated"
        );
    }


    #[test]
    fn element_is_connected_node_type_and_node_name_track_lifecycle() {
        let mut doc = doc_with("<div id=\"wrap\"><button id=\"btn\">Go</button></div>");
        let mut js = JsRuntime::new(100_000);
        // Pure reads: the three accessors observe the live DOM
        // without mutating it — both elements are connected, and
        // `nodeName` reads the ASCII-uppercase tag (Task 42).
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 const btn = document.getElementById('btn'); \
                 if (wrap.isConnected !== true) { throw new Error('wrap must be connected'); } \
                 if (btn.isConnected !== true) { throw new Error('btn must be connected'); } \
                 if (btn.nodeType !== 1) { throw new Error('btn.nodeType must be 1 (ELEMENT_NODE)'); } \
                 if (btn.nodeName !== 'BUTTON') { throw new Error('btn.nodeName must be BUTTON'); } \
                 if (wrap.nodeName !== 'DIV') { throw new Error('wrap.nodeName must be DIV'); }",
            )
            .expect("identity accessor read script must run");
        assert!(
            !mutated,
            "reading isConnected/nodeType/nodeName must not mark dom_mutated"
        );
        // Lifecycle: a created <span> starts detached, becomes
        // connected when appended, and detached again when
        // removed — `nodeType` / `nodeName` stay 1 / 'SPAN'
        // throughout. `appendChild` is the pre-existing binding
        // (Task 28), used here verbatim as the brief writes it;
        // `createElement` marks the DOM dirty unconditionally
        // (Tasks 29–37), so this eval is dirty by construction
        // (Task 42).
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap2 = document.getElementById('wrap'); \
                 const dyn = document.createElement('span'); \
                 dyn.setAttribute('id', 'dyn'); dyn.textContent = 'Hi'; \
                 if (dyn.isConnected !== false) { throw new Error('created dyn must start detached'); } \
                 if (dyn.nodeType !== 1) { throw new Error('dyn.nodeType must be 1 (ELEMENT_NODE)'); } \
                 if (dyn.nodeName !== 'SPAN') { throw new Error('dyn.nodeName must be SPAN'); } \
                 wrap2.appendChild(dyn); \
                 if (dyn.isConnected !== true) { throw new Error('dyn must be connected after appendChild'); } \
                 dyn.remove(); \
                 if (dyn.isConnected !== false) { throw new Error('dyn must be detached after remove()'); } \
                 if (dyn.nodeType !== 1) { throw new Error('dyn.nodeType must stay 1 after remove()'); } \
                 if (dyn.nodeName !== 'SPAN') { throw new Error('dyn.nodeName must stay SPAN after remove()'); }",
            )
            .expect("identity accessor lifecycle script must run");
        assert!(
            mutated,
            "createElement/appendChild/remove() must mark dom_mutated"
        );
    }


    #[test]
    fn element_identity_accessors_are_read_only_and_work_on_detached() {
        let mut doc = doc_with("<div id=\"wrap\"><button id=\"btn\">Go</button></div>");
        let mut js = JsRuntime::new(100_000);
        // A detached <section> is created in one eval and
        // stashed on `globalThis` (Tasks 30/32 split-eval
        // pattern).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('section'); \
             ghost.setAttribute('id', 'ghost'); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        // The accessors work on the detached ghost, and
        // non-strict assignments to the read-only accessors are
        // silently ignored by Boa (sloppy mode) without error:
        // the values stay `false` / `1` / `'SECTION'` and the
        // DOM stays clean (Task 42).
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 if (ghost2.isConnected !== false) { throw new Error('detached ghost must not be connected'); } \
                 if (ghost2.nodeType !== 1) { throw new Error('ghost.nodeType must be 1 (ELEMENT_NODE)'); } \
                 if (ghost2.nodeName !== 'SECTION') { throw new Error('ghost.nodeName must be SECTION'); } \
                 ghost2.isConnected = true; \
                 ghost2.nodeType = 9; \
                 ghost2.nodeName = 'FAKE'; \
                 if (ghost2.isConnected !== false) { throw new Error('isConnected assignment must be ignored (read-only)'); } \
                 if (ghost2.nodeType !== 1) { throw new Error('nodeType assignment must be ignored (read-only)'); } \
                 if (ghost2.nodeName !== 'SECTION') { throw new Error('nodeName assignment must be ignored (read-only)'); }",
            )
            .expect("detached identity accessor script must run");
        assert!(
            !mutated,
            "reading/writing identity accessors on a detached element must not mark dom_mutated"
        );
    }


    #[test]
    fn element_focus_blur_and_document_active_element_track_state() {
        let mut doc =
            doc_with("<html><body><input id=\"first\" type=\"text\"><button id=\"second\">Go</button></body></html>");
        let mut js = JsRuntime::new(100_000);
        // Initial read: nothing is focused yet, so the standard
        // DOM fallback applies and `document.activeElement` is
        // <body>; reading it never marks the DOM dirty (Task 43).
        let mutated = js
            .eval_script(
                &mut doc,
                "const ae = document.activeElement; \
                 if (ae === null || ae.tagName !== 'BODY') { throw new Error('activeElement must start as BODY'); }",
            )
            .expect("activeElement initial read script must run");
        assert!(
            !mutated,
            "reading document.activeElement must not mark dom_mutated"
        );
        // `first.focus()` moves focus: `activeElement.id` is
        // 'first' and the DOM is dirty.
        let mutated = js
            .eval_script(
                &mut doc,
                "const first = document.getElementById('first'); \
                 first.focus(); \
                 if (document.activeElement.id !== 'first') { throw new Error('activeElement must be first after first.focus()'); }",
            )
            .expect("first.focus() script must run");
        assert!(
            mutated,
            "first.focus() must mark dom_mutated"
        );
        // Re-focusing the already-focused element in a separate
        // eval is a no-op: focus does not move and the DOM stays
        // clean (Task 43).
        let mutated = js
            .eval_script(
                &mut doc,
                "const first2 = document.getElementById('first'); \
                 first2.focus(); \
                 if (document.activeElement.id !== 'first') { throw new Error('activeElement must stay first after a re-focus no-op'); }",
            )
            .expect("first re-focus script must run");
        assert!(
            !mutated,
            "re-focusing the already-focused element must not mark dom_mutated"
        );
        // Moving focus to #second: `activeElement.id` is
        // 'second' and the DOM is dirty.
        let mutated = js
            .eval_script(
                &mut doc,
                "const second2 = document.getElementById('second'); \
                 second2.focus(); \
                 if (document.activeElement.id !== 'second') { throw new Error('activeElement must be second after second.focus()'); }",
            )
            .expect("second.focus() script must run");
        assert!(
            mutated,
            "second.focus() must mark dom_mutated"
        );
        // `second.blur()` drops focus: `activeElement` falls
        // back to <body> and the DOM is dirty.
        let mutated = js
            .eval_script(
                &mut doc,
                "const second3 = document.getElementById('second'); \
                 second3.blur(); \
                 if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must fall back to BODY after second.blur()'); }",
            )
            .expect("second.blur() script must run");
        assert!(
            mutated,
            "second.blur() must mark dom_mutated"
        );
        // Blurring the already-blurred element in a separate
        // eval is a no-op: nothing changes and the DOM stays
        // clean (Task 43).
        let mutated = js
            .eval_script(
                &mut doc,
                "const second4 = document.getElementById('second'); \
                 second4.blur(); \
                 if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must stay BODY after a re-blur no-op'); }",
            )
            .expect("second re-blur script must run");
        assert!(
            !mutated,
            "re-blurring an unfocused element must not mark dom_mutated"
        );
    }


    #[test]
    fn element_focus_and_blur_ignore_detached_and_non_focused_nodes() {
        let mut doc =
            doc_with("<html><body><input id=\"first\" type=\"text\"><button id=\"second\">Go</button></body></html>");
        let mut js = JsRuntime::new(100_000);
        // A detached <input> is created in one eval and stashed
        // on `globalThis` (Tasks 30/32 split-eval pattern).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('input'); \
             ghost.setAttribute('id', 'ghost'); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        // `focus()` and `blur()` on the detached ghost are both
        // safe no-ops: `activeElement` stays <body> (the
        // fallback) and the DOM stays clean (Task 43).
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 ghost2.focus(); \
                 ghost2.blur(); \
                 if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must stay BODY after detached focus/blur no-ops'); }",
            )
            .expect("detached ghost focus/blur script must run");
        assert!(
            !mutated,
            "focus()/blur() on a detached element must not mark dom_mutated"
        );
        // Removing the connected, focused element: `remove()`
        // detaches it but never clears its `focused` flag, yet
        // `activeElement` still falls back to <body> because
        // `active_element` checks `is_connected` first
        // (Task 43). Verified by reading `document.activeElement`
        // after the remove, in the same eval.
        let mutated = js
            .eval_script(
                &mut doc,
                "const first3 = document.getElementById('first'); \
                 first3.focus(); \
                 if (document.activeElement.id !== 'first') { throw new Error('activeElement must be first after first.focus()'); } \
                 first3.remove(); \
                 if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must fall back to BODY after the focused element is removed'); }",
            )
            .expect("remove focused element script must run");
        assert!(
            mutated,
            "focus() + remove() on a connected element must mark dom_mutated"
        );
    }


    #[test]
    fn element_class_list_add_remove_toggle_contains_work_accurately() {
        let mut doc = doc_with("<div id=\"box\" class=\"a b\"><span id=\"kid\">Kid</span></div>");
        let mut js = JsRuntime::new(100_000);
        // `classList` reads the live `class` attribute, and
        // `add` / `remove` / `toggle` rewrite it as
        // single-space-joined tokens (appended at the end, so
        // order is deterministic — but the assertions compare
        // sorted tokens anyway, as the brief suggests). The
        // mutations land on a connected element, so the eval
        // is dirty (Task 44).
        let mutated = js
            .eval_script(
                &mut doc,
                "const box = document.getElementById('box'); \
                 if (box.classList.contains('a') !== true) { throw new Error('box must contain a'); } \
                 if (box.classList.contains('b') !== true) { throw new Error('box must contain b'); } \
                 if (box.classList.contains('c') !== false) { throw new Error('box must not contain c yet'); } \
                 box.classList.add('c'); \
                 if (box.classList.contains('c') !== true) { throw new Error('box must contain c after add'); } \
                 if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,b,c') { throw new Error('class must hold tokens a, b, c after add'); } \
                 box.classList.add('a'); \
                 if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,b,c') { throw new Error('re-adding a must not change the class string'); } \
                 box.classList.remove('b'); \
                 if (box.classList.contains('b') !== false) { throw new Error('box must not contain b after remove'); } \
                 if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,c') { throw new Error('class must hold tokens a, c after remove'); } \
                 if (box.classList.toggle('d') !== true) { throw new Error('first toggle of d must return true (now present)'); } \
                 if (box.classList.contains('d') !== true) { throw new Error('box must contain d after first toggle'); } \
                 if (box.classList.toggle('d') !== false) { throw new Error('second toggle of d must return false (now absent)'); } \
                 if (box.classList.contains('d') !== false) { throw new Error('box must not contain d after second toggle'); } \
                 if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,c') { throw new Error('class must hold tokens a, c after toggling d twice'); }",
            )
            .expect("classList accuracy script must run");
        assert!(
            mutated,
            "classList mutations on a connected element must mark dom_mutated"
        );
    }


    #[test]
    fn element_class_list_enforces_guards_and_detached_behavior() {
        let mut doc = doc_with("<div id=\"wrap\"><div id=\"box\" class=\"a b\"></div></div>");
        let mut js = JsRuntime::new(100_000);
        // Invalid tokens (empty, or containing ASCII
        // whitespace) and non-string arguments are safe no-ops:
        // `toggle` returns false, `contains` returns false, the
        // `class` attribute stays exactly 'a b', and the DOM
        // stays clean (Task 44).
        let mutated = js
            .eval_script(
                &mut doc,
                "const box = document.getElementById('box'); \
                 box.classList.add(''); \
                 box.classList.add('x y'); \
                 box.classList.add(123); \
                 box.classList.remove(''); \
                 if (box.classList.toggle('') !== false) { throw new Error('toggle of empty token must return false'); } \
                 if (box.classList.toggle('x y') !== false) { throw new Error('toggle of whitespace token must return false'); } \
                 if (box.classList.contains('') !== false) { throw new Error('contains of empty token must return false'); } \
                 if (box.classList.contains(123) !== false) { throw new Error('contains of a non-string must return false'); } \
                 if (box.getAttribute('class') !== 'a b') { throw new Error('invalid-token no-ops must leave class exactly a b'); }",
            )
            .expect("classList guard script must run");
        assert!(
            !mutated,
            "classList invalid-token no-ops must not mark dom_mutated"
        );
        // A detached ghost div (with an id and class g1) is
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             ghost.setAttribute('class', 'g1'); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        // `classList` works inside the detached subtree — `add`
        // really adds the token — but because ghost is not
        // connected, nothing marks the DOM dirty.
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 if (ghost2.classList.contains('g1') !== true) { throw new Error('detached ghost must contain g1'); } \
                 ghost2.classList.add('g2'); \
                 if (ghost2.classList.contains('g2') !== true) { throw new Error('detached add must make ghost contain g2'); } \
                 if (ghost2.getAttribute('class').split(' ').sort().join(',') !== 'g1,g2') { throw new Error('detached class must hold tokens g1, g2'); }",
            )
            .expect("detached ghost classList script must run");
        assert!(
            !mutated,
            "classList mutations on a detached element must not mark dom_mutated"
        );
        // The detached `add` really mutated the ghost: attach
        // it to the connected wrap (Task 39/40 way) and read
        // its class back. That eval is dirty by construction
        // (connected append), so only the class is asserted.
        js.eval_script(
            &mut doc,
            "const wrap2 = document.getElementById('wrap'); \
             const ghost3 = globalThis.__ghost; \
             wrap2.appendChild(ghost3); \
             if (ghost3.getAttribute('class').split(' ').sort().join(',') !== 'g1,g2') { throw new Error('attached ghost class must still hold tokens g1, g2'); }",
        )
        .expect("attach ghost script must run");
    }


    #[test]
    fn element_class_list_nonbreaking_space_token_round_trips() {
        // PR #44 review P2: a token containing a nonbreaking
        // space (U+00A0) is valid under ASCII-whitespace rules,
        // so add / contains / remove must all treat it as one
        // token (Unicode splitting would break the round trip).
        let mut doc = doc_with("<div id=\"box\" class=\"a\"></div>");
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(
                &mut doc,
                "const box = document.getElementById('box'); \
                 box.classList.add('x\u{00a0}y'); \
                 if (box.classList.contains('x\u{00a0}y') !== true) { throw new Error('NBSP token must be found after add'); } \
                 box.classList.remove('x\u{00a0}y'); \
                 if (box.classList.contains('x\u{00a0}y') !== false) { throw new Error('NBSP token must be gone after remove'); } \
                 if (box.getAttribute('class') !== 'a') { throw new Error('class must be back to a'); }",
            )
            .expect("NBSP classList script must run");
        assert!(mutated, "classList NBSP mutations must mark dom_mutated");
    }



    #[test]
    fn element_first_child_last_child_next_sibling_previous_sibling_include_text_nodes() {
        let mut doc = doc_with("<div id=\"wrap\">Hello<span id=\"a\">A</span>World<b id=\"b\">B</b>!</div><div id=\"box\"><span id=\"s1\">x</span><span id=\"s2\">y</span></div>");
        let mut js = JsRuntime::new(100_000);
        // The accessors read the RAW children list, so text
        // nodes appear as siblings and boundary children
        // (Task 45) — unlike the Task 27/31 element-only
        // traversal. The DOM is written with no whitespace
        // between tags, and `parse_simple_html` drops
        // whitespace-only text chunks anyway, so no stray
        // whitespace text nodes can appear. Only `nodeType`
        // is asserted on text nodes (`nodeName` is `""` for
        // them, not `"#text"`); `nodeName` is asserted only on
        // element children. Pure reads, so the DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 if (wrap.firstChild.nodeType !== 3) { throw new Error('wrap.firstChild must be a text node (Hello)'); } \
                 if (wrap.lastChild.nodeType !== 3) { throw new Error('wrap.lastChild must be a text node (!)'); } \
                 const a = document.getElementById('a'); \
                 if (a.previousSibling.nodeType !== 3) { throw new Error('a.previousSibling must be a text node (Hello)'); } \
                 if (a.nextSibling.nodeType !== 3) { throw new Error('a.nextSibling must be a text node (World)'); } \
                 const b = document.getElementById('b'); \
                 if (b.previousSibling.nodeType !== 3) { throw new Error('b.previousSibling must be a text node (World)'); } \
                 if (b.nextSibling.nodeType !== 3) { throw new Error('b.nextSibling must be a text node (!)'); } \
                 if (a.firstChild.nodeType !== 3) { throw new Error('a.firstChild must be a text node (A)'); } \
                 const box = document.getElementById('box'); \
                 if (box.firstChild.nodeType !== 1) { throw new Error('box.firstChild must be an element'); } \
                 if (box.firstChild.nodeName !== 'SPAN') { throw new Error('box.firstChild must be SPAN'); } \
                 const s1 = document.getElementById('s1'); \
                 if (s1.nextSibling.nodeType !== 1) { throw new Error('s1.nextSibling must be an element'); } \
                 if (s1.nextSibling.nodeName !== 'SPAN') { throw new Error('s1.nextSibling must be SPAN'); } \
                 const s2 = document.getElementById('s2'); \
                 if (s1.previousSibling !== null) { throw new Error('s1.previousSibling must be null (first child)'); } \
                 if (s2.nextSibling !== null) { throw new Error('s2.nextSibling must be null (last child)'); }",
            )
            .expect("firstChild/lastChild/nextSibling/previousSibling script must run");
        assert!(
            !mutated,
            "reading firstChild/lastChild/nextSibling/previousSibling must not mark dom_mutated"
        );
    }


    #[test]
    fn element_sibling_and_child_accessors_ignore_detached_nodes() {
        let mut doc = doc_with("<div id=\"wrap\"><div id=\"empty\"></div></div>");
        let mut js = JsRuntime::new(100_000);
        // A detached ghost div with a real child span is
        // created in one eval and stashed on `globalThis`
        // (Tasks 30/32 split-eval pattern). Its accessors
        // must all read `null`: the Task 27 contract says a
        // detached subtree never leaks its tree relations,
        // even though the child really exists in the arena.
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             const inner = document.createElement('span'); \
             ghost.appendChild(inner); \
             globalThis.__ghost = ghost;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 if (ghost2.firstChild !== null) { throw new Error('detached ghost.firstChild must be null'); } \
                 if (ghost2.lastChild !== null) { throw new Error('detached ghost.lastChild must be null'); } \
                 if (ghost2.nextSibling !== null) { throw new Error('detached ghost.nextSibling must be null'); } \
                 if (ghost2.previousSibling !== null) { throw new Error('detached ghost.previousSibling must be null'); }",
            )
            .expect("detached ghost child/sibling script must run");
        assert!(
            !mutated,
            "reading firstChild/lastChild/nextSibling/previousSibling on a detached element must not mark dom_mutated"
        );
        // An empty connected element has no children at all:
        // both boundary accessors read `null`, cleanly.
        let mutated = js
            .eval_script(
                &mut doc,
                "const empty = document.getElementById('empty'); \
                 if (empty.firstChild !== null) { throw new Error('empty.firstChild must be null'); } \
                 if (empty.lastChild !== null) { throw new Error('empty.lastChild must be null'); }",
            )
            .expect("empty element child script must run");
        assert!(
            !mutated,
            "reading firstChild/lastChild on an empty element must not mark dom_mutated"
        );
    }


    #[test]
    fn document_create_text_node_creates_detached_text_nodes() {
        let mut doc =
            doc_with("<html><body><div id=\"wrap\"><span id=\"kid\">Kid</span></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // `document.createTextNode` creates a detached text node:
        // `nodeType` 3, `nodeName` '' (Task 45: not '#text'),
        // `isConnected` false. Creating a node marks the DOM
        // dirty unconditionally (same rule as `createElement`,
        // Task 17, verified in code), so this eval asserts
        // `dom_mutated == true`, never `false`.
        let mutated = js
            .eval_script(
                &mut doc,
                "const t = document.createTextNode('Hello'); \
                 if (t === null) { throw new Error('createTextNode must return a handle'); } \
                 if (t.nodeType !== 3) { throw new Error('text node.nodeType must be 3'); } \
                 if (t.nodeName !== '') { throw new Error('text node.nodeName must be empty'); } \
                 if (t.isConnected !== false) { throw new Error('new text node must be detached'); }",
            )
            .expect("createTextNode script must run");
        assert!(
            mutated,
            "document.createTextNode must mark dom_mutated (same rule as createElement)"
        );
        // An empty string is a valid argument: it creates an
        // empty text node (nodeType 3), not `null`.
        let mutated = js
            .eval_script(
                &mut doc,
                "const empty = document.createTextNode(''); \
                 if (empty === null) { throw new Error('createTextNode(\"\") must return a handle'); } \
                 if (empty.nodeType !== 3) { throw new Error('empty text node.nodeType must be 3'); }",
            )
            .expect("createTextNode('') script must run");
        assert!(
            mutated,
            "document.createTextNode('') must mark dom_mutated"
        );
        // Appending the new text node to the connected #wrap
        // attaches it: `isConnected` becomes true, and
        // `wrap.textContent` gains the new text — `inner_text`
        // (Task 32) joins sibling text with a single space, so
        // the result is 'Kid World', not 'KidWorld' (verified
        // in `collect_text` before writing the assertion).
        let mutated = js
            .eval_script(
                &mut doc,
                "const t2 = document.createTextNode('World'); \
                 const wrap = document.getElementById('wrap'); \
                 wrap.appendChild(t2); \
                 if (t2.isConnected !== true) { throw new Error('appended text node must be connected'); } \
                 if (wrap.textContent !== 'Kid World') { throw new Error('wrap.textContent must be Kid World, got ' + wrap.textContent); }",
            )
            .expect("append text node script must run");
        assert!(
            mutated,
            "appending a text node to a connected element must mark dom_mutated"
        );
    }


    #[test]
    fn document_create_text_node_rejects_non_string_arguments() {
        let mut doc =
            doc_with("<html><body><div id=\"wrap\">Hi</div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // Non-string and missing arguments are safe no-ops
        // returning `null` without creating a node — and this
        // eval creates nothing, so the DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.createTextNode(123) !== null) { throw new Error('createTextNode(123) must be null'); } \
                 if (document.createTextNode(null) !== null) { throw new Error('createTextNode(null) must be null'); } \
                 if (document.createTextNode() !== null) { throw new Error('createTextNode() must be null'); }",
            )
            .expect("createTextNode invalid args script must run");
        assert!(
            !mutated,
            "createTextNode with non-string/missing args must not mark dom_mutated"
        );
    }


    #[test]
    fn node_value_reads_and_writes_text_nodes_only() {
        let mut doc =
            doc_with("<html><body><div id=\"wrap\">Hello<span id=\"a\">A</span></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // Reads only: the text node reads its text, elements read
        // `null` (standard DOM), and `textContent` joins sibling
        // text with a single space (`collect_text`, Task 32) —
        // 'Hello A', not 'HelloA' (verified in code before
        // writing the assertion). Nothing mutates, so the DOM
        // stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 const a = document.getElementById('a'); \
                 if (wrap.firstChild.nodeValue !== 'Hello') { throw new Error('wrap.firstChild.nodeValue must be Hello, got ' + wrap.firstChild.nodeValue); } \
                 if (wrap.nodeValue !== null) { throw new Error('wrap.nodeValue must be null'); } \
                 if (a.nodeValue !== null) { throw new Error('a.nodeValue must be null'); } \
                 if (a.firstChild.nodeValue !== 'A') { throw new Error('a.firstChild.nodeValue must be A'); } \
                 if (wrap.textContent !== 'Hello A') { throw new Error('wrap.textContent must be Hello A, got ' + wrap.textContent); }",
            )
            .expect("nodeValue read script must run");
        assert!(
            !mutated,
            "reading nodeValue must not mark dom_mutated"
        );
        // Writing a new value to the connected text node changes
        // the text and marks the DOM dirty; `textContent` tracks
        // the change ('Hi A').
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap2 = document.getElementById('wrap'); \
                 wrap2.firstChild.nodeValue = 'Hi'; \
                 if (wrap2.firstChild.nodeValue !== 'Hi') { throw new Error('wrap.firstChild.nodeValue must be Hi after the write'); } \
                 if (wrap2.textContent !== 'Hi A') { throw new Error('wrap.textContent must be Hi A after the write, got ' + wrap2.textContent); }",
            )
            .expect("nodeValue write script must run");
        assert!(
            mutated,
            "writing nodeValue on a connected text node must mark dom_mutated"
        );
        // Writing the same value again is a no-op (helper returns
        // `false`), so the DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap3 = document.getElementById('wrap'); \
                 wrap3.firstChild.nodeValue = 'Hi'; \
                 if (wrap3.firstChild.nodeValue !== 'Hi') { throw new Error('wrap.firstChild.nodeValue must stay Hi'); }",
            )
            .expect("nodeValue same-value script must run");
        assert!(
            !mutated,
            "writing the same nodeValue must not mark dom_mutated"
        );
        // Setting `nodeValue` on an element is a safe no-op (the
        // helper returns `false` for non-text nodes): it stays
        // `null` and the DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap4 = document.getElementById('wrap'); \
                 wrap4.nodeValue = 'x'; \
                 if (wrap4.nodeValue !== null) { throw new Error('wrap.nodeValue must stay null after a set on an element'); } \
                 if (wrap4.textContent !== 'Hi A') { throw new Error('wrap.textContent must stay Hi A, got ' + wrap4.textContent); }",
            )
            .expect("nodeValue element-set script must run");
        assert!(
            !mutated,
            "setting nodeValue on an element must not mark dom_mutated"
        );
    }


    #[test]
    fn node_value_ignores_non_string_and_detached_nodes() {
        let mut doc =
            doc_with("<html><body><div id=\"wrap\">Hello<span id=\"a\">A</span></div></body></html>");
        let mut js = JsRuntime::new(100_000);
        // Non-string arguments are safe no-ops (`arg_string_strict`,
        // no `ToString` coercion): the text keeps its value and the
        // DOM stays clean.
        let mutated = js
            .eval_script(
                &mut doc,
                "const wrap = document.getElementById('wrap'); \
                 const t = wrap.firstChild; \
                 t.nodeValue = 123; \
                 if (t.nodeValue !== 'Hello') { throw new Error('nodeValue = 123 must be a safe no-op'); } \
                 t.nodeValue = null; \
                 if (t.nodeValue !== 'Hello') { throw new Error('nodeValue = null must be a safe no-op'); }",
            )
            .expect("nodeValue non-string script must run");
        assert!(
            !mutated,
            "setting nodeValue to a non-string must not mark dom_mutated"
        );
        // A detached text node (split-eval + `globalThis` pattern,
        // Tasks 30/32/33/42): it reads its text, and writing a new
        // value sticks in the detached subtree — but the DOM stays
        // clean, because the dirty marking is gated on
        // connectedness. Creating the node marks the DOM dirty
        // unconditionally (same rule as `createElement`, Task 17),
        // so this eval asserts `dom_mutated == true`.
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost = document.createTextNode('Ghost'); \
                 globalThis.__ghost = ghost; \
                 if (ghost.nodeValue !== 'Ghost') { throw new Error('detached text node nodeValue must be Ghost'); }",
            )
            .expect("create detached text node script must run");
        assert!(
            mutated,
            "document.createTextNode must mark dom_mutated"
        );
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost2 = globalThis.__ghost; \
                 ghost2.nodeValue = 'Boo'; \
                 if (ghost2.nodeValue !== 'Boo') { throw new Error('detached nodeValue write must stick, got ' + ghost2.nodeValue); }",
            )
            .expect("detached nodeValue write script must run");
        assert!(
            !mutated,
            "writing nodeValue on a detached text node must not mark dom_mutated"
        );
        // Attaching the ghost to the connected #wrap proves the
        // detached mutation really happened (Task 39/40 pattern):
        // `textContent` joins sibling text with a single space
        // (`collect_text`, Task 32), so the result is 'Hello A
        // Boo' (verified in code before writing the assertion).
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost3 = globalThis.__ghost; \
                 const wrap2 = document.getElementById('wrap'); \
                 wrap2.appendChild(ghost3); \
                 if (wrap2.textContent !== 'Hello A Boo') { throw new Error('wrap.textContent must be Hello A Boo after attaching the ghost, got ' + wrap2.textContent); }",
            )
            .expect("attach ghost script must run");
        assert!(
            mutated,
            "appending the ghost text node must mark dom_mutated"
        );
    }


    #[test]
    fn node_value_edit_on_active_title_text_syncs_cached_title() {
        let mut doc = doc_with(
            "<html><head><title>Initial</title></head><body><p id=\"p\">Hi</p></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        // Materialize the title into a text node first (the parsed
        // title lives only in the cached field until then).
        js.eval_script(&mut doc, "document.title = 'Materialized';")
            .expect("materialize title script must run");
        // Editing the active title's text node through `nodeValue`
        // must refresh the cached field too, so both readers agree
        // (PR #45 review P2): `document.title` reads the element,
        // `document.getTitle()` reads the cached field.
        let mutated = js
            .eval_script(
                &mut doc,
                "const titleEl = document.getElementsByTagName('title')[0]; \
                 titleEl.firstChild.nodeValue = 'Edited'; \
                 if (document.title !== 'Edited') { throw new Error('document.title must be Edited'); } \
                 if (document.getTitle() !== 'Edited') { throw new Error('getTitle must be Edited after nodeValue edit'); }",
            )
            .expect("title nodeValue edit script must run");
        assert!(mutated, "title text edit must mark dom_mutated");
        // An unrelated text-node edit must not touch the cache.
        js.eval_script(
            &mut doc,
            "document.getElementById('p').firstChild.nodeValue = 'Bye'; \
             if (document.getTitle() !== 'Edited') { throw new Error('unrelated edit must not change cached title'); }",
        )
        .expect("unrelated nodeValue edit script must run");
    }

    #[test]
    fn dataset_reads_and_writes_data_attributes_live() {
        let mut doc = doc_with(
            "<div id=\"box\" data-user-id=\"42\" data-role=\"admin\"></div>",
        );
        let mut js = JsRuntime::new(100_000);
        // Parsed `data-*` attributes read back camelCased;
        // writing a camelCase property creates the kebab-case
        // attribute, and both directions stay live through
        // `getAttribute` / `setAttribute`. Non-string values
        // coerce with ToString (Task 48).
        let mutated = js
            .eval_script(
                &mut doc,
                "const box = document.getElementById('box'); \
                 if (box.dataset.userId !== '42') { throw new Error('dataset.userId must read data-user-id'); } \
                 if (box.dataset.role !== 'admin') { throw new Error('dataset.role must read data-role'); } \
                 if (box.dataset.missing !== undefined) { throw new Error('missing dataset prop must be undefined'); } \
                 box.dataset.userName = 'Rizky'; \
                 if (box.getAttribute('data-user-name') !== 'Rizky') { throw new Error('dataset.userName must write data-user-name'); } \
                 box.setAttribute('data-user-id', '43'); \
                 if (box.dataset.userId !== '43') { throw new Error('setAttribute must be visible through dataset'); } \
                 box.dataset.count = 7; \
                 if (box.dataset.count !== '7') { throw new Error('dataset must coerce values to strings'); } \
                 if (box.getAttribute('data-count') !== '7') { throw new Error('coerced value must land in data-count'); }",
            )
            .expect("dataset read/write script must run");
        assert!(
            mutated,
            "dataset writes on a connected element must mark dom_mutated"
        );
    }

    #[test]
    fn dataset_keys_in_delete_and_descriptor_reflect_live_attributes() {
        let mut doc = doc_with(
            "<div id=\"box\" data-user-id=\"42\" data-role=\"admin\" title=\"t\"></div>",
        );
        let mut js = JsRuntime::new(100_000);
        // `Object.keys` lists only data properties (sorted),
        // `in` probes presence, the descriptor is writable /
        // enumerable / configurable, spread copies live values,
        // and `delete` removes the attribute (Task 48).
        let mutated = js
            .eval_script(
                &mut doc,
                "const box2 = document.getElementById('box'); \
                 if (Object.keys(box2.dataset).join(',') !== 'role,userId') { throw new Error('Object.keys must list role,userId'); } \
                 if (!('userId' in box2.dataset)) { throw new Error('userId must be in dataset'); } \
                 if ('title' in box2.dataset) { throw new Error('non-data attributes must not be in dataset'); } \
                 const desc = Object.getOwnPropertyDescriptor(box2.dataset, 'userId'); \
                 if (!desc || desc.value !== '42' || desc.writable !== true || desc.enumerable !== true || desc.configurable !== true) { throw new Error('descriptor must be writable/enumerable/configurable with the live value'); } \
                 if (Object.getOwnPropertyDescriptor(box2.dataset, 'missing') !== undefined) { throw new Error('missing descriptor must be undefined'); } \
                 const copy = { ...box2.dataset }; \
                 if (copy.userId !== '42' || copy.role !== 'admin') { throw new Error('spread must copy live dataset values'); } \
                 if (delete box2.dataset.role !== true) { throw new Error('delete must return true'); } \
                 if ('role' in box2.dataset) { throw new Error('deleted prop must leave dataset'); } \
                 if (box2.hasAttribute('data-role')) { throw new Error('delete must remove the data-role attribute'); } \
                 if (Object.keys(box2.dataset).join(',') !== 'userId') { throw new Error('keys must shrink after delete'); }",
            )
            .expect("dataset keys/in/delete script must run");
        assert!(
            mutated,
            "dataset delete on a connected element must mark dom_mutated"
        );
    }

    #[test]
    fn dataset_invalid_name_throws_syntax_error_without_mutating() {
        let mut doc = doc_with("<div id=\"box\" data-user-id=\"42\"></div>");
        let mut js = JsRuntime::new(100_000);
        // A property name containing `-` + lowercase cannot
        // round-trip, so setting it throws `SyntaxError` and
        // creates no attribute. `-` + digit and leading
        // uppercase are valid and convert spec-exactly
        // (Task 48).
        let mutated = js
            .eval_script(
                &mut doc,
                "const box3 = document.getElementById('box'); \
                 let caught = ''; \
                 try { box3.dataset['user-id'] = 'x'; } catch (e) { caught = e.name; } \
                 if (caught !== 'SyntaxError') { throw new Error('invalid dataset name must throw SyntaxError, got ' + caught); } \
                 if (box3.getAttribute('data-user-id') !== '42') { throw new Error('rejected write must not touch data-user-id'); } \
                 box3.dataset['x-1'] = 'digit'; \
                 if (box3.getAttribute('data-x-1') !== 'digit') { throw new Error('dash-digit name must write data-x-1'); } \
                 if (box3.dataset['x-1'] !== 'digit') { throw new Error('dash-digit name must read back'); }",
            )
            .expect("dataset invalid-name script must run");
        assert!(
            mutated,
            "the valid dash-digit write must mark dom_mutated"
        );
        // The rejected write alone must not dirty the DOM.
        let mutated = js
            .eval_script(
                &mut doc,
                "const box4 = document.getElementById('box'); \
                 try { box4.dataset['bad-name'] = 'y'; } catch (e) {} \
                 if (box4.hasAttribute('data-bad-name')) { throw new Error('rejected write must create no attribute'); }",
            )
            .expect("dataset rejected-write script must run");
        assert!(
            !mutated,
            "a rejected dataset write must not mark dom_mutated"
        );
    }

    #[test]
    fn dataset_detached_same_value_and_symbol_writes_behave() {
        let mut doc = doc_with("<div id=\"box\" data-state=\"on\"></div>");
        let mut js = JsRuntime::new(100_000);
        // Same-value writes and deleting a missing property are
        // no-ops that stay clean; symbol properties pass
        // through to the target without touching attributes
        // or `Object.keys` (Task 48). Each `dataset` access
        // builds a fresh proxy (identity not promised, the
        // classList pattern), so the symbol check holds one
        // reference.
        let mutated = js
            .eval_script(
                &mut doc,
                "const box5 = document.getElementById('box'); \
                 box5.dataset.state = 'on'; \
                 delete box5.dataset.absent; \
                 const sym = Symbol('tag'); \
                 const ds5 = box5.dataset; \
                 ds5[sym] = 'kept'; \
                 if (ds5[sym] !== 'kept') { throw new Error('symbol prop must pass through'); } \
                 if (Object.keys(ds5).join(',') !== 'state') { throw new Error('symbol props must not appear in Object.keys'); } \
                 const own = Reflect.ownKeys(ds5); \
                 if (own.length !== 2 || own[0] !== 'state' || own[1] !== sym) { throw new Error('Reflect.ownKeys must list data keys plus target symbols'); } \
                 const spread5 = { ...ds5 }; \
                 if (spread5[sym] !== 'kept' || spread5.state !== 'on') { throw new Error('spread must copy symbol and data props'); } \
                 if (box5.getAttribute('data-state') !== 'on') { throw new Error('data-state must stay on'); }",
            )
            .expect("dataset no-op script must run");
        assert!(
            !mutated,
            "same-value / missing-delete / symbol writes must not mark dom_mutated"
        );
        // A detached ghost's dataset works inside its subtree
        // but never dirties the live DOM (classList pattern).
        js.eval_script(
            &mut doc,
            "const ghost = document.createElement('div'); \
             ghost.setAttribute('id', 'ghost'); \
             globalThis.__ghost48 = ghost;",
        )
        .expect("ghost creation script must run");
        let mutated = js
            .eval_script(
                &mut doc,
                "const ghost48 = globalThis.__ghost48; \
                 ghost48.dataset.mode = 'detached'; \
                 if (ghost48.dataset.mode !== 'detached') { throw new Error('detached dataset must read back'); } \
                 if (ghost48.getAttribute('data-mode') !== 'detached') { throw new Error('detached write must land in the attribute'); } \
                 delete ghost48.dataset.mode; \
                 if ('mode' in ghost48.dataset) { throw new Error('detached delete must remove the prop'); }",
            )
            .expect("detached dataset script must run");
        assert!(
            !mutated,
            "detached dataset writes must not mark dom_mutated"
        );
    }

    #[test]
    fn textcontent_assignment_with_nested_element_replaces_all_children() {
        // Regression test for issue #49 (Dot static audit of main
        // 1c16052): assigning `textContent` must replace ALL
        // children — nested elements included — and clear the
        // parent link of every removed child, so saved references
        // report `isConnected === false`.
        let mut doc = doc_with(
            "<html><body><div id=\"box\">Lead<span id=\"kid\">Old</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(
                &mut doc,
                "let box49 = document.getElementById('box'); \
                 let kid49 = document.getElementById('kid'); \
                 let lead49 = box49.firstChild; \
                 box49.textContent = 'Fresh'; \
                 if (box49.textContent !== 'Fresh') { throw new Error('box.textContent must be Fresh, got ' + box49.textContent); } \
                 if (box49.childElementCount !== 0) { throw new Error('nested span must be removed, childElementCount=' + box49.childElementCount); } \
                 if (document.getElementById('kid') !== null) { throw new Error('removed span must not resolve via getElementById'); } \
                 if (kid49.isConnected !== false) { throw new Error('saved span reference must report isConnected false'); } \
                 if (lead49.isConnected !== false) { throw new Error('saved text reference must report isConnected false'); }",
            )
            .expect("textContent replacement script must run");
        assert!(mutated, "textContent assignment must mark dom_mutated");
    }

    #[test]
    fn textcontent_same_text_with_nested_element_still_replaces_children() {
        // Issue #49 follow-through: the setter's same-value
        // no-op must not leave nested element children behind
        // when the assigned text equals the current inner text.
        let mut doc = doc_with(
            "<html><body><div id=\"box\">Lead<span id=\"kid\">Old</span></div></body></html>",
        );
        let mut js = JsRuntime::new(100_000);
        let mutated = js
            .eval_script(
                &mut doc,
                "let box49s = document.getElementById('box'); \
                 if (box49s.textContent !== 'Lead Old') { throw new Error('precondition inner text, got ' + box49s.textContent); } \
                 box49s.textContent = 'Lead Old'; \
                 if (box49s.childElementCount !== 0) { throw new Error('nested span must be removed on same-text assignment'); } \
                 if (box49s.textContent !== 'Lead Old') { throw new Error('text must stay Lead Old, got ' + box49s.textContent); }",
            )
            .expect("same-text textContent script must run");
        assert!(mutated, "replacing nested children must mark dom_mutated");
    }
}
