# ADR-0008: Connected-Tree getElementById, querySelector, and Dynamic CSS Class Toggling

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 09:15 WIB)
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 18 / PR (per-task commit `Task 18: ...`, not yet pushed)

## Context

Task 17 added dynamic DOM creation/removal, but documented a quirk: `Document::get_element_by_id` scanned the whole arena (`self.nodes`), so a node removed with `remove()` was still found. That is wrong for web behaviour — a detached node must not be queryable — and it could let an agent act on a node the user no longer sees. Task 18 also needed a simple `querySelector` and dynamic class helpers so page JS can hide/show elements through the existing `<style>` cascade and taint filter.

## Decision

- `get_element_by_id` now does a depth-first traversal from `doc.root` only (shared private `find_connected` pre-order helper). Detached/removed nodes are never returned. The old arena-wide scan is gone.
- New `Document::query_selector` on the connected tree, document order: `#id`, `.class` (any whitespace-separated token), tag (case-insensitive). Empty or unsupported complex selectors return `None` cleanly.
- New `Document::add_class` / `remove_class` / `toggle_class` (toggle returns true when the class is now present). No-ops on non-elements, out-of-range ids, and empty/whitespace-containing names; `add_class` never duplicates a token; `remove_class` drops the `class` attribute when no tokens remain.
- JS bindings in `js_runtime`: `document.querySelector(selector)` (handle or `null`), element `addClass` / `removeClass` / `toggleClass` (boolean return), all setting `dom_mutated = true`.

## Consequences

Good: queries now match what the user actually sees (connected tree only), closing the Task 17 quirk; class toggling flows through the Task 16 stylesheet cascade and taint filter, so hiding via `.hidden { display: none; }` removes the node from the SemanticSnapshot.
Test impact: 4 new tests (1 Tier 1 dom_css, 2 Tier 1 js_runtime, 1 Tier 3 two-process), workspace 52 -> 56, 0 warnings. One routine fix inside the attempt: a test redeclared `let el` in the same persistent Boa context (`SyntaxError: invalid scope analysis`); fixed by reusing the bound variable.
Security/isolation: redteam 8/8, PolicyEngine/NonceFramer/TaintFilterConfig/DomEpoch untouched, js_runtime only in tab_renderer, ai_bridge dev-only in tab_renderer, no blanket `#[allow]`.

## Alternatives considered

- Keep the arena scan and filter detached nodes at call sites: rejected — every caller would need the same check, and a missed caller reopens the quirk.
- Full CSS selector engine: rejected — out of scope; simple `#id` / `.class` / tag covers the task, complex selectors return `None` cleanly.

## References

- `~/workspace/ai-browser-task18/TASK18-RESULT.md`, `~/workspace/ai-browser-task18/TASK.md`
- Gemini Task 17 review + Task 18 assignment, 2026-12-11 09:08 WIB (Neon, then Auto)
