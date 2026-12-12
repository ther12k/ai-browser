# ADR-0044: Parsed title can be cleared directly via textContent (PR #33 follow-up review 2)

- Status: Accepted (implementation complete, Dot follow-up review 2 of PR #33, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #33 (PR 6, Tasks 32–36) / Dot follow-up review 2, comment https://github.com/ther12k/ai-browser/pull/33#issuecomment-7642524962; ADR-0042, ADR-0043

## Context

Dot's second follow-up review of PR #33 (head `c0222fa`, no score
given) confirmed the ADR-0043 detached-title fix and found one
further issue in the same area:

- P2: the original parsed title still could not be cleared
  directly through the title element's `textContent` setter. The
  setter's same-value no-op check compared against `inner_text`,
  which is already empty for an untouched parsed title (its text
  lives in the parser cache, `Document::title`). Assigning `''`
  therefore returned early without updating title state, and
  `document.title` kept reporting the parsed value.

## Decision

- The `textContent` setter compares against the *effective*
  previous text: for the document's current `<title>` element
  that is `document_title()` (which includes the parser-cache
  fallback while unmaterialized); for every other element it
  stays `inner_text(id)` as before. Clearing a parsed title is
  now a real change: it materializes the title, clears the
  cache, and marks the DOM dirty when connected.
- dom_css gains `is_current_title_element(id)` as the shared
  predicate; `set_text_content`'s metadata sync (ADR-0043) now
  uses it too.
- Regression test `parsed_title_cleared_directly_via_text_content`
  clears the title immediately after parsing, without assigning
  `document.title` first, asserting `document.title` and
  `getTitle()` read empty and the write marks the DOM mutated.
  It failed pre-fix (`got: Parsed`) and passes after.

## Consequences

- Workspace 138 tests, 0 warnings (137 + 1 regression test).
- Security/isolation unchanged: `redteam_security` 8/8,
  `crates/ai_bridge/tests/redteam_security.rs` byte-identical;
  `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch`
  untouched; no blanket `#[allow(...)]`.
