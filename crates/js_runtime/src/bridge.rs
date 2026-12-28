//! Host bridge between the persistent Boa `Context` and the Rust
//! host: the shared [`HostBridge`] slot, its `active_doc` accessor,
//! and the [`DocBindingGuard`] RAII guard that binds/clears the
//! active document pointer. Split out of `lib.rs` (PR #70); no
//! behavior change.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use boa_engine::JsObject;
use dom_css::{Document, DomNodeId};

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
/// (node, event type) -> [(registration id, callback)]
pub(crate) type ListenerRegistry = HashMap<(DomNodeId, String), Vec<(u64, JsObject)>>;

/// The one event-handler slot for a (node, event type): the
/// inline content attribute (`onclick="…"`) and the IDL
/// property (`element.onclick = fn`) are the SAME handler
/// in DOM terms, so both write through this record.
/// `registration_id` is the slot's entry inside
/// `listeners` (`None` = handler currently null, e.g.
/// after `element.onclick = null`); `attr_snapshot` is the
/// content-attribute value last reconciled into the slot,
/// so an unchanged attribute never resurrects over an IDL
/// assignment/clear, while a changed attribute (via
/// `setAttribute` or a re-parse) replaces the handler.
#[derive(Clone, Copy)]
pub(crate) struct HandlerSlot {
    pub(crate) registration_id: Option<u64>,
    pub(crate) attr_snapshot: Option<u64>,
}

/// FNV-1a hash of a content-attribute value, stored in
/// [`HandlerSlot::attr_snapshot`] instead of the string so
/// the slot record stays `Copy` and bounded.
pub(crate) fn attr_hash(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) struct HostBridge {
    pub(crate) doc: Cell<*mut Document>,
    pub(crate) mutated: Cell<bool>,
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
    pub(crate) listeners: RefCell<ListenerRegistry>,
    /// Event-handler slots (`element.onclick = fn` and the
    /// inline `onclick` content attribute — one slot, see
    /// [`HandlerSlot`]): (node, event type) -> slot record.
    /// Reassigning a non-null handler replaces its callback
    /// IN PLACE, preserving its position among
    /// `addEventListener` listeners (DOM event-handler
    /// processing); setting `null` or a non-callable clears
    /// it, and a later assignment appends. Counted in
    /// `listener_count` like any other registration and
    /// cleared with the registry in
    /// `reset_for_navigation`.
    pub(crate) property_handlers: RefCell<HashMap<(DomNodeId, String), HandlerSlot>>,
    /// Monotonically increasing ID handed out to each
    /// `addEventListener` registration (Review 2/3 P2, PR #6).
    /// Never reset: IDs stay unique for the bridge's lifetime, so
    /// a callback removed and re-registered during a dispatch (a
    /// new ID) is never mistaken for the registration that
    /// dispatch snapshotted. `u64` overflow is not a practical
    /// concern.
    pub(crate) next_listener_id: Cell<u64>,
    /// Live registration count across all (node, event type) keys,
    /// maintained incrementally so the `MAX_LISTENERS` cap check in
    /// `addEventListener` is O(1) instead of a registry scan a
    /// hostile script could make quadratic. Incremented on
    /// registration, decremented by however many entries
    /// `removeEventListener` actually removed, reset to 0 with the
    /// registry in `reset_for_navigation`.
    pub(crate) listener_count: Cell<usize>,
    /// Set when any `addEventListener` callback in the current
    /// dispatch calls `event.preventDefault()`. Reset to `false` at
    /// the start of each `dispatch_synthetic_event` call; read by
    /// the Click/Submit arms to suppress the default navigation or
    /// GET submission. Task 21.
    pub(crate) default_prevented: Cell<bool>,
    /// Set when any `addEventListener` callback in the current
    /// dispatch calls `event.stopPropagation()`. Reset to `false`
    /// at the start of each `dispatch_synthetic_event` call. The
    /// remaining listeners on the same target still run; only
    /// subsequent targets are skipped — in the current
    /// single-target dispatch model that is the enclosing
    /// `<form>`'s "submit" listeners, which the Submit arm skips
    /// when this flag is set. Task 22.
    pub(crate) propagation_stopped: Cell<bool>,
    /// Set when any callback calls
    /// `event.stopImmediatePropagation()`; also sets
    /// `propagation_stopped`. Reset to `false` at the start of
    /// each `dispatch_synthetic_event` call; read by
    /// `invoke_listeners` to skip the remaining listeners on the
    /// same target immediately. Task 22.
    pub(crate) immediate_propagation_stopped: Cell<bool>,
    /// The realm's intrinsic `Proxy` constructor, captured in
    /// `build_context` before any page script runs (Task 48).
    /// The `dataset` getter constructs its proxy through this
    /// handle instead of reading `globalThis.Proxy` at access
    /// time, so a page that overwrites or deletes the global
    /// cannot break or hijack `element.dataset`. Refreshed on
    /// every `build_context` (the handle belongs to that
    /// context, like the listener callbacks); `None` only
    /// before the first context is built.
    pub(crate) proxy_ctor: RefCell<Option<JsObject>>,
    /// SPA history snapshot (ADR-0088): the URL `location`
    /// names, the current entry's serialized state JSON
    /// (`None` = `null`), the entry count, and the cursor.
    /// Updated synchronously by push/replace so page script
    /// reads its own mutation, and wholesale by the host
    /// (`set_history_snapshot`) after navigation/traversal
    /// or a refused commit. The host's NavHistory is the
    /// authority; this is only the page-visible mirror.
    pub(crate) history_url: RefCell<Option<String>>,
    pub(crate) history_state: RefCell<Option<String>>,
    pub(crate) history_length: Cell<usize>,
    pub(crate) history_cursor: Cell<usize>,
    /// Queued push/replace requests awaiting host
    /// re-validation + commit, in call order. Capped;
    /// drained by the host after every dispatch/eval
    /// commit point.
    pub(crate) pending_history: RefCell<Vec<crate::HistoryPushRequest>>,
    /// `window.addEventListener` registrations
    /// (registration id, event type, callback); only
    /// `popstate` and `hashchange` are dispatched
    /// (ADR-0088/0091). Counted in `listener_count`
    /// under the same cap, deduplicated by callback
    /// identity per event type (PR #127).
    pub(crate) window_listeners: RefCell<Vec<(u64, String, JsObject)>>,
    /// `window.onpopstate` handler slot.
    pub(crate) window_onpopstate: RefCell<Option<JsObject>>,
    /// `window.onhashchange` handler slot (ADR-0091).
    pub(crate) window_onhashchange: RefCell<Option<JsObject>>,
    /// Remaining history mutations honoured inside the
    /// current history-event dispatch (`None` outside
    /// one). Shared across the `popstate` and
    /// `hashchange` handlers of one traversal
    /// (ADR-0091): one mutation total, so the two
    /// handlers cannot chain entries unboundedly.
    pub(crate) history_event_budget: Cell<Option<usize>>,
    /// Queued page-initiated traversal direction
    /// (`history.back()` / `forward()`, ADR-0091):
    /// a single pending slot, direction only — no URL
    /// or state. Repeats while one is pending are
    /// no-ops. The host drains it after the commit
    /// and the shell policy-gates the actual target;
    /// JS never moves the cursor synchronously.
    pub(crate) pending_page_request: RefCell<Option<crate::PendingPageRequest>>,
    /// Intrinsic `JSON` object + `stringify`/`parse`,
    /// captured before page script can overwrite the
    /// global (the `proxy_ctor` pattern).
    pub(crate) json_object: RefCell<Option<JsObject>>,
    pub(crate) json_stringify: RefCell<Option<JsObject>>,
    pub(crate) json_parse: RefCell<Option<JsObject>>,
}

impl HostBridge {
    /// Returns the active document, or `None` when no `eval_script` is
    /// currently running (host called outside an eval).
    pub(crate) fn active_doc(&self) -> Option<*mut Document> {
        let ptr = self.doc.get();
        if ptr.is_null() {
            None
        } else {
            Some(ptr)
        }
    }
}

/// RAII guard: restores the bridge's previous document pointer when
/// it drops, so the pointer is unconditionally restored when
/// `eval_script` exits — on success, on error, or on panic
/// unwinding. Restoring the previous pointer (instead of always
/// clearing to null) keeps nested binds re-entrancy-safe: an inner
/// `invoke_listeners`/`eval_inline_handler` guard dropping cannot
/// cut the outer eval's document pointer (Gemini pre-push P2,
/// PR #70).
pub(crate) struct DocBindingGuard<'a> {
    bridge: &'a HostBridge,
    prev: *mut Document,
}

impl<'a> DocBindingGuard<'a> {
    /// Binds `doc` as the bridge's active document and returns the
    /// guard that restores the previous pointer on drop. Setting
    /// the pointer and constructing the guard happen together here,
    /// so there is no window in which the pointer is non-null but
    /// unguarded (RAII audit, PR #70): every non-null `doc.set` in
    /// the crate goes through this constructor.
    pub(crate) fn bind(bridge: &'a HostBridge, doc: *mut Document) -> Self {
        let prev = bridge.doc.replace(doc);
        Self { bridge, prev }
    }
}

impl Drop for DocBindingGuard<'_> {
    fn drop(&mut self) {
        self.bridge.doc.set(self.prev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge() -> HostBridge {
        HostBridge {
            doc: Cell::new(std::ptr::null_mut()),
            mutated: Cell::new(false),
            listeners: RefCell::new(HashMap::new()),
            property_handlers: RefCell::new(HashMap::new()),
            next_listener_id: Cell::new(0),
            listener_count: Cell::new(0),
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
        }
    }

    #[test]
    fn doc_binding_guard_nested_bind_restores_outer_pointer() {
        let bridge = bridge();
        let mut outer_doc = Document::new("about:blank");
        let mut inner_doc = Document::new("about:blank");
        let outer_ptr = &mut outer_doc as *mut Document;
        let inner_ptr = &mut inner_doc as *mut Document;
        assert!(bridge.active_doc().is_none());
        let _outer = DocBindingGuard::bind(&bridge, outer_ptr);
        assert_eq!(bridge.active_doc(), Some(outer_ptr));
        {
            let _inner = DocBindingGuard::bind(&bridge, inner_ptr);
            assert_eq!(bridge.active_doc(), Some(inner_ptr));
        }
        // Inner drop must restore the outer pointer, not null.
        assert_eq!(bridge.active_doc(), Some(outer_ptr));
        drop(_outer);
        assert!(bridge.active_doc().is_none());
    }
}
