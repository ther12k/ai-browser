//! Synthetic event objects (`build_event_object`) and listener
//! invocation (`JsRuntime::invoke_listeners`). Split out of
//! `lib.rs` (PR #70); no behavior change.

use std::rc::Rc;

use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{js_string, Context, JsObject, JsString, JsValue, NativeFunction};
use dom_css::{Document, DomNodeId};

use crate::bridge::{DocBindingGuard, HostBridge};
use crate::element::build_element_object;
use crate::JsRuntime;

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
/// Event object plus `KeyboardEvent.key` /
/// `shiftKey` for keydown dispatch (ADR-0081).
pub(crate) fn build_event_object_key(
    context: &mut Context,
    bridge: *const HostBridge,
    event_type: &str,
    target_handle: JsObject,
    current_target_handle: JsObject,
    key: Option<(&str, bool)>,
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
    if let Some((key, shift)) = key {
        init.property(
            js_string!("key"),
            JsValue::from(JsString::from(key)),
            Attribute::all(),
        );
        init.property(
            js_string!("shiftKey"),
            JsValue::from(shift),
            Attribute::all(),
        );
    }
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

impl JsRuntime {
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
    pub(crate) fn invoke_listeners(
        &mut self,
        doc: &mut Document,
        target: DomNodeId,
        event_type: &str,
        event_target: DomNodeId,
    ) -> bool {
        self.invoke_listeners_key(doc, target, event_type, event_target, None)
    }

    pub(crate) fn invoke_listeners_key(
        &mut self,
        doc: &mut Document,
        target: DomNodeId,
        event_type: &str,
        event_target: DomNodeId,
        key: Option<(&str, bool)>,
    ) -> bool {
        let registry_key = (target, event_type.to_string());
        // Snapshot registration IDs only (Dot #242 R4):
        // the callback is resolved live by ID below, so
        // a handler slot reassigned by an earlier listener
        // runs its NEW callback, while removed/re-added
        // registrations (new IDs) still skip this dispatch.
        let listener_ids: Vec<u64> = self
            .bridge
            .listeners
            .borrow()
            .get(&registry_key)
            .map(|list| list.iter().map(|(id, _)| *id).collect())
            .unwrap_or_default();
        let mut mutated_any = false;
        for registration_id in &listener_ids {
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
            let callback = self
                .bridge
                .listeners
                .borrow()
                .get(&registry_key)
                .and_then(|live| {
                    live.iter()
                        .find(|(id, _)| id == registration_id)
                        .map(|(_, callback)| callback.clone())
                });
            let Some(callback) = callback else {
                continue;
            };
            // Bind the active document for the duration of this
            // synchronous call; the guard clears the pointer when it
            // drops, even if the callback errors or panics.
            let _guard = DocBindingGuard::bind(&self.bridge, doc as *mut Document);
            self.bridge.mutated.set(false);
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
                build_element_object(&mut self.vm.context, Rc::as_ptr(&self.bridge), event_target);
            let current_target_handle =
                build_element_object(&mut self.vm.context, Rc::as_ptr(&self.bridge), target);
            let event = build_event_object_key(
                &mut self.vm.context,
                Rc::as_ptr(&self.bridge),
                event_type,
                target_handle,
                current_target_handle.clone(),
                key,
            );
            // Handler-slot identity is determined BEFORE
            // invocation (Dot #242 R3 P2): a handler that
            // clears/reassigns its own onclick and then
            // returns false still cancels the default.
            let is_handler_slot = self
                .bridge
                .property_handlers
                .borrow()
                .get(&registry_key)
                .and_then(|slot| slot.registration_id)
                == Some(*registration_id);
            let result = callback.call(
                &JsValue::from(current_target_handle),
                &[JsValue::from(event)],
                &mut self.vm.context,
            );
            if let Ok(value) = &result {
                mutated_any |= self.bridge.mutated.get();
                // Event-handler slot semantics (Neon #242):
                // a handler (inline attribute or IDL
                // property — one slot) returning `false`
                // cancels the default action, exactly like
                // `preventDefault()`. Plain
                // `addEventListener` callbacks returning
                // false do not.
                if is_handler_slot && value.as_boolean() == Some(false) {
                    self.bridge.default_prevented.set(true);
                }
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
}
