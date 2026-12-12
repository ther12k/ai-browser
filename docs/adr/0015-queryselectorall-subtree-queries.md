# ADR-0015: `document.querySelectorAll()` + Subtree-Scoped `element.querySelector()` / `element.querySelectorAll()`

- Status: Accepted (implementation complete, Gemini approved 2026-12-11 10:54 WIB, new thread, Neon then Auto; first reply, no refusal)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 24, then Auto), Muse (implementation)
- Task: 25 — `document.querySelectorAll()` + Subtree-Scoped `element.querySelector()` / `element.querySelectorAll()`. Baseline 97 + 3 new = 100 workspace tests, 0 warnings.

## Context

`querySelector` (Tasks 18) returned only the first match and only from the document root. Real pages need all matches in document order (`querySelectorAll`) and subtree-scoped queries on an element, so scripts can update groups of elements and search within a container without leaking matches from elsewhere in the tree.

## Decision

- **One shared grammar.** `query_selector` was refactored onto a parsed `SimpleSelector` enum (`Id` / `Class` / `Tag`) via `parse_simple_selector` + `matches_simple_selector`. The grammar is unchanged: `#id`, `.class`, plain tag (case-insensitive); empty/invalid selectors parse to `None`. `tag.class` (e.g. `div.card`, `p.note`) still returns `None` — the existing `dom_css` test asserts this, and the brief's out-of-scope clause forbids grammar expansion. `querySelectorAll` uses the identical matcher, so it can never match something `querySelector` would reject. (The brief's parenthetical "(#id, .class, tag, tag.class, etc.)" was read as listing the existing matcher's shapes, not as an expansion instruction.)
- **`query_selector_all(&self, selector) -> Vec<DomNodeId>`** (`dom_css`): all connected nodes in document tree order (pre-order from the root). Empty vec for empty/invalid selectors and no match. Detached nodes are never returned — the walk starts at the root.
- **`query_selector_within(root, selector)` / `query_selector_all_within(root, selector)`** (`dom_css`): subtree-scoped variants. The walk starts at the root's children, so the element itself is never matched; out-of-range roots return `None` / empty vec.
- **`is_connected(&self, id) -> bool`** (`dom_css`): the root itself, or any node whose parent chain reaches the root. Detached nodes (created but never appended, or removed — both have `parent: None`) return `false`. The walk is capped at the arena size, so a corrupted parent cycle can never loop forever.
- Private traversal helper `walk_from(&[DomNodeId]) -> Vec<DomNodeId>` (pre-order) backs `collect_connected` / `find_within` / `collect_within`. No new `dom_css` unit tests — the brief's expected count pins `dom_css` at 5; the helpers are covered through the `js_runtime` Tier 1 tests.
- **`document.querySelectorAll(selector)`** (`js_runtime`, in `build_document_object`): returns a real JS Array (`boa_engine::object::builtins::JsArray`, verified against the Boa 0.20 source: `JsArray::from_iter` / `JsArray::new`, `From<JsArray> for JsValue`). Empty array when no nodes match, when the selector is empty/invalid, when passed a non-string argument, or when there is no active document. Static snapshot, not a live NodeList.
- **Strict string arguments.** New helper `arg_string_strict` reads an argument only when it is actually a JS string (`JsValue::as_string`) — no `ToString` coercion. `querySelectorAll(123)` and `querySelectorAll()` return `[]`, not a coerced lookup.
- **`build_js_array` helper**: builds element handles for the matched ids and wraps them in a `JsArray` snapshot (handles are collected into a `Vec` first — the lazy iterator would hold `context` while `from_iter` also needs it mutably).
- **Subtree-scoped `element.querySelector` / `element.querySelectorAll`** (in `build_element_object`, on every element handle): search strictly within the element's descendants via `query_selector_within` / `query_selector_all_within`; return `null` / `[]` when the element is detached (`!doc.is_connected(id)`), when the selector is non-string, or when there is no active document.

## Tests

- Tier 1 `query_selector_all_returns_matching_connected_elements_in_order`: asserts `document.querySelectorAll('.item').length === 3`, order One, Two, Three, a `for` loop mutating each item updates all three in the DOM; `.missing`, `''`, `'div p'`, `123`, and no argument all return `[]` without error; a Rust-side assertion confirms `doc.query_selector_all(".item").len() == 3`.
- Tier 1 `element_query_selector_and_all_scope_to_descendants_only`: paired setup `<div id="box1" class="box"><span class="tag">A</span><span class="tag">B</span></div><div id="box2" class="box"><span class="tag">C</span></div>` (box2 markup confirmed by Gemini 10:46 WIB); asserts `box1.querySelector('.tag')` returns "A", `box1.querySelectorAll('.tag').length === 2` (never "C" from box2), `box1.querySelector('.box')` returns `null` (excludes self), `box2.querySelector('.tag')` returns "C", and a detached `createElement('div')` returns `null` / `[]` cleanly.
- Tier 3 `query_selector_all_updates_multiple_elements_on_button_click_in_real_renderer`: real renderer; click #btn, `document.querySelectorAll('.note')` updates two `<p class="note">` elements to "Updated 1"/"Updated 2"; asserts the snapshot contains both and no longer contains "Old", /page2 load count is 0, clean exit 0.

## Consequences

- Scripts can now query and mutate groups of elements and scope searches to a container, with the same matcher `querySelector` already used — no second grammar to drift.
- The `tag.class` non-expansion is a deliberate, review-visible decision: the brief's parenthetical listed shapes, but the existing test and the out-of-scope clause both forbid expanding the grammar in this task. Combinators and pseudo-classes remain future work.
- Security/isolation unchanged: `redteam_security` 8/8, byte-identical `redteam_security.rs`; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 25 brief: `~/workspace/ai-browser-task25/TASK.md`
- Task 25 result: `~/workspace/ai-browser-task25/TASK25-RESULT.md`
- Task 18 (connected-tree `getElementById` / `querySelector`): ADR-0008
