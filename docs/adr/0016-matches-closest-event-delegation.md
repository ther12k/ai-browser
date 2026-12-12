# ADR-0016: Event Delegation Helpers — `element.matches(selector)` & `element.closest(selector)`

- Status: Accepted (Gemini approved 2026-12-11 11:23 WIB, Neon, new thread on second account)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 25, then Auto), Muse (implementation)
- Task: 26 — Event Delegation Helpers — `element.matches(selector)` & `element.closest(selector)`. Baseline 100 + 3 new = 103 workspace tests, 0 warnings.

## Context

Tasks 23–25 built bubbling, `target`/`currentTarget`, and subtree queries. Event delegation — one listener on a container that identifies which descendant was clicked — still needed two primitives: `matches()` (does this element match a selector?) and `closest()` (walk up to the nearest matching ancestor, including self). Without them, delegation code in the browser would have to re-implement selector matching in user scripts.

## Decision

- **`matches_selector(&self, id, selector) -> bool`** (`dom_css`): true only for a valid, connected node matching the existing `SimpleSelector` grammar (`#id`, `.class`, tag); `false` for invalid/empty selectors, out-of-range ids, or disconnected nodes. Reuses `parse_simple_selector` / `matches_simple_selector` from Task 25 — grammar not expanded.
- **`closest(&self, id, selector) -> Option<DomNodeId>`** (`dom_css`): walks from `id` itself up its parent chain (`id` → parent → … → root, capped at the arena size) and returns the first node matching the selector, or `None` if nothing matches, `id` is disconnected/out-of-range, or the selector is empty/invalid. The connectedness gate runs first (`is_connected`), so a detached subtree's matching ancestors are never returned. The walk cap mirrors `is_connected` (Task 25) so a corrupted parent cycle can never loop forever.
- **JS bindings** (`js_runtime`, in `build_element_object`, on every element handle): `matches(selector)` and `closest(selector)`, both using `arg_string_strict` (no `ToString` coercion) — non-string or missing arguments return `false` / `null` without panicking; no active document or a detached element returns `false` / `null`; a `closest()` match returns a fresh element handle for the matched `DomNodeId` (built via `build_element_object`, same as `querySelector`).
- The doc comment on `build_element_object` now lists `matches` / `closest` alongside the Task 25 scoped queries.

## Tests

- Tier 1 `element_matches_and_closest_resolve_self_and_ancestors`: DOM `<div id="outer" class="panel"><section id="mid"><button id="btn" class="action">Go</button></section></div>` (markup confirmed by Gemini 10:55 WIB); asserts `btn.matches('.action')`, `btn.matches('#btn')`, `btn.matches('button')` true, `btn.matches('.panel')` false, `btn.closest('.action')` is self, `btn.closest('.panel')` is #outer, `btn.closest('.missing')` null; invalid/non-string inputs return `false`/`null` without error.
- Tier 1 `element_matches_and_closest_return_false_or_null_when_detached`: unattached `<div id="ghost" class="panel">` returns `false` / `null`.
- Tier 3 `event_delegation_with_matches_and_closest_updates_dom_in_real_renderer`: real renderer; a "click" listener on #list checks `e.target.matches('.action')` and `e.target.closest('.container')` is #list, then sets #status to "Delegated"; asserts the snapshot contains "Delegated" and no longer contains "Idle", /page2 load count 0, clean exit 0.

## Consequences

- Delegation is now a one-listener pattern: a container listener can identify the clicked descendant and its container with two calls, which is also how `e.target.closest(...)` is used inside the bubbling dispatch from Task 23.
- The `is_connected` gate first is load-bearing for `closest()`: without it, a detached node's parent chain could return ancestors that no longer exist in the document.
- Security/isolation unchanged: `redteam_security` 8/8, byte-identical `redteam_security.rs`; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 26 brief: `~/workspace/ai-browser-task26/TASK.md`
- Task 26 result: `~/workspace/ai-browser-task26/TASK26-RESULT.md`
- Task 25 (shared `SimpleSelector`, `is_connected`): ADR-0015
- Task 23 (bubbling, `target`/`currentTarget`): ADR-0013
