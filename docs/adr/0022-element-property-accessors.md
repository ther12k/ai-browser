# ADR-0022: Standard Element Property Accessors — `element.id`, `element.className`, `element.textContent`

- Status: Accepted (Gemini approved 2026-12-11 12:37 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 32, then Auto), Muse (implementation)
- Task: 32 — Standard Element Property Accessors. Baseline 120 (main after PR #8 merge) + 3 new = 123 workspace tests, 0 warnings.

## Context

Tasks 25–31 built query, traversal, mutation, cloning, attribute, and containment helpers, but the standard live read/write properties were missing: scripts could read an element's identity and class only through `getAttribute` / `setAttribute`, and could read or replace an element's text only through `getText` / `setText`. The idiomatic DOM properties `id`, `className`, and `textContent` — live, read/write, and usable from any element handle — were the gap. Like the Task 30 attribute helpers, they must respect the connectedness contract: mutations on detached elements work but must never raise `DomEpoch`.

## Decision

- **JS bindings only** (`crates/js_runtime/src/lib.rs`, `build_element_object`): no new `dom_css` helpers were needed — the accessors reuse the existing `get_attribute` / `set_attribute` / `set_text_content` / `inner_text`, with the range-check done in the binding.
- **Three live read/write accessors**, registered with `init.accessor(js_string!(...), Some(getter), Some(setter), Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE)` (without READONLY, Task 32 pattern). Getters and setters are built before the `ObjectInitializer` borrows `context` mutably — they need `context.realm()` to build a `JsFunction` from their native closure, same constraint as `defaultPrevented` (Task 22) and the Task 27/30/31 getters.
  - `element.id`: getter returns the `"id"` attribute as a JS string, or `""` (empty string per the DOM spec) if the attribute is missing, the id is out-of-range, or there is no active document. Setter uses `arg_string_strict` (non-string argument → safe no-op, no `ToString` coercion, no panic); if valid and the id is in arena range, it compares with the previous `"id"` value and, only if different, saves via `set_attribute(id, "id", val)` and marks the DOM dirty only if `doc.is_connected(id)` is true. A same-value write is a no-op and never marks dirty.
  - `element.className`: same rules as `id`, over the `"class"` attribute.
  - `element.textContent`: getter returns the element text via `doc.inner_text(id)` (the same `dom_css` text-reading helper as `getText`), or `""` if out-of-range or no active document. Setter uses `arg_string_strict`; if valid and in range, it compares the current `inner_text(id)` with the new value and, only if changed, updates via `set_text_content(id, val)` and marks dirty only if connected.
- **Range-check first**: every access range-checks `id.0 >= doc.nodes.len()` before calling `get_attribute` / `set_attribute` / `set_text_content` / `inner_text`, because those helpers index `nodes` directly (Task 30 noted the same for the attribute helpers) — a panic is impossible even for a stale handle.
- **Detached elements**: getters and setters work on detached elements, consistent with `getAttribute` / `setAttribute` / `getText` / `setText`; only the dirty marking is gated on connectedness (`dom_mutated == false` for detached mutations, does not raise `DomEpoch`).
- The doc comment on `build_element_object` now lists `id`, `className`, and `textContent` alongside the Task 25 scoped queries, Task 26 `matches` / `closest`, Task 27 traversal accessors, Task 28 `insertBefore` / `remove`, Task 29 `cloneNode` / `replaceChild`, Task 30 `hasAttribute` / `removeAttribute` / `tagName`, and Task 31 `contains` / `firstElementChild` / `lastElementChild`.

## Tests

- Tier 1 `element_id_classname_and_textcontent_read_and_write_live`: DOM `<div id="box" class="card"><p id="msg">Initial</p></div>`; `box.id === 'box'`, `box.className === 'card'`, `msg.className === ''` (missing → empty string), `msg.textContent === 'Initial'`; writes `box.id = 'panel'`, `box.className = 'card active'`, `msg.textContent = 'Updated'`; re-reads via properties and `getAttribute` (`id` 'panel', `class` 'card active', `textContent` 'Updated'); `document.getElementById('panel')` resolves (and returns the renamed box, verified via its `className`), `document.getElementById('box')` is now `null`, and `dom_mutated == true`; in a separate eval, setting the same values (`box2.id = 'panel'`, `box2.className = 'card active'`, `msg2.textContent = 'Updated'`, with `box2` re-fetched by the new id) does not mark `dom_mutated` (`dom_mutated == false`).
- Tier 1 `element_property_accessors_handle_invalid_and_detached_mutations`: `box.id = 123`, `box.className = null`, `msg.textContent = 456` run safely as no-ops (old values intact, `dom_mutated == false`, no error); detached `document.createElement('div')` ghost with `ghost.id = 'ghost'`, `ghost.className = 'hidden'`, `ghost.textContent = 'Shadow'` (split across two evals, see below) verifies the re-reads match and `dom_mutated == false`.
- Tier 3 `element_property_accessors_update_dom_in_real_renderer`: real renderer; a click listener on #run reads `card.className === 'idle'` and `label.id === 'label'`, then sets `card.className = 'done'` and `label.textContent = 'After'`; asserts the snapshot contains "After" and no longer contains "Before", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- The standard property surface is now live and read/write: `id` and `className` round-trip through the attribute store (so `getAttribute` and the property always agree), and `textContent` round-trips through the same text helper as `getText` / `setText`.
- One routine test-only fix: the first run of Tier 1 test 2 failed because `document.createElement` marks `bridge.mutated.set(true)` unconditionally (same family as `setAttribute`, recorded in the Task 30 judgement call), so creating the ghost in the same eval reads `true` from the creation alone. The test was split following the approved Task 30 pattern (eval 2 creates the ghost and stashes it on `globalThis.__ghost`, Task 29 pattern; eval 3 performs only the property writes). No implementation behaviour was changed to fit the test. Changing `createElement`'s unconditional dirty marking is out of scope (and would change the meaning of creating a node) — it is now the third recorded instance of this asymmetry (`setAttribute` in ADR-0020, `createElement` here).
- Review path: the first review attempt (12:28–12:34 WIB) failed twice — Gemini Neon returned error replies with no verdict; a cloud-browser retry stopped on the wrong Google account (zulraisa /u/0, thread does not load there); the retry on the device browser (Andromax Prime /u/1) succeeded on the next Redo > Try again, approved 12:37 WIB.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 32 brief: `~/workspace/ai-browser-task32/TASK.md`
- Task 32 result: `~/workspace/ai-browser-task32/TASK32-RESULT.md`
- Task 30 (attribute helpers, `setAttribute` dirty asymmetry, eval-split pattern): ADR-0020
- Task 27 (traversal accessors, `is_connected` gate): ADR-0017
