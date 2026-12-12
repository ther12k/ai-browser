# ADR-0028: Sibling Insertion Ergonomics — `element.before(node)` & `element.after(node)`

- Status: Accepted (Gemini approved 2026-12-11 ~14:12 WIB, Neon, second-account thread, first attempt, no Redo)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 38, then Auto), Muse (implementation)
- Task: 38 — Sibling Insertion Ergonomics. Baseline 141 + 3 new = 144 workspace tests, 0 warnings.

## Context

DOM mutation ergonomics (Task 28: `insertBefore`, `remove`) required scripts to hold a `parentElement` reference to insert a node next to a target. The modern sibling methods `before` and `after` let a script insert or move an element directly before or after a target without touching the parent, with the same guard discipline as `insertBefore` (cycle guard, valid index, move semantics) and connectedness-aware dirty tracking (a mutation on a detached element must not raise `DomEpoch`).

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `insert_before`):
  - `insert_before_sibling(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool` — returns `false` without mutating when `target` is out of range, `target` has no parent (detached or root), or `new_node == target` (a safe self no-op — unlike `insert_before`, whose before-itself path returns `true`). Otherwise delegates to `self.insert_before(parent, new_node, Some(target))`, so the valid-index, non-root, cycle, and move guards all apply.
  - `insert_after_sibling(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool` — same guards; the parent's range is checked first; the child directly after `target` is looked up (`None` when `target` is the last child, which makes `insert_before` append at the end), then delegates to `self.insert_before(parent, new_node, next_child)`.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `remove`):
  - `element.before(node)` — extracts `DomNodeId` from the first argument via `child_node_id`; a missing/non-handle argument or no active document returns `undefined` as a safe no-op without panicking. On a valid handle it calls `doc.insert_before_sibling(id, new_id)` and marks the DOM dirty only when `inserted && doc.is_connected(id)`. Returns `undefined`.
  - `element.after(node)` — the exact same pattern with `doc.insert_after_sibling(id, new_id)`. Returns `undefined`.
  - Doc comment on `build_element_object` updated (Task 38).

## Tests

- Tier 1 `element_before_and_after_insert_and_move_siblings`: `[mid]` → `[first, mid]` → `[first, mid, last]`; `first.before(last)` moves to `[last, first, mid]`, length still 3, `dom_mutated == true`.
- Tier 1 `element_before_and_after_enforce_guards_and_detached_noop`: `mid.before(123)`, `mid.after(null)`, `mid.before(mid)`, `mid.after(mid)`, `mid.before(list)` (ancestor) all safe no-ops, tree intact, `dom_mutated == false`; detached ghost via split-eval + `globalThis` (`__ghost`/`__extra`), both calls no-ops, no dirty mark.
- Tier 3 `element_before_and_after_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 4433); snapshot contains "BeforeItem", "Anchor", "AfterItem"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now insert or move elements directly beside a target without a parent reference, with the Task 28 guard and dirty-marking contract.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings.
- Review: approved on the first Neon attempt (~14:12 WIB).
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 38 brief: `~/workspace/ai-browser-task38/TASK.md`
- Task 38 result: `~/workspace/ai-browser-task38/TASK38-RESULT.md`
- Task 28 (insertBefore/remove, guards + move semantics): ADR-0018
- Task 29 (replaceChild, delegation pattern): ADR-0019
