# ADR-0024: Document Root Accessors & Child Count — `document.documentElement`, `document.body`, `element.childElementCount`

- Status: Accepted (Gemini approved 2026-12-11 12:58 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 34, then Auto), Muse (implementation)
- Task: 34 — Document Root Accessors & Child Count. Baseline 126 + 3 new = 129 workspace tests, 0 warnings.

## Context

Scripts could traverse from any element handle, but had no standard way to reach the document root (`document.documentElement`, `document.body`) or to count element children directly (`element.childElementCount`) without manual traversal. The `dom_css` arena already had the traversal helpers (`first_element_child`, `last_element_child`, `element_children` with the Task 27 `is_connected` contract), but exposed no root accessors and no child count.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `last_element_child`):
  - `document_element(&self) -> Option<DomNodeId>` — first direct element child of the document root, via `first_element_child(self.root)` (which range-checks through `is_connected`, so an invalid root reads as `None`). Typically the `<html>` element.
  - `body_element(&self) -> Option<DomNodeId>` — the connected `<body>` element, in the brief's order: first the direct element child tagged `"body"` (ASCII case-insensitive via `eq_ignore_ascii_case`, matching the brief even though the parser stores tags lowercase) of the document element; then a depth-first search from the root bounded by a step counter capped at `self.nodes.len()`, so a corrupted children list can never loop forever. Every candidate is reachable from the root, so a detached subtree can never be returned. In all three tests the direct-child path found the body; the DFS fallback exists for malformed trees and is not exercised by the tests — recorded honestly, not claimed as tested.
  - `child_element_count(&self, id: DomNodeId) -> usize` — implemented as `self.element_children(id).len()`, so it inherits the Task 27 `is_connected` guard (returns 0 for out-of-range indices and detached subtrees) and the child-index range-checks for free.
- **JS bindings** (`crates/js_runtime/src/lib.rs`):
  - `document.documentElement` / `document.body` (on `build_document_object`): live read-only accessors (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`), getters built before the `ObjectInitializer` borrows `context` mutably (same constraint as the Task 22 `defaultPrevented` getter). Each reads the live DOM at access time and returns the element handle (`build_element_object`) for `doc.document_element()` / `doc.body_element()`, or `null` with no active document / when not found — never a panic. The doc comment on `build_document_object` now lists them (Task 34).
  - `element.childElementCount` (on `build_element_object`): live read-only accessor (same attributes), getter built with the Task 27/30/31 traversal getters. Returns a JS number (`JsValue::from(count as u32)` — the `From<u32>` impl exists in Boa 0.20, verified in the vendored source) from `doc.child_element_count(id)`, or `0` with no active document / when detached (the `is_connected` guard lives in the dom_css helper). The doc comment on `build_element_object` now lists `childElementCount` (Task 34).

## Tests

- Tier 1 `document_root_accessors_and_child_element_count_resolve_live`: DOM `<html><body><div id="wrap">lead<span id="a">A</span> mid <span id="b">B</span></div></body></html>`; `document.documentElement.tagName === 'HTML'`, `document.body.tagName === 'BODY'`, `document.body.contains(wrap) === true`, `wrap.childElementCount === 2` (the "lead" and " mid " text nodes are ignored); after creating `<p id="c">C</p>` via `createElement` + `setAttribute` + `setText` and `wrap.appendChild(c)`, re-reading `wrap.childElementCount === 3` (proving a live accessor, read in the same eval).
- Tier 1 `element_child_element_count_returns_zero_when_detached_or_empty`: connected `<p id="empty">Just text</p>` reads `childElementCount === 0`; reading `document.documentElement` / `document.body` in a read-only eval leaves `dom_mutated == false`; detached `<div id="ghost">` given a child `<span id="kid">` via `ghost.appendChild(kid)` still reads `ghost.childElementCount === 0` (preserving the Task 27 `is_connected` contract).
- Tier 3 `document_body_and_child_element_count_update_dom_in_real_renderer`: real renderer; a click listener on #add creates `<p id="extra">ExtraItem</p>`, appends it to #list, checks `document.body !== null && document.body.tagName === 'BODY'`, and sets `status.textContent = 'Body:' + document.body.tagName + ':Count:' + list.childElementCount`; asserts the snapshot contains "Body:BODY:Count:3" and "ExtraItem", no longer contains "Count:2", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Scripts can now reach the document root and count element children with live accessors that never dirty the DOM on read; detached subtrees still read 0 / `null` through the Task 27 `is_connected` contract.
- No routine fix was needed: all 3 new tests passed on the first run. The Tier 1 test DOMs wrap the brief's snippets in `<html><body>...</body></html>` because `parse_simple_html` never synthesizes html/body elements.
- Review: approved on the fourth Neon attempt (12:58 WIB) after three consecutive Gemini error replies with no verdict (12:50–12:54 WIB). The device in-app browser was found signed out of Google at 12:55 WIB, so the successful retry ran back on the Chrome extension browser where Andromax Prime is signed in. Lesson recorded: the picker reverts to the last-used model (Neon) on a fresh thread load, not to Auto — verify the picker before and after each review step.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 34 brief: `~/workspace/ai-browser-task34/TASK.md`
- Task 34 result: `~/workspace/ai-browser-task34/TASK34-RESULT.md`
- Task 27 (traversal helpers, `is_connected` contract): ADR-0017
- Task 33 (value/checked accessors, Task 32 pattern): ADR-0023
