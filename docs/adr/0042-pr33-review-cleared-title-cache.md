# ADR-0042: Cleared document title does not resurrect the cached value (PR #33 review)

- Status: Accepted (implementation complete, Dot review of PR #33, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #33 (PR 6, Tasks 32–36) / Dot review, comment https://github.com/ther12k/ai-browser/pull/33#issuecomment-7642302037

## Context

Dot's review of PR #33 (head `ea4cde9`, no score given) found one
issue in the Tasks 32–36 reconstruction:

- P2: `document_title` (`crates/dom_css/src/lib.rs`) treated an
  empty `<title>` element as a signal to return the cached
  `Document::title` field. That fallback exists because
  `parse_simple_html` stores a parsed title's text in the field
  instead of a text node (like script/style bodies). But the
  element `textContent` setter updates the DOM without clearing
  the cache, so after `document.title = 'Updated'` and then
  clearing the title element's text, `document.title` still
  reported `'Updated'`. Parsed-but-not-materialized text and an
  explicitly cleared title were indistinguishable.

Materializing the parsed title as a text node at parse time was
tried first and rejected: the title text leaked into the semantic
snapshot/layout (a "Stay Page" title node shadowed the "Stay" link
in Tier 3 click tests), confirming the parser's no-text-node
choice for title/script/style bodies is load-bearing.

## Decision

- `Document` gains a private `title_materialized: bool` (false at
  parse). `document_title` falls back to the cached field only
  while the title has not been materialized into the element;
  once materialized, the element text is authoritative, so an
  explicitly cleared title reads back empty.
- Both edit paths materialize and keep the field in sync for the
  tab/snapshot title: `set_document_title` (both the existing-
  element and create-element paths) and `set_text_content` when
  the edited element is a `<title>`.
- The legacy `document.setTitle` binding now routes through
  `set_document_title` (falling back to the field alone when no
  head/document element exists to attach a title to), so it
  cannot diverge from `document.title`; its unconditional
  dirty-marking behavior is unchanged.
- Regression test
  `document_title_cleared_via_text_content_does_not_resurrect_old_title`
  exercises both accessors together (set via `document.title`,
  clear via the element's `textContent`, assert `document.title`
  and `getTitle()` stay cleared, then `setTitle` tracking). It
  failed pre-fix (`got: Updated`) and passes after.

## Consequences

- Workspace 136 tests, 0 warnings (135 + 1 regression test).
- Security/isolation unchanged: `redteam_security` 8/8,
  `crates/ai_bridge/tests/redteam_security.rs` byte-identical;
  `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch`
  untouched; no blanket `#[allow(...)]`.
- Known limit: replacing/removing the title element itself after
  a parsed-only title (never materialized) can still read the
  cached field if a new empty `<title>` is attached; the
  reported textContent-clear path is fixed.
