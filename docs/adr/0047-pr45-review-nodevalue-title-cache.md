# ADR-0047: nodeValue edit on active title text syncs cached title (PR #45 review)

- Status: Accepted (implementation complete, Dot review of PR #45,
  2026-12-12, 87/100)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved —
  review-loop fix)
- Related: PR #45 (PR 9, Tasks 45–47) / Dot review, comment
  https://github.com/ther12k/ai-browser/pull/45#issuecomment-7644334732;
  ADR-0025, ADR-0037, ADR-0042..0044

## Context

Dot's review of PR #45 (head `32ebe01`, Score: 87/100) found one
issue in the new `nodeValue` setter path:

- P2: editing the active title's text node leaves the cached
  document title stale. `set_text_node_value` changed only the
  text node. After `document.title` materializes the title text
  into the element, an edit through the title element's
  `firstChild.nodeValue` made `document.title` (which reads the
  element) report the new text while `document.getTitle()`
  (which reads the cached `Document::title` field) still
  reported the old value. This is the same cache-sync contract
  the PR #33 review rounds established for `set_text_content`
  (ADR-0042..0044), reached through the new Task 47 path.

## Decision

- `set_text_node_value` refreshes the cached title after a real
  change when the edited text node's parent is the document's
  current `<title>` element: `self.title` becomes the title
  element's `inner_text` and `title_materialized` is set,
  mirroring `set_text_content`.
- Detached or unrelated text nodes never touch the cache:
  `title_element()` only returns a connected title, so a
  detached title's text node cannot match. Same-value writes
  remain no-ops before any sync.

## Tests

- Tier 1 regression
  `node_value_edit_on_active_title_text_syncs_cached_title`:
  materializes the title via `document.title`, edits the title
  text node through `nodeValue`, asserts both `document.title`
  and `document.getTitle()` report the new text, then asserts
  an unrelated text-node edit leaves the cache unchanged.
  Verified FAIL pre-fix, PASS after. Workspace 174 tests,
  0 warnings.

## Consequences

- Both title readers agree after every edit path
  (`document.title`, `textContent`, `nodeValue`). No change to
  PolicyEngine, NonceFramer, TaintFilterConfig, DomEpoch, or
  crate isolation.
