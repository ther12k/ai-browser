# ADR-0029: Modern Parent/Child Mutation Ergonomics — `element.prepend(node)` & `element.replaceWith(node)`

- Status: Accepted (Gemini approved 2026-12-11 ~14:25 WIB, Neon, second-account thread, on a fresh re-post after the first review attempt failed twice with error replies at ~14:18–14:22 WIB)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 39, then Auto), Muse (implementation)
- Task: 39 — Modern Parent/Child Mutation Ergonomics. Baseline 144 + 3 new = 147 workspace tests, 0 warnings.

## Context

Sibling insertion (Task 38: `before`, `after`) still left two gaps in modern DOM mutation ergonomics: inserting a child at the very front of a parent (`prepend`) and replacing an element in place without holding a `parentElement` reference (`replaceWith`). Both needed the Task 28/29 guard discipline (cycle guard, valid index, move semantics) plus connectedness-aware dirty tracking — with one subtlety for `replaceWith`: after replacement the target element is detached, so connectedness must be captured *before* the replacement call or the epoch would never advance on a real replacement.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`):
  - `prepend_child(&mut self, parent: DomNodeId, new_child: DomNodeId) -> bool` (after `insert_after_sibling`) — returns `false` without mutating when `parent` is out of range or a text node. Reads the current first child; when `first_child == Some(new_child)` it is a safe no-op returning `false`. This check runs BEFORE delegating, because `insert_before`'s before-itself path would return `true` after detaching and reinserting the node. Otherwise delegates to `self.insert_before(parent, new_child, first_child)`, so the valid-index, non-root, cycle, and move guards all apply.
  - `replace_with_node(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool` (after `replace_child`) — returns `false` without mutating when `target` is out of range, `target` has no parent (detached/root), or `new_node == target` (safe self no-op). Otherwise delegates to `self.replace_child(parent, new_node, target)`.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `after`):
  - `element.prepend(node)` — extracts `DomNodeId` via `child_node_id`; missing/non-handle argument or no active document returns `undefined` as a safe no-op. Calls `doc.prepend_child(id, new_id)` and marks the DOM dirty only when `inserted && doc.is_connected(id)` (the parent stays connected after insertion, so checking after the call is correct here).
  - `element.replaceWith(node)` — same argument/no-document pattern, delegating to `doc.replace_with_node(id, new_id)`. **`was_connected` is captured BEFORE the call** (`let was_connected = doc.is_connected(id);`), because after replacement the element is detached — checking afterwards would always be false. The DOM is marked dirty only when `was_connected && replaced`.
  - Doc comment on `build_element_object` updated (Task 39).

## Tests

- Tier 1 `element_prepend_and_replace_with_update_dom_order`: `[b, c]` → prepend a → `[a, b, c]` → prepend c (move) → `[c, a, b]` → `a.replaceWith(x)` → `[c, x, b]`, `a.parentElement === null`, `dom_mutated == true`; separate eval `list2.prepend(c2)` + `x2.replaceWith(x2)` are no-ops, `dom_mutated == false`.
- Tier 1 `element_prepend_and_replace_with_enforce_guards_and_detached_noop`: `prepend(123)`, `prepend(list)`, `b.prepend(list)`, `replaceWith(null)`, `replaceWith(list)` all safe no-ops; detached ghost: `replaceWith` fails (no parent), `prepend` succeeds inside the detached subtree but does not dirty the DOM. The detached prepend is verified separately by attaching ghost to the connected list in a final eval and asserting its children are `[extra]` — Gemini called this a neat approach that does not violate the Task 27 `is_connected` contract.
- Tier 3 `element_prepend_and_replace_with_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 4575); snapshot contains "HeadItem" and "ReplacedItem", no longer "OldItem"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now prepend a child and replace an element in place, with the Task 28/29 guard and dirty-marking contract, including the `was_connected`-before-replacement ordering rule.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings.
- Review: approved on a fresh re-post (~14:25 WIB) after the first review attempt failed twice with Gemini Neon error replies (~14:18–14:22 WIB); the Redo on that error reply was already used up, so the result was re-posted as a new message. A partial "APPROVED" heading and a Task 40 fragment briefly appeared while the first reply was streaming, then vanished — correctly not treated as a verdict; the real Task 40 assignment (append / replaceChildren) arrived with this approval.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 39 brief: `~/workspace/ai-browser-task39/TASK.md`
- Task 39 result: `~/workspace/ai-browser-task39/TASK39-RESULT.md`
- Task 28 (insertBefore/remove, guards + move semantics): ADR-0018
- Task 29 (replaceChild, delegation pattern): ADR-0019
- Task 38 (before/after sibling insertion): ADR-0028
