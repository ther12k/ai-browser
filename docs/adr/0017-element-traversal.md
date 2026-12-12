# ADR-0017: DOM Element Traversal — `parentElement`, `children`, `nextElementSibling`, `previousElementSibling`

- Status: Accepted (Gemini approved 2026-12-11 11:32 WIB, Neon, second-account thread)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 26, then Auto), Muse (implementation)
- Task: 27 — DOM Element Traversal. Baseline 103 + 3 new = 106 workspace tests, 0 warnings.

## Context

Tasks 25–26 gave subtree queries (`querySelectorAll`, scoped queries) and delegation helpers (`matches`, `closest`). Walking the tree still needed the basic navigation primitives: parent, children, and siblings. Without them, any code that needs "the element next to this one" or "all the children of this container" has to re-derive the tree from `querySelectorAll` results.

## Decision

- **`parent_element(&self, id) -> Option<DomNodeId>`** (`dom_css`): `Some(parent)` only when `id` is valid and connected and the parent is an element node; `None` when `id` is invalid/disconnected, has no parent, or the parent is the document node (or a text node). A top-level element whose parent is the document node returns `None`, never the document itself. The parent index is range-checked, so a corrupted parent link can never panic.
- **`element_children(&self, id) -> Vec<DomNodeId>`** (`dom_css`): direct element children only, in DOM order; text nodes are skipped. Empty vec when `id` is invalid or disconnected, so a detached subtree never leaks its tree relations. Child indices are range-checked.
- **`next_element_sibling(&self, id)` / `previous_element_sibling(&self, id) -> Option<DomNodeId>`** (`dom_css`): the next/previous element sibling, skipping text nodes; `None` when `id` is invalid/disconnected, has no parent, or is the first/last element child. A corrupted children list (id not present) yields `None`, never a panic.
- All four guard with `is_connected` first (which itself checks arena-index validity), exactly as `matches_selector` / `closest` do (Tasks 25–26).
- **JS bindings** (`js_runtime`, in `build_element_object`): four live read-only accessors, no setters, following the Task 22 `defaultPrevented` pattern — `parentElement` (new element handle or `null`), `children` (JS Array of element handles via `build_js_array` (Task 25), `[]` if none/inactive/detached), `nextElementSibling` / `previousElementSibling` (handle or `null`). The getters are constructed before the `ObjectInitializer` borrows `context` mutably (they need `context.realm()`), and each reads the live DOM at access time, so a listener that mutates the tree and then reads `this.parentElement` observes the new tree — a snapshot captured at build time would go stale. No active document or a detached element reads as `null` / `[]`, never a panic.
- The doc comment on `build_element_object` now lists the four accessors alongside the Task 25 scoped queries and Task 26 `matches` / `closest`.

## Tests

- Tier 1 `element_traversal_resolves_parent_children_and_siblings`: DOM `<div id="wrap">leading text<span id="first">A</span> mid text <button id="second">B</button><p id="third">C</p></div>`; `wrap.children.length === 3` in order first, second, third (text nodes skipped); `second.parentElement` is #wrap; `second.previousElementSibling` is #first; `second.nextElementSibling` is #third; `first.previousElementSibling` and `third.nextElementSibling` are null; `wrap.parentElement` is null or another element, never #wrap itself and no panic. Rust-side proof: `parent_element(#wrap)` returns the `<body>` element.
- Tier 1 `element_traversal_returns_null_or_empty_when_detached`: unattached `<div id="ghost">` with an appended `<span id="kid">` child; all four accessors on both ghost and kid are null/empty with no error.
- Tier 3 `element_traversal_updates_sibling_status_in_real_renderer`: real renderer; a "click" listener on #trigger uses `this.nextElementSibling` (id 'result') and `this.parentElement.children.length === 2`, then sets #result to "Traversed"; asserts the snapshot contains "Traversed" and no longer contains "Waiting", /page2 load count 0, clean exit 0.

## Consequences

- `parentElement` on a top-level element (actual behaviour): in the Tier 1 test the document is parsed from `<html><body><div id="wrap">…`, so #wrap's parent is the `<body>` element node — `wrap.parentElement` returns the `<body>` handle, not `null` and not #wrap. `None`/`null` is returned only when the parent is the document node itself (e.g. `<html>`'s parent is the document root) or a non-element node. This follows the brief's "only if … parent is an element node" rule exactly, and resolves the ambiguity Gemini flagged before the task started.
- Live getters, not snapshots: traversal inside a listener observes mutations made earlier in the same dispatch.
- Detached subtrees leak nothing: every helper gates on `is_connected` first, so even a detached parent/child pair created with `appendChild` exposes no relations.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## Correction note

- The Task 26 report cited `redteam_security.rs` at `bins/tab_renderer/tests/redteam_security.rs`, which does not exist; the file lives under `crates/ai_bridge/tests/`. The substance (byte-identical) is confirmed at the correct path. This ADR records the correct path.

## References

- Task 27 brief: `~/workspace/ai-browser-task27/TASK.md`
- Task 27 result: `~/workspace/ai-browser-task27/TASK27-RESULT.md`
- Task 26 (matches/closest, `is_connected` gate): ADR-0016
- Task 25 (shared `SimpleSelector`, `build_js_array`): ADR-0015
- Task 22 (live read-only `defaultPrevented` pattern): ADR-0012
