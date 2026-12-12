# ADR-0035: Sibling & Child Node Accessors — `element.firstChild`, `element.lastChild`, `element.nextSibling`, `element.previousSibling`

- Status: Accepted (Muse self-review 2026-12-11 ~15:11 WIB, per Rizky's self-do rule for small tasks — no Gemini review; verified 167/167, 0 warnings)
- Date: 2026-12-11
- Deciders: Muse (implementation + self-review, per Rizky's decision 2026-12-11 ~14:59 WIB: "Kerjakan sendiri, Gemini hanya untuk yang besar")
- Task: 45 — Sibling & Child Node Accessors. Baseline 164 + 3 new = 167 workspace tests, 0 warnings.

## Context

The traversal family (Tasks 27 and 31) only exposed element children and element siblings: `parentElement`, `children`, `nextElementSibling`, `previousElementSibling`, `firstElementChild`, `lastElementChild`. Real DOM scripts also need the node-level walk — `firstChild`, `lastChild`, `nextSibling`, `previousSibling` — which includes text nodes. Text nodes are real arena nodes in this codebase (`NodeKind::Text(String)`), so the node-level walk is reachable without a new node type.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`):
  - `next_sibling(&self, id: DomNodeId) -> Option<DomNodeId>` and `previous_sibling(&self, id: DomNodeId) -> Option<DomNodeId>` (after `previous_element_sibling`) — mirror the Task 27 element-sibling helpers exactly, MINUS the `NodeKind::Element` filter: they iterate the parent's RAW `children` list, so the returned sibling may be a text node. Guards: `!is_connected(id)` → `None` (also covers out-of-range); receiver not an element node → `None`; no parent / parent out-of-range → `None`; no next/previous raw child → `None`. Out-of-range children in a corrupted list are skipped, never returned.
  - `first_child(&self, id: DomNodeId) -> Option<DomNodeId>` and `last_child(&self, id: DomNodeId) -> Option<DomNodeId>` (after `last_element_child`) — mirror the Task 31 boundary helpers exactly, MINUS the element filter: first/last in-range raw child. Guards: `!is_connected(id)` → `None`; receiver not an element node → `None`; no raw children → `None`.
  - All four helpers are read-only; no mutation. Only the receiver is required to be an element — a text node is reachable as a returned sibling/child, never as a receiver.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`):
  - Four live read-only accessors (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`), all four getters built before the `ObjectInitializer` borrows `context` mutably (Task 27/30/31/34 pattern), registered right after `lastElementChild`. Each calls the matching dom helper and returns a `build_element_object` handle for the returned node id, or `null` when the helper returns `None` / no active document. Read-only: never mark the DOM dirty.
  - `build_element_object` for text-node ids was verified BEFORE writing the bindings by reading the whole function: every getter goes through a dom helper that range-checks and no-ops for non-elements (`tag_name` → `None`, `get_attribute`/`set_attribute` match on `NodeKind::Element`, `inner_text` handles the `NodeKind::Text` arm, `focus_element`/`blur_element` require element kind, classList helpers check element kind). No getter or method indexes the arena unsafely for an in-range text id, and no `unwrap`/`expect` on node kind exists in the binding code. No new text-node handle type was needed.
  - Doc comment on `build_element_object` updated (Task 45).

## Tests

- Tier 1 `element_first_child_last_child_next_sibling_previous_sibling_include_text_nodes`: `wrap.firstChild/lastChild.nodeType === 3`, `a.previousSibling/nextSibling === 3`, `b.previousSibling/nextSibling === 3`, `a.firstChild === 3`, `box.firstChild` nodeType 1 + `nodeName === 'SPAN'`, `s1.nextSibling` nodeType 1 + `'SPAN'`, `s1.previousSibling === null`, `s2.nextSibling === null`, `dom_mutated == false`. Only `nodeType` is asserted on text nodes; `nodeName` only on element children.
- Tier 1 `element_sibling_and_child_accessors_ignore_detached_nodes`: detached ghost (with a real child `<span>`) → all four accessors `null`, clean — the Task 27 contract (a detached subtree never leaks its tree relations, even though the child really exists in the arena); empty connected element → `firstChild`/`lastChild` `null`.
- Tier 3 `element_first_child_and_sibling_accessors_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs`; snapshot contains "First:3:Last:3:Next:3", no longer "Idle"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now walk the full child list, including text nodes, with the same detached-reads-empty contract as the element-only traversal. Two deviations from real DOM are recorded, not hidden: `nodeName` of a text node is `""` (not `"#text"`, because `tag_name` returns `None` for non-elements), and `parse_simple_html` drops whitespace-only chunks — it never creates whitespace text nodes (verified from code: a text chunk is appended only when `!text_chunk.trim().is_empty()`, and appended trimmed).
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings. One process note (not a code fix): two parallel `muse.edit` calls to `crates/dom_css/src/lib.rs` raced — the tool reported one as applied and one as failed, but the file state showed the opposite. The missing pair was re-added with a single sequential edit and verified by `grep`. Lesson recorded in AGENTS.md: never issue parallel edits to the same file; edit one file sequentially.
- Review: none from Gemini — Task 45 is the third task closed under Rizky's self-do rule (2026-12-11 ~14:59 WIB). Verification is the test suite itself (167/167, 0 warnings), the redteam byte-identical check, and the hard invariants; the PR + Dot review (score ≥90, max 3 loops) remains the merge gate.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 45 brief: `~/workspace/ai-browser-task45/TASK.md`
- Task 45 result: `~/workspace/ai-browser-task45/TASK45-RESULT.md`
- Task 27 (element traversal, is_connected contract): ADR-0017
- Task 31 (first/lastElementChild, boundary helpers): ADR-0021
- Task 42 (live read-only accessors, nodeType/nodeName): ADR-0032
