# ADR-0026: Tag & Class Collection Queries — `getElementsByTagName`, `getElementsByClassName`

- Status: Accepted (Gemini approved 2026-12-11 13:14 WIB, Neon, second-account thread, first attempt)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 36, then Auto), Muse (implementation)
- Task: 36 — Tag & Class Collection Queries. Baseline 132 + 3 new = 135 workspace tests, 0 warnings.

## Context

Scripts could query single elements (`getElementById`, `querySelector`) and snapshot lists (`querySelectorAll`, Task 25), but had no standard collection queries by tag or class — `getElementsByTagName` and `getElementsByClassName` — on the document object or scoped to an element's subtree. The queries needed consistent document order, arena safety bounds against corrupted children lists, and the Task 27 `is_connected` contract (detached subtrees return nothing).

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `query_selector_all_within`):
  - `get_elements_by_tag_name(&self, root: DomNodeId, tag: &str) -> Vec<DomNodeId>` — all descendant element nodes under `root` (not including `root` itself, per the DOM standard) in document order (depth-first pre-order) whose tag name matches `tag` (ASCII case-insensitive via `eq_ignore_ascii_case`; the value `"*"` matches all element nodes, never text nodes). Guards first: empty `tag` → `Vec::new()`; `!is_connected(root)` → `Vec::new()` (out-of-range or detached).
  - `get_elements_by_class_name(&self, root: DomNodeId, class_names: &str) -> Vec<DomNodeId>` — all descendant element nodes under `root` (not including `root`) in document order whose `"class"` attribute contains every token from whitespace-splitting `class_names` (exact, case-sensitive token matching — not substring, so `class="item2"` never matches `"item"`). Guards first: empty/whitespace-only `class_names` → `Vec::new()`; `!is_connected(root)` → `Vec::new()`.
  - **New bounded traversal:** a private `collect_within_bounded` helper (after `collect_within`) was added rather than reusing `collect_within`/`walk_from`, because `walk_from` has no step cap and the brief explicitly requires the `self.nodes.len()` DFS bound so a corrupted children cycle can never infinite-loop. The new helper mirrors `collect_within` exactly (starts from the root's children, so the root itself is never returned; pre-order via a reversed-children stack) with only a pop counter added; a valid tree visits each node at most once, so the cap never truncates a well-formed walk — it only terminates a corrupted cycle.
- **JS bindings** (`crates/js_runtime/src/lib.rs`):
  - `document.getElementsByTagName(tag)` / `document.getElementsByClassName(classNames)` (on `build_document_object`, after `querySelectorAll`): both use `arg_string_strict` (non-string, missing, or empty argument → empty JS Array `[]` without panic, no `ToString` coercion); no active document → empty array; otherwise the matching ids from `doc.root` are returned as a JS Array via `build_js_array` (Task 25). Read-only: never mark the DOM dirty.
  - `element.getElementsByTagName(tag)` / `element.getElementsByClassName(classNames)` (on `build_element_object`, after `querySelectorAll`): subtree-scoped — the element's own id is the root, so the element itself is never included. Same strict-argument, `build_js_array`, and non-dirty rules, plus the Task 25 pattern of checking `doc.is_connected(id)` first (a detached element is an empty array); the dom_css helpers guard independently, so the contract holds at both layers.
  - Doc comments on `build_document_object` and `build_element_object` updated (Task 36).

## Tests

- Tier 1 `get_elements_by_tag_and_class_resolve_document_and_subtree`: DOM `<html><body><div id="a" class="box primary"><span id="s1" class="item active">1</span><span id="s2" class="item">2</span></div><div id="b" class="box"><p id="p1" class="item active">3</p></div></body></html>`; `document.getElementsByTagName('span')` and `document.getElementsByTagName('SPAN')` are both length 2 in the order s1, s2; `document.getElementsByTagName('*').length === 7` (html, body, a, s1, s2, b, p1 — the parser synthesizes no extra element nodes); subtree scope: `a` span 2, `b` span 0, `a` div 0; multi-token class: `document.getElementsByClassName('item active')` length 2 (s1, p1), `a` length 1 (s1), `'box'` length 2 (a, b); `dom_mutated == false`.
- Tier 1 `get_elements_by_tag_and_class_handle_invalid_and_detached`: `document.getElementsByTagName(123)`, `document.getElementsByTagName('')`, `document.getElementsByClassName(null)`, `document.getElementsByClassName('   ')` all return `[]` without error; detached ghost via split-eval + `globalThis.__ghost`, re-fetched as `ghost2` — both queries length 0 (Task 27 `is_connected` contract).
- Tier 3 `get_elements_by_tag_and_class_update_dom_in_real_renderer`: real renderer; click listener on #go computes `panel.getElementsByTagName('span')` and `document.getElementsByClassName('tag hot')`, sets `out.textContent = 'Spans:' + spans.length + ':Hot:' + hot.length`; snapshot contains "Spans:2:Hot:1" and no longer contains "Idle", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Scripts can now collect elements by tag or class at document or subtree scope, in document order, with the same safety contract as the other query APIs; the two helpers share one bounded traversal, so future collection queries can reuse `collect_within_bounded`.
- No routine fix was needed: all 3 new tests passed on the first run.
- Review: approved on the first Neon attempt (13:14 WIB).
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 36 brief: `~/workspace/ai-browser-task36/TASK.md`
- Task 36 result: `~/workspace/ai-browser-task36/TASK36-RESULT.md`
- Task 25 (querySelectorAll, `build_js_array`, `collect_within`/`walk_from`): ADR-0015
- Task 27 (`is_connected` contract): ADR-0017
