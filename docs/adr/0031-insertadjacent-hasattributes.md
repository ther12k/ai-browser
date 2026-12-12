# ADR-0031: Adjacent Element Insertion & Attribute Presence — `element.insertAdjacentElement(position, element)` & `element.hasAttributes()`

- Status: Accepted (Gemini approved 2026-12-11 ~14:45 WIB, Neon, second-account thread, on a fresh re-post after the first review attempt failed twice with error replies at ~14:40–14:41 WIB)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 41, then Auto), Muse (implementation)
- Task: 41 — Adjacent Element Insertion & Attribute Presence. Baseline 151 + 3 new = 154 workspace tests, 0 warnings.

## Context

Tasks 38–40 built four separate insertion helpers (`before`/`after`, `prepend`, `append`) plus `replaceWith`/`replaceChildren`, but scripts still had no single standard DOM entry point for adjacent insertion, and no way to ask whether an element has any attributes at all. The standard API is `element.insertAdjacentElement(position, element)` with the four positions `beforebegin` / `afterbegin` / `beforeend` / `afterend`, plus `element.hasAttributes()` for attribute presence. Both needed strict argument validation and connectedness-aware dirty tracking, reusing the guards already proven in Tasks 38–40 rather than re-implementing them.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`):
  - `insert_adjacent_element(&mut self, target: DomNodeId, position: &str, new_node: DomNodeId) -> bool` (after `insert_after_sibling`, before `prepend_child`) — matches `position` case-insensitively via `position.to_ascii_lowercase().as_str()`: `beforebegin` delegates to `self.insert_before_sibling(target, new_node)`, `afterbegin` to `self.prepend_child(target, new_node)`, `beforeend` to `self.append_child_node(target, new_node)`, `afterend` to `self.insert_after_sibling(target, new_node)`. All the Tasks 38–40 guards (valid index, parent range, self no-op, cycle guard, move semantics) therefore apply automatically. Any other position (including an empty string) returns `false` without mutation and without panic — no `insert_before` call is reached.
  - `has_attributes(&self, id: DomNodeId) -> bool` (after `attribute_names`) — returns `true` only when `id` is valid in the arena, is an element node, and `attrs` is not empty (`!attrs.is_empty()`); `false` for out-of-range ids and non-elements.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `replaceChildren` / `getAttributeNames`):
  - `element.insertAdjacentElement(position, element)` — position via `arg_string_strict(args, 0)`; a non-string, missing, or empty position returns `null` without mutating and without panicking. Element extracted from `args.get_or_undefined(1)` via `child_node_id`; a missing or non-handle element returns `null` without mutating. Calls `doc.insert_adjacent_element(id, &pos, child_id)`: on `false` or no active document returns `null`; on `true` marks the DOM dirty only when the move affects the live tree (target or incoming node connected before the move, per the PR #43 pattern) and returns a **new element handle via `build_element_object(ctx, bridge, child_id)` for the inserted element — the first binding in the loop to return a handle on success instead of `undefined`**. Checking `is_connected(id)` after the call is correct for all four positions: for `beforebegin`/`afterend` `id` stays where it was, and for `afterbegin`/`beforeend` `id` is the parent, so it stays connected whenever it was connected — unlike `replaceWith`, where the target itself becomes detached.
  - `element.hasAttributes()` — returns a JS boolean from `doc.has_attributes(id)` (or `false` with no active document). Works on connected and detached elements, consistent with `hasAttribute` / `getAttributeNames` (no `is_connected` gate). Read-only: never marks the DOM dirty.
  - Doc comment on `build_element_object` updated (Task 41).

## Tests

- Tier 1 `element_insert_adjacent_element_and_has_attributes_work_accurately`: `box.hasAttributes() === true`; a plain created `<span>` has `hasAttributes() === false`, and `true` after `plain.setAttribute('data-k', '1')`; four insertions on `#box` with mixed-case positions (`'AFTERBEGIN'`, `'AfterEnd'`) each return the inserted element's handle; `wrap.children` is `[pre, box, post]`, `box.children` is `[first, mid, last]`, `dom_mutated == true`.
- Tier 1 `element_insert_adjacent_element_enforces_guards_and_detached_behavior`: invalid position, non-string position, non-handle element, self-insertion, and ancestor-insertion all return `null`, tree intact, `dom_mutated == false`; detached ghost: `beforebegin` returns `null` (no parent), `beforeend` returns a non-null handle (succeeds inside the detached subtree), both `dom_mutated == false`; verified the Task 39/40 way (attach ghost to the connected wrap, assert `children.length === 1`).
- Tier 3 `element_insert_adjacent_element_updates_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 4861); snapshot contains "BeforeItem", "CoreItem", and "InsideItem"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now insert adjacent to any element through one standard API with the full Tasks 38–40 guard contract, and can test attribute presence without reading attribute names. The return-a-handle pattern (new for this loop) lets scripts chain on the inserted element directly.
- One routine fix, test-only: the detached-ghost eval redeclared top-level `const extra2`, already declared in the guard eval — top-level `let`/`const` bindings persist across evals in the shared Boa global lexical environment (Tasks 29–40 pitfall). Renamed to `extra3`; implementation untouched.
- Review: approved on a fresh re-post (~14:45 WIB) after the first review attempt failed twice with Gemini Neon error replies (~14:40–14:41 WIB) — the same recovery that worked for Tasks 39 and 40.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 41 brief: `~/workspace/ai-browser-task41/TASK.md`
- Task 41 result: `~/workspace/ai-browser-task41/TASK41-RESULT.md`
- Task 38 (before/after sibling insertion): ADR-0028
- Task 39 (prepend/replaceWith): ADR-0029
- Task 40 (append/replaceChildren): ADR-0030
