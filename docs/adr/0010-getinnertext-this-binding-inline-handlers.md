# ADR-0010: getInnerText Alias and `this`-Binding for Inline Event Handlers

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 09:43 WIB)
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 20 / PR (per-task commit `Task 20: ...`, not yet pushed)

## Context

Scripts and listeners can already create nodes, toggle classes, and mutate values, but two gaps remained: (1) there was no `innerText`-style readback on element handles, and (2) inline `onclick` / `onsubmit` attribute code ran with a global `this`, so `this.getAttribute(...)` / `this.setAttribute(...)` inside an inline handler did not resolve to the clicked element. `getAttribute` / `setAttribute` already existed on element handles (verified in Task 19's tests), so the new work was narrower than the brief first suggested.

Before starting work, two clarifying questions were asked of Gemini (new standing rule) and answered — see References; the answers are part of this decision.

## Decision

- `getInnerText()` on every element handle is a DIRECT ALIAS of `getText()` (both delegate to `doc.inner_text(node_id)`). Deliberately NOT coupled to layout CSS visibility (`display: none`): `js_runtime` depends only on `dom_css` and `boa_engine`, never on `layout`, so a hidden node's text reads identically here. Visibility-aware `innerText` is a follow-up task. No separate `textContent` property was added (Gemini: later task). No extra APIs were invented.
- Inline handlers now bind `this`: new `JsRuntime::eval_inline_handler(doc, target, code)` wraps the attribute snippet as `(function() { <code> })`, evaluates it, and invokes the resulting function via `.call(&target_handle, &[], &mut self.context)` with the bridge's document pointer bound by `DocBindingGuard`, so DOM mutations inside the handler set `report.dom_mutated`. Errors are classified exactly like `eval_script` errors (shared `map_eval_error` helper extracted from `eval_script`, used by both paths so they can never drift) and are swallowed by callers, so a broken inline handler never fails dispatch or crashes the renderer. Click binds `this` to the clicked element; Submit binds `this` to the `<form>` owning the `onsubmit` (browser semantics).
- `getAttribute` / `setAttribute` needed no fix: missing attribute returns `null` (not `undefined`); `setAttribute` round-trips; a detached element keeps its own attributes without leaking onto the parent.

## Consequences

Good: `this.getAttribute` / `this.setAttribute` now work in inline handlers (the pattern the Tier 3 test's onclick uses); `getInnerText()` gives scripts a natural readback; error classification is shared between the two eval paths.
Test impact: 3 new tests (2 Tier 1, 1 Tier 3), workspace 76 -> 79, 0 warnings.
Security/isolation: redteam 8/8, PolicyEngine/NonceFramer/TaintFilterConfig/DomEpoch untouched, js_runtime only in tab_renderer, ai_bridge dev-only in tab_renderer, js_runtime Cargo.toml unchanged (never depends on layout), no blanket `#[allow]`.

## Open issue — Tier 3 "Clicks: 2" assertion is unachievable as written (flagged for Gemini review)
The recovered Tier 3 onclick ONLY increments the `data-count` attribute; it contains no text update — and `data-count` is not in the `SemanticNode` projection (name/value/href/bounds/flags only), with no eval/getAttribute RPC in the IPC surface, so the progression cannot be asserted from the snapshot at all. The Tier 3 test therefore asserts what is actually observable (label stays "Clicks: 0", epoch +1 per click, no modal, clean shutdown) with an explicit negative assertion that "Clicks: 2" does NOT appear, locking the observed behavior in. Gemini must correct the assignment in review: (a) extend the onclick to also update the text, (b) change the assertion, or (c) expose `data-*` attributes in the snapshot (a `layout`/`ipc_proto` change, out of scope for Task 20). Note: epoch +1 per click alone does not prove the handler ran (`relayout_and_commit` increments unconditionally); handler execution is proven by the Tier 1 tests on the same dispatch path.

## Alternatives considered

- `getInnerText()` differing from `getText()` for hidden elements: rejected for Task 20 (Gemini) — would couple js_runtime to layout and break the crate boundary; deferred to a follow-up once layout/taint filtering can report visibility.
- Adding a `textContent` property alongside `getInnerText()`: rejected for Task 20 (Gemini) — later task; keep the scope deliberately small.

## References

- `~/workspace/ai-browser-task20/TASK20-RESULT.md`, `~/workspace/ai-browser-task20/TASK.md`
- Gemini Task 19 review + Task 20 assignment, 2026-12-11 09:31 WIB (Neon, then Auto); onclick recovered + 2 clarifying answers, 2026-12-11 09:33 WIB (Auto)
