# ADR-0012: Event Propagation Control (`stopPropagation`, `stopImmediatePropagation`) & live `defaultPrevented`

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 10:26 WIB, new thread, Neon then Auto; first reply, no refusal)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 21, then Auto), Muse (implementation)
- Task: 22 — Event Propagation Control (`stopPropagation`, `stopImmediatePropagation`) & `event.defaultPrevented`. Baseline 82 + 3 new = 85 workspace tests, 0 warnings.

## Context

Task 21 added `event.preventDefault()` and `removeEventListener` with a fresh per-callback event object (`{ type, preventDefault }`) passed as argument 0 to `addEventListener` callbacks. The next step is propagation control: a listener must be able to stop later listeners from running, and to observe whether the default action was prevented — without introducing cross-node bubbling, which the current single-target dispatch model does not have.

## Decision

- Extend the synthetic event object (arg 0 to `addEventListener` callbacks) in `crates/js_runtime/src/lib.rs` with:
  - `defaultPrevented`: a live getter (accessor, no setter, `READONLY | NON_ENUMERABLE | CONFIGURABLE`), reading the bridge flag at access time. A snapshot boolean captured at build time would stay `false` forever; the getter observes `true` in the same callback after `e.preventDefault()`.
  - `stopPropagation()`: sets a `propagation_stopped` flag; remaining listeners on the same target still run.
  - `stopImmediatePropagation()`: sets both `immediate_propagation_stopped` and `propagation_stopped`; `invoke_listeners` breaks immediately, skipping remaining same-target listeners. `preventDefault()` behaviour is independent and preserved.
- `HostBridge` gains two per-dispatch flags (`propagation_stopped`, `immediate_propagation_stopped`) alongside Task 21's `default_prevented`; `dispatch_synthetic_event` resets all three at the start of every dispatch, so no propagation state leaks across dispatches.
- Subsequent-target semantics (Submit arm only): the enclosing `<form>`'s "submit" listeners are skipped when `propagation_stopped` is set — the form is the only subsequent-target path in the current single-target dispatch model. The existing Task 19 target-then-form test guards the no-stop case.
- Same-target semantics only: no cross-node bubbling or capture/bubble tree traversal in Task 22 (explicitly out of scope per Gemini's clarification answer, 2026-12-11 09:58 WIB; deferred to a future task).
- Inline `onclick`/`onsubmit` handlers untouched: Task 20 `this`-binding, no event object.

## Tests

- Tier 1 `stop_immediate_propagation_halts_remaining_listeners_same_target`: listener 1 mutates DOM, calls `e.preventDefault()`, throws unless `e.defaultPrevented === true`, calls `e.stopImmediatePropagation()`; listener 2 does not run; `requested_navigation == None`, `dom_mutated == true`.
- Tier 1 `stop_propagation_and_default_prevented_flag_reset_between_dispatches`: `defaultPrevented` false → true around `preventDefault()`; `stopPropagation()` lets the second same-target listener run (`#log == "One+Two"`); Rust-side flag assertions; a subsequent dispatch on a fresh runtime/doc navigates normally with all three flags `false`.
- Tier 3 `stop_immediate_propagation_prevents_second_listener_and_nav_in_real_renderer`: real renderer, two click listeners; asserts `#msg` is "First" (never "Second"), URL stays on /page1, /page2 load count 0, clean exit 0.

## Consequences

- Event objects are now live views over per-dispatch bridge state, not snapshots — future event properties (e.g. `target`, `currentTarget`) should follow the same getter pattern.
- The Submit-arm guard is the only cross-listener-group propagation path today; if bubbling is added later, the propagation flags already exist and the dispatch loop is the single place to honour them.
- Security/isolation unchanged: `redteam_security` 8/8; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 22 brief (verified verbatim): `~/workspace/ai-browser-task22/task_22_assignment.md`
- Task 22 result: `~/workspace/ai-browser-task22/TASK22-RESULT.md`
- Task 21 (event object, `preventDefault`): ADR-0011
