# ADR-0043: Detached title edit does not change document title state (PR #33 follow-up review)

- Status: Accepted (implementation complete, Dot follow-up review of PR #33, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #33 (PR 6, Tasks 32–36) / Dot follow-up review, comment https://github.com/ther12k/ai-browser/pull/33#issuecomment-7642481229; ADR-0042

## Context

Dot's follow-up review of PR #33 (head `c02835b`, no score given)
confirmed the ADR-0042 regression sequence now returns an empty
title, and found one further issue in that fix:

- P2: `set_text_content` updated document-wide title state
  (cached `Document::title` field + `title_materialized` flag)
  for any node named `title`. A detached title element could
  therefore overwrite the cache and suppress the parser fallback
  for the real title before it was ever attached — e.g.
  `document.createElement('title')` + `textContent = 'Ghost'`
  made `document.title` read empty while the parsed title was
  still in the head.

## Decision

- `set_text_content` syncs title metadata only when the edited
  node is the document's current title element
  (`self.title_element() == Some(id)`). Detached (or non-current)
  title elements are plain elements: editing them changes no
  document-wide state.
- `set_document_title` is unaffected: it edits the current title
  element (or creates and attaches one, which then is current),
  so its sync still applies.
- Regression test
  `detached_title_edit_does_not_change_document_title` edits a
  detached title (set and clear) while the parsed title remains,
  asserting `document.title` and `getTitle()` stay `Parsed`. It
  failed pre-fix (`got: ` empty) and passes after.

## Consequences

- Workspace 137 tests, 0 warnings (136 + 1 regression test).
- Security/isolation unchanged: `redteam_security` 8/8,
  `crates/ai_bridge/tests/redteam_security.rs` byte-identical;
  `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch`
  untouched; no blanket `#[allow(...)]`.
