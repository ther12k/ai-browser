# ADR-0037: `nodeValue` Accessor (read/write text-node value, `null` for elements)

- Status: Accepted (Muse self-review 2026-12-11 ~15:19 WIB, per Rizky's self-do rule for small tasks — no Gemini review; verified 173/173, 0 warnings)
- Date: 2026-12-11
- Deciders: Muse (implementation + self-review, per Rizky's decision 2026-12-11 ~14:59 WIB: "Kerjakan sendiri, Gemini hanya untuk yang besar")
- Task: 47 — `nodeValue` accessor. Baseline 170 + 3 new = 173 workspace tests, 0 warnings.

## Context

After Tasks 42 (`isConnected`, `nodeType`, `nodeName`) and 45 (`firstChild`, `lastChild`, `nextSibling`, `previousSibling`), scripts could reach a text node and read its type and name — but could not read or change its text directly. `nodeValue` completes the node identity/value family: standard DOM semantics are a string for text nodes and `null` for elements/documents, with setting on a non-text node a no-op.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `set_node_value`):
  - `text_node_value(&self, id: DomNodeId) -> Option<String>` — `Some(text.clone())` when the id is in arena range and the node is `NodeKind::Text(text)`; `None` for out-of-range ids and non-text nodes. Read-only, never panics.
  - `set_text_node_value(&mut self, id: DomNodeId, text: &str) -> bool` — `true` only when the node is a text node AND its text actually changed (compared with the previous value); `false` without mutation for out-of-range ids, non-text nodes, or a same-value write. No `is_connected` gate (consistent with the Task 37/44 mutation helpers): mutation works on detached nodes too; the JS binding decides separately whether that dirties the DOM.
  - Deliberate naming: these are NOT Task 33's form-control `node_value` (which reads the separate `DomNode.value: Option<String>` field). Task 33's helper was neither reused nor modified; the new helpers read/write `NodeKind::Text(String)` only, and the doc comment says so explicitly.
- **JS binding** (`crates/js_runtime/src/lib.rs`, `build_element_object`, after `checked`):
  - `nodeValue` is a live **read/write** accessor (getter + setter built before `ObjectInitializer` borrows `context` mutably, Task 27/30/34 pattern) — following the Task 33 `value`/`checked` pattern, NOT the Task 42 read-only pattern. Registration uses `Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE` with both getter and setter.
  - Getter returns a JS string from `doc.text_node_value(id)`, or `null` when the helper returns `None` / no active document. It never marks the DOM dirty.
  - Setter uses `arg_string_strict` (non-string / missing → safe no-op without mutation, no `ToString` coercion); calls `doc.set_text_node_value(id, &val)`; marks the DOM dirty only when `changed && doc.is_connected(id)`; returns `undefined`. Setting on an element/document is a safe no-op (helper returns `false`).
  - Doc comment on `build_element_object` updated (Task 47).

## Tests

- Tier 1 `node_value_reads_and_writes_text_nodes_only`: `wrap.firstChild.nodeValue === 'Hello'` (text node via the Task 45 accessor), elements read `null`, write `'Hi'` → `textContent === 'Hi A'`, same-value write is a no-op, element set is a safe no-op (`null` stays, no dirty). `textContent` forms verified from `collect_text` (single-space join) before writing assertions.
- Tier 1 `node_value_ignores_non_string_and_detached_nodes`: `= 123` and `= null` are safe no-ops (`arg_string_strict` returns `None` for both, verified in code); detached-ghost write sticks (`'Boo'`, `dom_mutated == false`) and is proven by attaching to `#wrap` → `textContent === 'Hello A Boo'` (Task 39/40 pattern).
- Tier 3 `node_value_updates_text_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 5721, file 5876 lines); the click listener creates the text node itself via `createTextNode('Old')` — `#target`'s firstChild is the `<p>` element, not a text node — appends it, sets `fresh.nodeValue = 'Fresh'`; snapshot contains `"Value:Fresh"`, `"Fresh"`, `"CoreItem Fresh"`, no `"Idle"`; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now read and rewrite text-node content directly, including on detached nodes (mutation works detached; dirtiness only counts once connected). This is the last accessor of the node identity/value family started in Task 42.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings. Edits were sequential, one file at a time, with `grep` verification after each; the Tier 3 test was appended, not edit-matched (Task 42 pitfall avoided by construction; test appears exactly once, `grep -c` = 1).
- Review: none from Gemini — Task 47 is the fifth task closed under Rizky's self-do rule (2026-12-11 ~14:59 WIB). Verification is the test suite itself (173/173, 0 warnings), the redteam byte-identical check, and the hard invariants; the PR + Dot review (score ≥90, max 3 loops) remains the merge gate.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical (sha256 `e042d7a48bbbdbf2f609df1f2104cfe91c4835b7be8c3ed4837d170829793272`); `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.
- Main's independent verification (2026-12-11 ~15:19 WIB): result file read whole; workspace log grep shows per-suite `5 + 8 + 4 + 5 + 72 + 6 + 3 + 41 = 144` passed, 0 failed; 0 `warning` matches in all five logs; all three new tests present and `ok` in the package logs; helpers/binding/Tier 3 confirmed by `grep` at their stated locations.

## References

- Task 47 brief: `~/workspace/ai-browser-task47/TASK.md`
- Task 47 result: `~/workspace/ai-browser-task47/TASK47-RESULT.md`
- Task 33 (value/checked accessors, form-control node_value): ADR-0023
- Task 42 (isConnected/nodeType/nodeName): ADR-0032
- Task 45 (firstChild/lastChild/nextSibling/previousSibling, text-node handles): ADR-0035
- Task 46 (createTextNode): ADR-0036
