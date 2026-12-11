# ADR-0013: Click Event Bubbling + `event.target` & `event.currentTarget`

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 10:32 WIB, new thread, Neon then Auto; first reply, no refusal)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 22, then Auto), Muse (implementation)
- Task: 23 — Click Event Bubbling + `event.target` & `event.currentTarget`. Baseline 85 + 3 new = 88 workspace tests, 0 warnings.

## Context

Tasks 21–22 built the synthetic event object (`{ type, preventDefault, defaultPrevented, stopPropagation, stopImmediatePropagation }`) and same-target propagation control, but dispatch only ever invoked the target node's listeners. Real pages rely on bubbling: a listener on an ancestor must see clicks on its descendants, with `target` identifying the original node and `currentTarget` the node currently handling the event. The dispatch model also needed a same-runtime flag-reset proof, which Task 22's reset check had only shown on a fresh runtime/doc (Gemini's non-blocking note on Task 22).

## Decision

- `build_event_object` takes `target: DomNodeId` (originally dispatched node) and `current_target: DomNodeId` (node whose listeners are currently executing) and exposes both as full element handles, built before the `ObjectInitializer` borrows `context` mutably (same borrow order as the Task 22 `defaultPrevented` getter).
- `invoke_listeners` gains an `event_target` parameter: `target` is the node whose listeners run (`currentTarget`), `event_target` is the originally dispatched node (`target`). Identical on the target node, different once a click bubbles.
- Click arm computes the bubble path (target → parent → … → root) from the existing `doc.get(id).parent` links (Tasks 17–18 connected tree; the same walk the Submit arm uses to find the enclosing `<form>`), **before** any listener runs — snapshot semantics, as browsers do: a listener that detaches a node cannot change the path mid-dispatch. The walk is capped at the node count so a corrupted parent cycle can never loop forever.
- The arm invokes each node's "click" listeners in order, breaking the walk when `propagation_stopped` is set after a node finishes: `stopPropagation()` lets remaining listeners on the current node finish, then stops bubbling; `stopImmediatePropagation()` ends the current node's remaining listeners inside `invoke_listeners` and the same flag check stops the walk.
- `preventDefault()` from any listener (target or ancestor) suppresses link navigation via the existing shared-flag check (`default_prevented` → `requested_navigation = None`).
- Submit keeps its target-then-form path with `event.target` = target node and `event.currentTarget` = target or form respectively; Input passes both as the input node (no bubbling for input events). No capture phase, no `useCapture` third argument. Inline `onclick` stays target-only.

## Tests

- Tier 1 `click_bubbles_from_child_to_parent_with_target_and_current_target`: asserts order child-then-parent and `e.target`/`e.currentTarget` ids at each node (`#log == "child+parent"`).
- Tier 1 `click_stop_propagation_halts_ancestor_bubbling_and_resets_on_next_dispatch`: first dispatch on #child asserts the parent did not run; second dispatch on the SAME `JsRuntime` instance (click #sibling) asserts `#log == "sibling+parent"` and the flag is `false` afterwards — the same-runtime reset proof Gemini asked for in its Task 22 note.
- Tier 3 `click_bubbling_reaches_parent_listener_and_can_prevent_default_in_real_renderer`: real renderer; #wrap listener verifies `e.target` id 'lnk' and `e.currentTarget` id 'wrap', calls `e.preventDefault()`, sets #msg "Bubbled"; asserts URL stays on /page1, /page2 load count 0, clean exit 0.

## Consequences

- The event object now carries full target identity, so future phases (capture, `relatedTarget`, delegated handlers) have the plumbing in place; the bubble walk is the single place that honours propagation flags across nodes.
- Snapshot-before-dispatch plus the node-count cap makes the walk safe against listener-driven tree mutation and corrupted parent links without changing behaviour on a well-formed tree.
- Security/isolation unchanged: `redteam_security` 8/8, byte-identical `redteam_security.rs`; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 23 brief: `~/workspace/ai-browser-task23/TASK.md`
- Task 23 result: `~/workspace/ai-browser-task23/TASK23-RESULT.md`
- Task 22 (propagation flags, live `defaultPrevented`): ADR-0012
