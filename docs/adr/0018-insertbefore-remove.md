# ADR-0018: DOM Mutation Ergonomics — `element.insertBefore(newNode, referenceNode)` & `element.remove()`

- Status: Accepted (Gemini approved 2026-12-11 11:40 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 27, then Auto), Muse (implementation)
- Task: 28 — DOM Mutation Ergonomics. Baseline 106 + 3 new = 109 workspace tests, 0 warnings.

## Context

Tasks 17 and 19 gave `appendChild` / `removeChild` and event listeners, and Task 27 gave traversal. Reordering a list or inserting a node at a precise position still needed `insertBefore`, and removing a node still required going through its parent (`parent.removeChild(node)`). `element.remove()` — remove yourself — is the ergonomic counterpart that delegation and list code reach for first.

## Decision

- **`remove_node(&mut self, id: DomNodeId) -> bool`** (`dom_css`): signature changed from `()` to `bool` (Task 28). Detaches `id` from its parent's children list and sets `id.parent` to `None`; returns `true` only when `id` was valid and previously had a parent, `false` for out-of-range ids, already detached nodes, and the root (which has no parent) — all safe no-ops, never a panic. The parent index is now range-checked before the children `retain`, so a corrupted parent link can never panic either. The `AgentNodeId` is still never reused. Existing callers ignore the return value except where Task 28 needs it, so no call-site changes were required beyond the binding.
- **`insert_before(&mut self, parent, new_child, ref_child: Option<DomNodeId>) -> bool`** (`dom_css`, new): inserts `new_child` into parent's children just before `ref_child` (or at the end when `ref_child` is `None`). Guards, in brief order: parent and new_child must be valid arena indices; new_child must not be the root; parent must not be a text node; cycle guard rejects (false) when `new_child == parent` or new_child is an ancestor of parent (parent chain walked capped at `nodes.len()`, same pattern as `closest`/`is_connected`, so a corrupted parent cycle can never loop forever); when `ref_child` is `Some(rc)`, rc must currently be a direct child of parent or the call returns false without mutating; when `new_child == rc`, a safe no-op returning true without removing new_child; when new_child already has a parent (including the same parent at another position), it is detached first and then inserted — a move, not a copy — and the reference index is computed after the detach, so a move within the same parent cannot shift the target. On success, `new_child.parent` is set to `Some(parent)`.
- **JS bindings** (`js_runtime`, in `build_element_object`):
  - `insertBefore(newNode, referenceNode)`: extracts the `DomNodeId` from newNode with the same handle-extraction mechanism as `appendChild` (`child_node_id`, reading `__dom_node_id`); referenceNode may be null or undefined (`is_null_or_undefined()`, Boa 0.20) or missing (→ `None`, append at end) or an element handle (`Some(ref_id)`); an invalid non-handle argument, no active document, an out-of-range child id, or an `insert_before` failure (cycle / referenceNode not a child of parent) returns `null` without mutating the DOM and without panicking; on success, marks the DOM dirty like `appendChild` and returns the handle for new_child.
  - `remove()`: now uses the `bool` from `remove_node` plus an `is_connected` gate — the DOM is marked dirty only when a connected node was actually detached, so `tab_renderer` raises `DomEpoch` for visible changes only. Removing an already-detached element (or the root) is a safe no-op that returns `undefined` and leaves the epoch alone. (Previously the binding marked dirty unconditionally whenever a document was active.)
- The doc comment on `build_element_object` now lists `insertBefore` / `remove` alongside the Task 25 scoped queries, Task 26 `matches` / `closest`, and Task 27 traversal accessors.

## Tests

- Tier 1 `element_insert_before_and_remove_update_child_order`: DOM `<div id="list"><span id="a">A</span><span id="c">C</span></div>`; `list.insertBefore(b, c)` → a, b, c; `list.insertBefore(d, null)` → a, b, c, d; move existing d before a via `list.insertBefore(d, a)` → d, a, b, c (moved, not duplicated, length still 4); `b.remove()` → d, a, c and `b.parentElement === null`. Order asserted JS-side via the live `children` accessor (Task 27) and Rust-side via `doc.get(list).children == [d, a, c]`.
- Tier 1 `element_insert_before_and_remove_handle_invalid_and_cycle_guards`: `child.insertBefore(list, null)` (ancestor) and `list.insertBefore(list, null)` (self) return null; `list.insertBefore(fresh, unrelated)` (reference not a child of #list) returns null; `list.insertBefore(123, null)` returns null without error; #list still has exactly [child], #other still [unrelated], fresh stays detached; `fresh.remove()` on the already-detached element is a safe no-op. Tree intactness also asserted Rust-side.
- Tier 3 `element_insert_before_and_remove_update_dom_in_real_renderer`: real renderer; a "click" listener on #act creates `<p id="fresh">FreshItem</p>`, inserts it into #board before #tail via `board.insertBefore(fresh, tail)`, then removes #old via `old.remove()`; asserts the snapshot contains "FreshItem" and "TailItem" and no longer contains "OldItem", /page2 load count 0, clean exit 0. The two mutations in one dispatch commit as a single `relayout_and_commit()` epoch advance in `tab_renderer` (verified in `bins/tab_renderer/src/main.rs`).

## Consequences

- The `remove()` dirty-marking gate uses `is_connected(id) && remove_node(id)` — a node detached inside a detached subtree reports `true` from `remove_node` (it had a parent) but is not connected, so it correctly leaves the epoch alone; the brief's "only when a connected node was actually detached" is implemented literally.
- `insertBefore` moves are moves, not copies: detaching first and computing the reference index after the detach keeps same-parent moves exact (no off-by-one).
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 28 brief: `~/workspace/ai-browser-task28/TASK.md`
- Task 28 result: `~/workspace/ai-browser-task28/TASK28-RESULT.md`
- Task 27 (traversal accessors, live getters): ADR-0017
- Task 17 (appendChild/removeChild): ADR-0007
- Task 19 (addEventListener, dirty tracking): ADR-0009
