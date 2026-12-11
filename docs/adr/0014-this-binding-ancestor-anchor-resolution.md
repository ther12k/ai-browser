# ADR-0014: `this`-Binding in `addEventListener` Callbacks + Ancestor `<a href>` Link Resolution on Child Click

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 10:45 WIB, new thread, Neon then Auto; first reply, no refusal)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 23, then Auto; Neon decision on the Tier 3 blocker), Muse (implementation)
- Task: 24 — `this`-Binding in `addEventListener` Callbacks + Ancestor `<a href>` Link Resolution on Child Click. Baseline 88 + 3 new = 91 workspace tests, 0 warnings.

## Context

Tasks 22–23 built the synthetic event object and click bubbling, but two DOM behaviours were still missing: `addEventListener` callbacks received `undefined` as `this` (unlike browsers, where `this` is the `currentTarget`), and clicking a descendant inside a link (e.g. `<span>` inside `<a href>`) did not navigate, because `requested_navigation` was resolved only from the directly clicked node's `href` — without even a tag check.

## Decision

- `invoke_listeners` builds the `currentTarget` element handle once and passes it as the `this` receiver to `callback.call(...)` instead of `JsValue::undefined()`. Regular `function(e)` callbacks observe `this === currentTarget`; arrow functions lexically ignore `this`, standard JS behaviour.
- `build_event_object` takes pre-built `target_handle` / `current_target_handle` parameters instead of `DomNodeId`s, and `invoke_listeners` passes the SAME `current_target_handle` object both as the event's `currentTarget` property and as the callback's `this` receiver — so `this === e.currentTarget` inside a listener. `build_event_object` has exactly one caller (`invoke_listeners`), so the signature change is contained. Handles are still built before the `ObjectInitializer` borrows `context` mutably (same borrow order as the Task 22 `defaultPrevented` getter). `JsObject: Clone` verified against Boa 0.20 source (`Gc` pointer clone).
- The Click arm computes the bubble path FIRST (moved before the inline `onclick`, so the snapshot is fixed before any handler runs — Task 23 computed it after the `onclick`), then resolves `requested_navigation` by walking the path and picking the nearest `<a>` with an `href`. The tag must be `a`; previously any element with an `href` attribute would navigate. A `preventDefault()` from a listener on the child, the `<a>`, or any ancestor still clears the navigation via the existing shared-flag check.
- Submit keeps its target-then-form path with `this` bound to `currentTarget` at each step; Input passes `this` = the input node (no bubbling). Inline `onclick`/`onsubmit` unchanged (they already bound `this` to the target handle in `eval_inline_handler`). No capture phase, no `useCapture`, no bubbling for input events.

## Blocker and resolution (policy gate vs. Tier 3 test)

The Tier 3 test as originally specified (click a `<span>` inside an anchor via the gated element-id path) could not run: `PolicyEngine::evaluate_action` HardDenies any Click whose target node is not interactive (`NonActionableTarget`) — the span's semantic role is `Text`, so `dispatch_gated_action` returns `Err(DispatchError::Denied)` and the `PerformAction` IPC message is never sent. The human-click path cannot substitute: `hit_test_point` only returns items with `blocks_pointer_events == true`, and the span's is `false`, so a click at the span's coordinates hit-tests to the anchor — that test would pass with or without Task 24 (vacuous).

The task was blocked and escalated to Gemini rather than weakening `PolicyEngine`, adding a test-only ungated send path in `ai_bridge`, or silently substituting the markup. Gemini decided (Neon, 2026-12-11 10:42 WIB): **Option (a) Button-in-Anchor for Tier 3** — replace the span with `<button id="btn" style="display:block; width:120px; height:40px">Go</button>` inside the anchor and rename the test to `click_on_nested_button_inside_anchor_navigates_in_real_renderer`. The button is interactive, so the click reaches `tab_renderer` with `#btn` as the dispatch target, proving ancestor `<a href>` resolution end-to-end; the span-in-anchor case is already proven at Tier 1. Gemini also offered a future task on clickable children of interactive ancestors — not taken, not part of Task 24.

## Tests

- Tier 1 `add_event_listener_binds_this_to_current_target_during_bubbling`: `function(e)` listeners on #child and #parent verify `this.getAttribute('id')`, `this === e.currentTarget`, and `e.target`; asserts #log == "child+parent".
- Tier 1 `click_on_child_inside_anchor_navigates_unless_prevented`: click #lbl with no listeners → `requested_navigation == Some("/next")`; then with a `preventDefault` listener on #lbl (second dispatch on the SAME runtime/doc) → `None`. Proves the span-in-anchor case in-process.
- Tier 3 `click_on_nested_button_inside_anchor_navigates_in_real_renderer`: real renderer; click #btn by element id via the gated path; asserts snapshot URL ends in /page2, destination contains "Page Two", /page2 load count is 1, no modal, clean exit 0.

## Consequences

- `addEventListener` callbacks now match browser `this` semantics, and delegated clicks inside links navigate from the nearest ancestor anchor — both are prerequisites for real pages with nested link content.
- The policy gate's `NonActionableTarget` denial for non-interactive click targets is confirmed as a hard boundary: tests must click interactive nodes (or prove the behaviour in-process at Tier 1), not route around the gate.
- Security/isolation unchanged: `redteam_security` 8/8, byte-identical `redteam_security.rs`; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 24 brief: `~/workspace/ai-browser-task24/TASK.md`
- Task 24 result: `~/workspace/ai-browser-task24/TASK24-RESULT.md`
- Task 23 (bubbling, target/currentTarget): ADR-0013
