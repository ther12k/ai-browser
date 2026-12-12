# ADR-0027: Attribute Toggle & Inspection — `element.toggleAttribute(name, force?)` & `element.getAttributeNames()`

- Status: Accepted (Gemini approved 2026-12-11 ~14:06 WIB, Neon, second-account thread, on the Redo retry — the first review attempt at 13:18–13:20 WIB returned two error replies with no verdict)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 37, then Auto), Muse (implementation)
- Task: 37 — Attribute Toggle & Inspection. Baseline 138 + 3 new = 141 workspace tests, 0 warnings.

## Context

Attribute ergonomics (Task 30: `hasAttribute`, `removeAttribute`, `tagName`) had no way to flip a boolean/flag attribute (`disabled`, `hidden`, `data-*`) in one call, and no way to inspect which attribute names an element owns. Scripts had to read each name individually. The new APIs needed the same guard discipline as Task 30 (empty name, out-of-range id, non-element) plus deterministic inspection order despite `HashMap` storage, and dirty-marking only on a real change to a connected element.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `remove_attribute`):
  - `toggle_attribute(&mut self, id: DomNodeId, name: &str, force: Option<bool>) -> (bool, bool)` — returns `(present_after, mutated)`. Empty name, out-of-range id, or non-element returns `(false, false)` without mutation or panic. `Some(true)` adds unless present; `Some(false)` removes unless absent; `None` flips presence. Added attributes get value `""`.
  - `attribute_names(&self, id: DomNodeId) -> Vec<String>` — returns the lexicographically sorted attribute names, deterministic despite `HashMap` storage; `[]` for out-of-range or non-element.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `removeAttribute`):
  - `element.toggleAttribute(name, force)` — name via `arg_string_strict`; optional second argument via `args.get_or_undefined(1)` (`undefined` → `None`, otherwise `Some(arg.to_boolean())`). This coercion follows the brief literally and deliberately differs from Task 33's strict `checked` setter. Dirty only when `mutated && doc.is_connected(id)`. Returns `present_after`, or `false` with no active document. Registered with length 1 like `cloneNode`.
  - `element.getAttributeNames()` — returns a JS Array of name strings, or `[]` with no active document / not an element. Works on connected and detached elements, with no `is_connected` gate, consistent with `getAttribute`/`hasAttribute`/`tagName`. Read-only.
  - Doc comment on `build_element_object` updated (Task 37).

## Tests

- Tier 1 `element_toggle_attribute_and_get_attribute_names_work_accurately`: sorted names `['data-open', 'id']`, read does not dirty; toggle removes `data-open`, adds `hidden=""`, names become `['hidden', 'id']`, dirty true; force no-ops via `card2` leave `dom_mutated == false`; `card3.toggleAttribute('hidden', false)` removes it and dirties.
- Tier 1 `element_toggle_attribute_handles_invalid_args_and_detached_nodes`: `123`, `''`, and missing name all return `false` as safe no-ops; detached ghost toggles `disabled` on/off, names `['disabled']`, no dirty marking.
- Tier 3 `element_toggle_attribute_updates_dom_in_real_renderer`: appended at the very end of `process_ipc.rs`; snapshot contains `"Active:true:data-active,id"`, no `"Off"`, /page2 loads 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Scripts can now toggle flag attributes and inspect the attribute-name list deterministically, with the Task 30 guard and dirty-marking contract.
- Two routine fixes, no behaviour change: `JsValue::from(String)` does not exist in Boa 0.20 — fixed following the existing `title` getter pattern (`JsValue::from(JsString::from(n))`); the detached ghost's `getAttributeNames()` returned `['disabled', 'id']` because the creation eval set an `id` attribute — that line was removed from the test eval (implementation untouched).
- Review: approved on the Redo retry (~14:06 WIB) after the first review attempt failed twice with Gemini Neon error replies (13:18–13:20 WIB); the retry ran on the Chrome extension browser after the scheduled-run retry could not reach the old browser task and the cloud browser could not open the thread.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 37 brief: `~/workspace/ai-browser-task37/TASK.md`
- Task 37 result: `~/workspace/ai-browser-task37/TASK37-RESULT.md`
- Task 30 (hasAttribute/removeAttribute/tagName, Task 27 `is_connected` contract): ADR-0020
- Task 33 (strict `checked` setter, deliberate contrast with `to_boolean()` here): ADR-0023
