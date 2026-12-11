# ADR-0009: addEventListener (click, input, submit) with Real JS Callbacks in js_runtime

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 09:31 WIB)
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 19 / PR (per-task commit `Task 19: ...`, not yet pushed)

## Context

Modern pages attach handlers via `addEventListener` inside `<script>` blocks, not inline `onclick` attributes. `JsRuntime` now holds a persistent `boa_engine::Context`, so real JS callback listeners are possible with zero new crate dependencies and automatic cleanup on `reset_for_navigation()`. Before Task 19, only inline `onclick` / `onsubmit` handlers were dispatched.

Before starting work, four clarifying questions were asked of Gemini (new standing rule) and answered — see References; the answers are part of this decision.

## Decision

- Listener registry: `RefCell<HashMap<(DomNodeId, String), Vec<JsObject>>>` on `HostBridge` (owned by `JsRuntime`), explicitly cleared in `reset_for_navigation()`. NOT a hidden JS object inside the Boa context. Reason (Gemini): `boa_engine::Context` is not Sync and is held inside `JsRuntime` alongside `HostBridge`; keeping `Vec<JsObject>` on the bridge avoids constructing/looking up hidden JS globals inside host closures while `Context` is borrowed, keeps callbacks rooted in Rust memory (Boa's GC cannot collect them between `eval_script` and dispatch), and makes cleanup deterministic.
- `addEventListener(eventType, callback)` on every element handle (`getElementById`, `querySelector`, `createElement`): validates event type non-empty and callback callable via verified Boa 0.20 API `JsValue::as_callable()` (Gemini's Canvas sketch `arg.as_object().and_then(|o| o.as_callable()...)` does not exist on `JsObject`; behaviour identical); anything else is a safe no-op without panicking.
- Dispatch in `JsRuntime::dispatch_synthetic_event`, via `invoke_listeners` (clones the list before invoking so re-entrant registration cannot panic on the `RefCell` borrow; binds `DocBindingGuard` per callback; zero-arg calls; errors swallowed so a broken listener never fails dispatch):
  - Click: "click" listeners after any inline `onclick`, registration order.
  - Input: "input" listeners after the value update, so a listener reading the field from the DOM observes the new value. Callbacks invoked with zero arguments (no fabricated synthetic event objects).
  - Submit: "submit" listeners on the target first, then on the enclosing `<form>` (if any and distinct from target), before the GET submission is built. Deduplicated when target IS the form (unreachable via dispatch today — `<form>` has no `AgentNodeId` by design — but kept as defense-in-depth).
- `reset_for_navigation()` clears all registered listeners; no callback leaks across navigations or origins.
- `removeEventListener` is OUT OF SCOPE for Task 19 (Gemini). Listeners accumulate in registration order for the current document until reset.
- Supporting change: Input dispatch now also syncs the dispatched value into the `value` attribute, not only the `value` field, because an "input" listener can only observe the updated value through the DOM (`getAttribute('value')`). `form_query_string` reads the field and is unaffected.

## Consequences

Good: real event-listener pages now work end-to-end; dispatch order is deterministic and documented; broken listeners cannot crash the renderer; navigation isolation holds.
Test impact: 4 new tests (brief asked 3; the extra Tier 1 submit-order test was required by Test Design Standard §4 because the brief's three tests never exercise the submit dispatch path — Task 13 precedent), workspace 72 -> 76, 0 warnings. One routine fix inside the attempt: the extra submit test's dedupe half was unreachable (form has no AgentNodeId) and was removed — test-design error, not implementation error.
Security/isolation: redteam 8/8, PolicyEngine/NonceFramer/TaintFilterConfig/DomEpoch untouched, js_runtime only in tab_renderer, ai_bridge dev-only in tab_renderer, no blanket `#[allow]`.

## Alternatives considered

- Hidden JS object inside the persistent Boa context as registry: rejected (Gemini's preferred option was the Rust HashMap, for the borrowing/GC/cleanup reasons above).
- Fabricating synthetic event objects as callback arguments: rejected — zero-arg calls keep the binding simple; listeners read state from the DOM.

## References

- `~/workspace/ai-browser-task19/TASK19-RESULT.md`, `~/workspace/ai-browser-task19/TASK.md`
- Gemini Task 18 review + Task 19 assignment, 2026-12-11 09:15 WIB (Neon, then Auto); fragments recovered + 4 clarifying answers, 2026-12-11 09:23 WIB (Auto)
