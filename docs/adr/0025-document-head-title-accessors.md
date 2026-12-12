# ADR-0025: Document Metadata Accessors — `document.head`, `document.title`

- Status: Accepted (Gemini approved 2026-12-11 13:06 WIB, Neon, second-account thread, first attempt)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 35, then Auto), Muse (implementation)
- Task: 35 — Document Metadata Accessors. Baseline 129 + 3 new = 132 workspace tests, 0 warnings.

## Context

Scripts could reach the document root (`document.documentElement`, `document.body`, Task 34) but had no way to read or update the document title or to reach the `<head>` element. The title matters beyond display: `tab_renderer` reads the tab/snapshot title from the `Document::title` field, so a title accessor had to keep that field consistent.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `child_element_count`):
  - `head_element(&self) -> Option<DomNodeId>` — the connected `<head>` element, following the `body_element` pattern exactly: first the direct element child tagged `"head"` (ASCII case-insensitive) of `document_element`, then a depth-first search from the root bounded by a step counter capped at `self.nodes.len()`, so a corrupted children list can never loop forever. Every candidate is reachable from the root, so a detached subtree can never be returned.
  - `title_element(&self) -> Option<DomNodeId>` (private helper) — the first connected `<title>` element: direct element child tagged `"title"` of `head_element` first, then the same bounded DFS from the root.
  - `document_title(&self) -> String` — text of the first connected `<title>` element via `inner_text`, or `String::new()` when there is no title element.
  - `set_document_title(&mut self, title: String) -> bool` — when a connected `<title>` element already exists, compares the current effective title (`document_title()`, not raw `inner_text`); same → `false` no-op, different → update via `set_text_content` and return `true`. When there is no `<title>` yet, creates a new `<title>` element via `create_detached_element` (same inferred role / `AgentNodeId` treatment as any created element — `title` infers no role, so no `AgentNodeId`) and attaches it under `head_element()`, or `document_element()` when there is no `<head>`; returns `true`. Returns `false` without panicking when neither a head nor a document element exists.
- **Parser quirk, handled deliberately (the key decision in this task):** `parse_simple_html` stores a parsed `<title>`'s text in the `Document::title` field instead of adding it as a text node, so `inner_text` of a parsed `<title>` is empty. `document_title` therefore falls back to the field when the element holds no text, and `set_document_title` keeps the field in sync on every change (including the create path), so the fallback can never go stale through this accessor's own writes. The same-value comparison uses the effective title, so a same-value write of a parsed title is correctly a no-op. The alternative — changing the parser to append the title text as a text node — was deliberately NOT taken: it would change semantic-snapshot contents for every page with a title and `inner_text` of the document root, a wider blast radius than the brief asks for.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_document_object`):
  - `document.head` — live read-only accessor (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`, Task 34 pattern), getter returns the element handle (`build_element_object`) for `doc.head_element()`, or `null` with no active document / when not found — never a panic.
  - `document.title` — live read/write accessor (`Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`, without READONLY, Task 32 pattern): getter returns `doc.document_title()` as a JS string, or `""` if there is no active document. Setter uses `arg_string_strict` (non-string argument → safe no-op, no `ToString` coercion, no panic); if valid, calls `doc.set_document_title(val)` and marks the DOM dirty only when it returns `true`.
  - Getters/setter built before the `ObjectInitializer` borrows `context` mutably; doc comment updated (Task 35). The pre-existing `setTitle` / `getTitle` methods (which use the `Document::title` field directly) were left untouched.

## Tests

- Tier 1 `document_head_and_title_read_and_write_live`: DOM `<html><head><title>Initial</title></head><body><p id="p">Hi</p></body></html>`; `document.head !== null && document.head.tagName === 'HEAD'`; `document.title === 'Initial'`; `document.title = 'Updated'` → re-reading `document.title === 'Updated'` and `dom_mutated == true`; in a separate eval, setting the same value (`document.title = 'Updated'`) does not mark `dom_mutated` (`dom_mutated == false`).
- Tier 1 `document_title_creates_missing_title_and_ignores_invalid_args`: DOM `<html><head></head><body><p>Body</p></body></html>` (without `<title>`); `document.title === ''` and `document.head.childElementCount === 0`; invalid arguments `document.title = 123` and `document.title = null` run safely as no-ops; in the next eval, `document.title = 'Created'` creates a `<title>` under `<head>`, `document.title === 'Created'`, `document.head.childElementCount === 1`, and `dom_mutated == true` (the creation read happens in the same eval as the write, since the live getter reads the DOM at access time).
- Tier 3 `document_head_and_title_update_dom_in_real_renderer`: real renderer; click listener on #btn checks `document.head !== null && document.head.tagName === 'HEAD'` and `document.title === 'OldTitle'`, then sets `document.title = 'NewTitle'` and `status.textContent = 'Title:' + document.title`; snapshot contains "Title:NewTitle" and no longer contains "OldTitle", /page2 load count 0, no modal, clean exit 0, epoch exactly +1.

## Consequences

- Scripts can now read and update the document title directly, and reach `<head>`; the tab/snapshot title (read from the `Document::title` field) tracks `document.title` because `set_document_title` keeps the field in sync.
- No routine fix was needed: all 3 new tests passed on the first run.
- Review: approved on the first Neon attempt (13:06 WIB). Gemini called the parser-quirk handling "a very precise decision" — keeping the blast radius small without changing other pages' snapshot behaviour.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.
- Open: the parser quirk itself (`Document::title` field vs text node) is still present and documented here; changing the parser is a possible future task with its own snapshot-impact analysis.

## References

- Task 35 brief: `~/workspace/ai-browser-task35/TASK.md`
- Task 35 result: `~/workspace/ai-browser-task35/TASK35-RESULT.md`
- Task 34 (document root accessors): ADR-0024
- Task 32 (element property accessors pattern): ADR-0022
