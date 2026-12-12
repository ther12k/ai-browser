# ADR-0030: Modern Container Mutation Ergonomics — `element.append(node)` & `element.replaceChildren(node?)`

- Status: Accepted (Gemini approved 2026-12-11 ~14:35 WIB, Neon, second-account thread, on a fresh re-post after the first review attempt failed twice with error replies at ~14:30 WIB)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 40, then Auto), Muse (implementation)
- Task: 40 — Modern Container Mutation Ergonomics. Baseline 147 + 3 new = 150 workspace tests, 0 warnings.

## Context

Parent/child mutation (Task 39: `prepend`, `replaceWith`) still left two gaps in modern container ergonomics: appending a child at the very end (`append`) and atomically replacing all of a container's children — or emptying it — with one call (`replaceChildren`). Both needed the Task 28/29/39 guard discipline (cycle guard, valid index, move semantics, validate-before-mutate) plus connectedness-aware dirty tracking. `replaceChildren` is the first helper that mutates the child list directly instead of delegating to `insert_before`, so its detach/attach order and no-op cases needed explicit design.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`):
  - `append_child_node(&mut self, parent: DomNodeId, new_child: DomNodeId) -> bool` (after `prepend_child`) — returns `false` without mutating when `parent` is out of range or a text node. Reads the current last child; when it is `Some(new_child)` it is a safe no-op returning `false`. This check runs BEFORE delegating, because `insert_before`'s before-itself path would return `true` after detaching and reinserting the node — mirroring Task 39's first-child check in `prepend_child`. Otherwise delegates to `self.insert_before(parent, new_child, None)` (append at the end).
  - `replace_children(&mut self, parent: DomNodeId, new_child: Option<DomNodeId>) -> bool` (after `replace_with_node`), plus a private `detach_all_children` helper — returns `false` without mutating when `parent` is out of range or a text node. With `None`: emptying an already-empty parent is a safe no-op returning `false`; otherwise every current child is detached (each child's `parent` set to `None`, each child range-checked first) and the child list is cleared, returning `true`. With `Some(nc)`: everything is validated BEFORE mutating anything — `nc` in arena range, not `self.root`, not `parent`, and not an ancestor of `parent` (cycle guard, parent chain walked capped at the arena size, as in `insert_before`); a failed check returns `false` without mutation. When `nc` is already the only child (`children.as_slice() == [nc]`) it is a safe no-op returning `false`. Otherwise `nc` is detached from its old parent first via `remove_node(nc)`, the parent's remaining children are detached, and `nc` is attached as the parent's only child (`parent.children.push(nc)`, `nc.parent = Some(parent)`), returning `true`. The `[nc]` no-op check runs before the detach steps, so detaching the parent's children cannot remove `nc` itself.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `replaceWith`):
  - `element.append(node)` — extracts `DomNodeId` via `child_node_id`; missing/non-handle argument or no active document returns `undefined` as a safe no-op. Calls `doc.append_child_node(id, new_id)` and marks the DOM dirty only when `appended && doc.is_connected(id)` (the parent stays connected after insertion, so checking after the call is correct here).
  - `element.replaceChildren(node)` — optional first argument via `args.get_or_undefined(0)`: `is_undefined()` (called with no argument) means `new_child = None`; otherwise `child_node_id` extracts the handle, and a non-handle value (null, a number, a string) is a safe no-op returning `undefined` without mutating the DOM. Calls `doc.replace_children(id, new_child)` and marks the DOM dirty only when `mutated && doc.is_connected(id)` (the parent stays connected after replacement, so checking after the call is correct here — unlike `replaceWith`, where the target itself becomes detached).
  - Doc comment on `build_element_object` updated (Task 40).

## Tests

- Tier 1 `element_append_and_replace_children_update_dom_order`: `[a, b]` → append c → `[a, b, c]` → append a (move) → `[b, c, a]` → `replaceChildren(solo)` → `[solo]`, a/b/c all `parentElement === null`, `dom_mutated == true`; separate evals: `list2.append(solo2)` + `list2.replaceChildren(solo2)` are no-ops, `dom_mutated == false`; `list3.replaceChildren()` empties (`childElementCount === 0`, `dom_mutated == true`); `list4.replaceChildren()` on the empty container is a no-op, `dom_mutated == false`.
- Tier 1 `element_append_and_replace_children_enforce_guards_and_detached_noop`: `append(123)`, `append(list)`, `a.append(list)`, `replaceChildren(null)`, `replaceChildren(123)`, `a.replaceChildren(list)` all safe no-ops; detached ghost: `append` succeeds inside the detached subtree and `replaceChildren()` empties it, both `dom_mutated == false`; verified the Task 39 way (attach ghost to the connected list, assert `children` is `[]`).
- Tier 3 `element_append_and_replace_children_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 4716); snapshot contains "FreshOne" and "FreshTwo", no longer "OldOne"/"OldTwo"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now append a child and atomically replace or clear a container's children, with the Task 28/29/39 guard and dirty-marking contract, including the validate-before-mutate and detach-order rules for `replace_children`.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings.
- Review: approved on a fresh re-post (~14:35 WIB) after the first review attempt failed twice with Gemini Neon error replies (~14:30 WIB) — the same recovery that worked for Task 39.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 40 brief: `~/workspace/ai-browser-task40/TASK.md`
- Task 40 result: `~/workspace/ai-browser-task40/TASK40-RESULT.md`
- Task 28 (insertBefore/remove, guards + move semantics): ADR-0018
- Task 29 (replaceChild, delegation pattern): ADR-0019
- Task 39 (prepend/replaceWith, no-op-before-delegation pattern): ADR-0029
