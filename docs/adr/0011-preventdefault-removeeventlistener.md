# ADR-0011: event.preventDefault() & removeEventListener in js_runtime

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 09:54 WIB, old thread, Neon then Auto; first reply was a refusal, Redo > Try again produced the verdict)
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 21 / PR (per-task commit `Task 21: ...`, not yet pushed)

## Context

Listeners added in Task 19 could observe events but not cancel their default actions: a click on `<a href>` always navigated, a submit always built the GET query. There was also no way to unregister a listener (Task 19 explicitly deferred `removeEventListener`). The Task 20 Tier 3 test also still carried the temporary negative assertion from the "Clicks: 2" mismatch; Gemini's review decision (Option (a)) folded its fix into this task.

Before starting, one clarifying question was asked of Gemini (new standing rule) and answered — see References; the answer is part of this decision.

## Decision

- Lightweight event object: `HostBridge.default_prevented: Cell<bool>`, reset to `false` at the start of each `dispatch_synthetic_event` call so a `preventDefault()` from an earlier dispatch can never leak into the next one. `build_event_object` builds a fresh object per callback invocation with a `type` string ("click", "input", or "submit") and a `preventDefault()` host function that sets the flag; `invoke_listeners` passes it as argument 0 to each `addEventListener` callback. Existing zero-argument callbacks stay 100% compatible (JS ignores extra arguments). Inline onclick/onsubmit handlers do NOT receive an event object (brief scope is `addEventListener` callbacks only; inline handlers keep the Task 20 `this`-binding and no event argument).
- Dispatch suppression: in `dispatch_synthetic_event`, the Click arm clears `report.requested_navigation` (recorded from the `<a href>` before the listeners run) when `default_prevented` is true; the Submit arm skips building the GET query and leaves `requested_navigation = None` when the flag is true. The renderer consumes `report.requested_navigation` to navigate, so suppressing it in dispatch is enough for the real renderer.
- `removeEventListener(eventType, callback)` on every element handle: validates like `addEventListener` (empty type or non-callable second argument is a safe no-op, never a panic, nothing removed), then removes every matching listener for (node_id, eventType) by JS object identity using `JsObject::equals` — verified against the Boa 0.20 source (`src/object/jsobject.rs:684`, `Gc::ptr_eq`, GC-pointer identity), so the same function object registered earlier is found while a fresh `function(){}` is not. There is no `PartialEq` impl for `JsObject` — `equals` is the correct API.
- Task 20 Tier 3 fix (Option (a)): the onclick now appends `this.setText('Clicks: ' + c);` and the test asserts the snapshot contains "Clicks: 2" after two clicks (and no longer contains "Clicks: 0"), replacing the temporary negative assertion; the mismatch-flag doc comment is replaced by a short Option (a) resolution note.

## Consequences

Good: scripts can now cancel link navigation and form submission, and unregister listeners — the event model is complete for click/input/submit. The Task 20 Tier 3 test now asserts the real end-to-end path (`this.getAttribute` / `this.setAttribute` / `setText`).
Test impact: 3 new tests (2 Tier 1, 1 Tier 3), workspace 79 -> 82, 0 warnings. The Tier 1 prevent_default test also proves the flag resets per dispatch (a control click without any listener still navigates).
Security/isolation: redteam 8/8, PolicyEngine/NonceFramer/TaintFilterConfig/DomEpoch untouched, js_runtime only in tab_renderer, ai_bridge dev-only in tab_renderer, js_runtime Cargo.toml unchanged (never depends on layout), no blanket `#[allow]`.

## Alternatives considered

- Passing the event object to inline onclick/onsubmit handlers as well: out of scope for Task 21 (brief scope is `addEventListener` callbacks only); inline handlers keep `this`-binding only.
- A richer event object (target, currentTarget, bubbling): not requested; the lightweight object (type + preventDefault) is the brief's scope. A follow-up can extend it if Gemini assigns one.

## References

- `~/workspace/ai-browser-task21/TASK21-RESULT.md`, `~/workspace/ai-browser-task21/TASK.md`
- Gemini Task 20 review + Task 21 assignment, 2026-12-11 09:43 WIB (Neon, then Auto); clarifying Q&A, 2026-12-11 09:45 WIB (Auto) — click listener both calls preventDefault() AND mutates DOM, asserting requested_navigation == None AND dom_mutated == true
