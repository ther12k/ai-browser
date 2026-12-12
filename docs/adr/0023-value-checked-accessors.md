# ADR-0023: Form Control Property Accessors — `element.value`, `element.checked`

- Status: Accepted (Gemini approved 2026-12-11 12:44 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 33, then Auto), Muse (implementation)
- Task: 33 — Form Control Property Accessors. Baseline 123 + 3 new = 126 workspace tests, 0 warnings.

## Context

Task 32 gave the standard element properties (`id`, `className`, `textContent`), but form controls still had no idiomatic accessors: scripts had to read the `value` / `checked` attributes (which do not track the control's live state) instead of the standard live `value` and `checked` properties. The `dom_css` arena already stored `value` (`Option<String>`) and `checked` (`Option<bool>`) per node, populated from the attributes by `append_element`, but exposed no range-checked accessors for them.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `tag_name`): no `value`/`checked` helpers existed, so all four are new (checked first, per the brief's "or wrap if similar helpers already exist"):
  - `node_value(&self, id) -> Option<&str>` — stored value if id is valid in arena range; `None` if out-of-range or no value yet (`self.nodes.get(id.0)?.value.as_deref()`).
  - `set_node_value(&mut self, id, value: String) -> bool` — updates only if valid and the new value differs; `true` only if it actually changed. An absent value counts as `""` for the comparison, so writing `""` to a valueless node is a no-op and never stores a spurious `Some("")`.
  - `node_checked(&self, id) -> bool` — checked status, or `false` if out-of-range or the node has no checked state.
  - `set_node_checked(&mut self, id, checked: bool) -> bool` — updates only if valid and the status differs; `true` only if it actually changed. An absent state counts as `false` for the comparison.
  - All four range-check through `nodes.get` / `get_mut`, so a stale handle can never panic.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`): two live read/write accessors, following the Task 32 pattern exactly (`Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`, without READONLY; getters and setters built before the `ObjectInitializer` borrows `context` mutably):
  - `element.value`: getter returns the stored value as a JS string, or `""` if not yet set, id out-of-range, or no active document (`doc.node_value(id).unwrap_or("")`). Setter uses `arg_string_strict` (non-string argument → safe no-op, no `ToString` coercion, no panic); if valid, writes through `set_node_value` and marks the DOM dirty only when the helper reports a real change AND `doc.is_connected(id)` is true.
  - `element.checked`: getter returns a JS boolean from `node_checked(id)`, or `false` if id out-of-range or no active document. Setter uses a strict boolean check (`args.get_or_undefined(0).as_boolean()` — `boa_engine::JsArgs` trait, now imported; numbers, strings, `null`, and other non-boolean values → safe no-op without coercion and without panic); if valid, writes through `set_node_checked` and marks the DOM dirty only when the helper reports a real change AND the element is connected.
  - Unlike the Task 32 accessors, no explicit arena range-check is needed in the setters: `node_value` / `set_node_value` / `node_checked` / `set_node_checked` and `is_connected` all range-check internally. This is recorded in the code comment.
  - Getters and setters work on detached elements, consistent with `getAttribute` / `setAttribute` / `getText` / `setText` and the Task 32 accessors; only the dirty marking is gated on connectedness.
- The doc comment on `build_element_object` now lists `value` and `checked` alongside the Task 32 accessors (`id`, `className`, `textContent`) and all earlier bindings.

## Tests

- Tier 1 `element_value_and_checked_read_and_write_live`: DOM `<input id="name" type="text" value="Alice"><input id="agree" type="checkbox">`; `name.value === 'Alice'`, `agree.checked === false`; writes `name.value = 'Bob'`, `agree.checked = true`; re-reads match and `dom_mutated == true`; in a separate eval, setting the same values (`name2.value = 'Bob'`, `agree2.checked = true`, with `name2`/`agree2` re-fetched by id) does not mark `dom_mutated` (`dom_mutated == false`).
- Tier 1 `element_value_and_checked_handle_invalid_and_detached_mutations`: `name.value = 123`, `name.value = null`, `agree.checked = 'yes'`, `agree.checked = 1` run safely as no-ops (old values intact, `dom_mutated == false`, no error); detached `document.createElement('input')` ghost (split across two evals with the `globalThis.__ghost` pattern from Tasks 30/32, so the `createElement` unconditional dirty marking is separated) with `ghost.value = 'Hidden'`, `ghost.checked = true` verifies the re-reads match and `dom_mutated == false`.
- Tier 3 `element_value_and_checked_update_dom_in_real_renderer`: real renderer; a click listener on #apply checks `field.value === 'Draft'` and `flag.checked === false`, then sets `field.value = 'Final'`, `flag.checked = true`, and updates `out.textContent = 'Applied:' + field.value + ':' + flag.checked`; asserts the snapshot contains "Applied:Final:true" and no longer contains "Pending", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Form controls now have live properties: `value` reads the stored value (not the `value` attribute) and `checked` reads the stored state, both with change-detected writes that only raise `DomEpoch` when the value actually changed on a connected node. Writing `""` to a valueless node and `false` to a stateless node are both no-ops, so no spurious state is created.
- No routine fix was needed: all 3 new tests passed on the first run. The Task 30/32 split-eval + `globalThis` pattern was applied pre-emptively in Tier 1 test 2 for the detached ghost.
- Review: approved on the first Neon attempt (12:44 WIB), no Redo needed — unlike Task 32, whose first review attempt failed twice.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 33 brief: `~/workspace/ai-browser-task33/TASK.md`
- Task 33 result: `~/workspace/ai-browser-task33/TASK33-RESULT.md`
- Task 32 (standard property accessors, Task 32 pattern): ADR-0022
- Task 30 (attribute helpers, eval-split pattern): ADR-0020
