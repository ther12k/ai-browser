# ADR-0020: DOM Attribute & Identity Ergonomics — `element.hasAttribute(name)`, `element.removeAttribute(name)`, `element.tagName`

- Status: Accepted (Gemini approved 2026-12-11 12:02 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 29, then Auto), Muse (implementation)
- Task: 30 — DOM Attribute & Identity Ergonomics. Baseline 112 + 3 new = 115 workspace tests, 0 warnings.

## Context

Tasks 25–29 gave the DOM query, delegation, traversal, mutation, and cloning primitives, and `getAttribute`/`setAttribute` already existed. Scripts still could not ask the two most basic questions about an element — "what kind of element is this?" and "does it have this attribute?" — nor remove an attribute in the standard way. `hasAttribute`, `removeAttribute`, and `tagName` complete the in-page JS ergonomics for inspecting and mutating element attributes (including `data-*` and `class`), with the same precise dirty/epoch tracking the Task 28 `remove()` binding established.

## Decision

- **`has_attribute(&self, id: DomNodeId, name: &str) -> bool`** (`dom_css`, new, after `set_attribute`): true only when `id` is a valid arena index, the node is an element, and its attribute map contains `name`. Uses the same exact-key `HashMap` matching as `get_attribute` (`attrs.contains_key(name)`); false for out-of-range ids, non-elements, or an empty name. Unlike the pre-existing `get_attribute`/`set_attribute`, which index `self.nodes[id.0]` directly, the three new helpers all range-check `id.0 >= self.nodes.len()` first, as the brief requires — the pre-existing helpers were left untouched.
- **`remove_attribute(&mut self, id: DomNodeId, name: &str) -> bool`** (`dom_css`, new): removes the attribute with the same exact-key matching; returns `true` only if the attribute actually existed and was removed (`attrs.remove(name).is_some()`); `false` for out-of-range ids, non-elements, an empty name, or a missing attribute — never a panic.
- **`tag_name(&self, id: DomNodeId) -> Option<String>`** (`dom_css`, new): the stored tag in ASCII uppercase (`tag.to_ascii_uppercase()`, e.g. "DIV", "BUTTON", "SPAN") for a valid element node; `None` for out-of-range ids and non-elements.
- **JS bindings** (`js_runtime`, in `build_element_object`):
  - `hasAttribute(name)`: `arg_string_strict` (non-string or missing argument → `false` without panic and without `ToString` coercion); an empty string argument is also `false`. Works on connected and detached elements, consistent with `getAttribute`; no active document is `false`.
  - `removeAttribute(name)`: `arg_string_strict` (non-string, missing, or empty argument → safe no-op, returns `undefined`). Returns `undefined`. Marks the DOM dirty only when `is_connected(id) && remove_attribute(id, name)` is true — the Task 28 `remove()` pattern, implemented the same way (connectedness read first, then the removal, then `bridge.mutated.set(true)` only if both hold). Removing a non-existent attribute or removing an attribute on a detached element therefore never raises `DomEpoch`.
  - `tagName`: live read-only accessor (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`, Task 22/27 pattern) returning the ASCII-uppercase tag-name string, or `null` if there is no active document or the node is not an element. The getter is built before the `ObjectInitializer` borrows `context` mutably, alongside the four Task 27 traversal getters — it needs `context.realm()` to build a `JsFunction` from its native closure, same constraint as `defaultPrevented` (Task 22).
- The doc comment on `build_element_object` now lists `hasAttribute`, `removeAttribute`, and `tagName` alongside the Task 25 scoped queries, Task 26 `matches` / `closest`, Task 27 traversal accessors, and Tasks 28–29 `insertBefore` / `remove` / `cloneNode` / `replaceChild`.

## Tests

- Tier 1 `element_has_remove_attribute_and_tag_name_work_accurately`: DOM `<div id="wrap"><button id="btn" data-role="primary">Click</button></div>`; `wrap.tagName === 'DIV'`, `btn.tagName === 'BUTTON'`; `btn.hasAttribute('data-role') === true`, `btn.hasAttribute('data-missing') === false`; `btn.removeAttribute('data-role')` → `hasAttribute('data-role') === false`, `getAttribute('data-role') === null`, `dom_mutated == true`; `btn2.removeAttribute('data-missing')` in a separate eval → `dom_mutated == false`. Rust-side proof: `doc.get_attribute(btn, "data-role") == None` after the removal.
- Tier 1 `element_attribute_helpers_handle_invalid_args_and_detached_nodes`: `btn.hasAttribute(123) === false`, `btn.hasAttribute() === false`, `btn.removeAttribute(123)` and `btn.removeAttribute()` run safely as no-ops without error and `data-role` survives them; detached `document.createElement('section')` ghost with `data-temp="1"` verifies `ghost.tagName === 'SECTION'` and `ghost.hasAttribute('data-temp') === true`, then the removal in its own eval → `hasAttribute('data-temp') === false` and `dom_mutated == false`. The separate eval is deliberate: `setAttribute` marks the DOM dirty unconditionally (pre-existing binding behaviour, out of scope to change), so a single-eval flow would read `true` from the `setAttribute` alone; the ghost is stashed on `globalThis.__ghost` (Task 29 pattern) and the removal runs in a second eval (`ghost2`, renamed because top-level `let` bindings persist across `eval_script` calls). No implementation behaviour was changed to fit the test.
- Tier 3 `element_remove_attribute_updates_dom_in_real_renderer`: real renderer; a "click" listener on #btn checks `this.tagName === 'BUTTON'` and `this.hasAttribute('data-state')`, calls `this.removeAttribute('data-state')`, verifies `!this.hasAttribute('data-state')`, then sets #status text to "Cleared"; asserts the snapshot contains "Cleared" and no longer contains "Pending", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Attribute removal is now epoch-precise: only a real removal on a connected element raises `DomEpoch` (the same rule as Task 28's `remove()`), so a no-op removal or a removal on a detached element never triggers a relayout.
- `hasAttribute`/`tagName` work on detached elements (like `getAttribute`), so scripts can inspect a template or clone before inserting it — consistent with the Task 29 clone workflow.
- The pre-existing `setAttribute` dirty-marking asymmetry is now on record: it marks dirty unconditionally, unlike `removeAttribute`/`remove()` which gate on connectedness + actual change. Changing it is out of scope for this task; a future task may align it if Gemini wants the same precision there.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 30 brief: `~/workspace/ai-browser-task30/TASK.md`
- Task 30 result: `~/workspace/ai-browser-task30/TASK30-RESULT.md`
- Task 28 (remove() dirty-marking pattern): ADR-0018
- Task 29 (clone workflow, globalThis stash + renamed bindings across evals): ADR-0019
- Task 27 (live read-only accessors, Task 22 pattern): ADR-0017
