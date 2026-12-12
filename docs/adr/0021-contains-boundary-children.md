# ADR-0021: DOM Containment & Boundary Traversal — `element.contains(other)`, `element.firstElementChild`, `element.lastElementChild`

- Status: Accepted (Gemini approved 2026-12-11 12:11 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 30, then Auto), Muse (implementation)
- Task: 31 — DOM Containment & Boundary Traversal. Baseline 115 + 3 new = 118 workspace tests, 0 warnings.

## Context

Task 27 gave traversal (`parentElement`, `children`, `nextElementSibling`, `previousElementSibling`) and Task 26 gave delegation helpers (`matches`, `closest`). Two navigation gaps remained: jumping to the first/last element child without walking the whole `children` list (and without tripping over leading/trailing text nodes), and asking whether one element contains another — the primitive behind event delegation checks and click-outside patterns. Both must respect the Task 27 `is_connected` isolation contract: a detached subtree never exposes tree relations.

## Decision

- **`contains(&self, ancestor: DomNodeId, target: DomNodeId) -> bool`** (`dom_css`, new, after `previous_element_sibling`): true only when ancestor and target are both valid and connected (`is_connected` gate first, so a detached subtree never leaks its tree relations — the Task 27 contract), and target == ancestor or ancestor is on target's parent chain. The parent-chain walk is capped at `self.nodes.len()` iterations and the parent index is range-checked before following it, so a corrupted parent cycle can never loop forever or panic.
- **`first_element_child(&self, id: DomNodeId) -> Option<DomNodeId>`** (`dom_css`, new): first direct child of `id` that is an element node, skipping text nodes at the start. `None` when `id` is out-of-range, detached (`!is_connected`), or has no element child. Child indices are range-checked, so a corrupted children list can never panic.
- **`last_element_child(&self, id: DomNodeId) -> Option<DomNodeId>`** (`dom_css`, new): same, iterating the children list in reverse so text nodes at the end are skipped.
- **JS bindings** (`js_runtime`, in `build_element_object`):
  - `contains(other)`: extracts the `DomNodeId` from `other` with the same `child_node_id` helper as `appendChild` / `insertBefore` (which returns `None` for null, undefined, primitives, and stale/out-of-range ids, so all of those read as `false` without panicking). No active document is `false`. Otherwise returns `doc.contains(id, other_id)`; the `is_connected` gate lives in the DOM helper.
  - `firstElementChild` / `lastElementChild`: live read-only accessors (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`, Task 27 pattern) returning the element handle for the boundary child, or `null` if none / no active document / detached. The getters are built before the `ObjectInitializer` borrows `context` mutably, alongside the Task 27 traversal getters and the Task 30 `tagName` getter — they need `context.realm()` to build a `JsFunction` from their native closure, same constraint as `defaultPrevented` (Task 22).
- The doc comment on `build_element_object` now lists `contains`, `firstElementChild`, and `lastElementChild` alongside the Task 25 scoped queries, Task 26 `matches` / `closest`, Task 27 traversal accessors, Task 28 `insertBefore` / `remove`, Task 29 `cloneNode` / `replaceChild`, and Task 30 `hasAttribute` / `removeAttribute` / `tagName`.

## Tests

- Tier 1 `element_contains_and_boundary_children_resolve_correctly`: DOM `<div id="outer">lead<section id="mid"><button id="btn">Go</button></section><p id="tail">End</p>trail</div><div id="sibling">Other</div>`; `outer.firstElementChild.getAttribute('id') === 'mid'`, `outer.lastElementChild.getAttribute('id') === 'tail'` (the "lead" and "trail" text nodes are skipped); `sibling.firstElementChild === null` and `sibling.lastElementChild === null` (contains only a text node); `outer.contains(outer) === true` (reflexive), `outer.contains(mid) === true`, `outer.contains(btn) === true` (deep descendant), `mid.contains(outer) === false`, `outer.contains(sibling) === false`.
- Tier 1 `element_contains_and_boundary_children_handle_invalid_and_detached`: `outer.contains(null) === false`, `outer.contains(undefined) === false`, `outer.contains(123) === false`, `outer.contains() === false` without error; detached `<div id="ghost">` with appended `<span id="kid">`: `ghost.firstElementChild === null`, `ghost.lastElementChild === null`, `ghost.contains(ghost) === false`, `ghost.contains(kid) === false`, and `outer.contains(ghost) === false` (preserving the Task 27 `is_connected` contract). The second eval re-fetches #outer as `outer2` — top-level `let` bindings persist across `eval_script` calls (Tasks 29–30).
- Tier 3 `element_contains_and_boundary_children_update_dom_in_real_renderer`: real renderer; a "click" listener on #panel checks `this.contains(e.target)` and `this.firstElementChild.getAttribute('id') === 'go'`, then sets `this.lastElementChild` (#status) text to "Contained"; asserts the snapshot contains "Contained" and no longer contains "Idle", /page2 load count 0, no modal, clean exit 0, epoch exactly +1. The click bubbles from #go to #panel (Task 23), so the listener runs with `this` = #panel and `e.target` = #go.

## Consequences

- The Task 27 `is_connected` contract is now confirmed by a third approved-task decision path (Tasks 29, 30, 31): detached subtrees expose no traversal relations — `contains` returns `false` and boundary accessors return `null` for detached nodes, even reflexively (`ghost.contains(ghost) === false`).
- `contains` is reflexive for connected nodes (`outer.contains(outer) === true`), matching the DOM standard, and the parent-chain walk is cycle-safe by construction (arena-size cap + range checks).
- Click-outside and delegation patterns are now expressible in-page: `panel.contains(e.target)` plus `firstElementChild`/`lastElementChild` cover the common cases without a full `children` walk.
- One routine compile fix: the first `cargo check` failed with `E0277` — the `?` operator on `self.nodes[cur.0].parent` inside `contains`, which returns `bool`, not `Option`. Replaced with a `let ... else { return false; }` match — identical behaviour, no test-logic change.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 31 brief: `~/workspace/ai-browser-task31/TASK.md`
- Task 31 result: `~/workspace/ai-browser-task31/TASK31-RESULT.md`
- Task 27 (traversal accessors, `is_connected` gate): ADR-0017
- Task 23 (click bubbling — the Tier 3 listener runs on #panel via bubbling): ADR-0013
- Task 29 (Option (b) decision confirming the Task 27 contract): ADR-0019
