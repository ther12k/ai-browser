# ADR-0061: Scroll reset on navigation, restore on traversal (issue #54)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #54

## Context

Navigation replaced the document but relayout reused the
previous page's scroll offset, so a short new page could
start above the viewport.

## Decision

- `NavHistory` stores a saved scroll offset per entry.
  Leaving a page saves its live offset on its entry.
- New top-level navigation (`HistoryMode::Push`) starts at
  (0, 0). History traversal (`Traverse { restore_scroll }`)
  restores the target entry's saved offset; Reload passes
  the live offset so it keeps the reader's place.
  `restore_about_blank` follows the same rule.

## Tests

- Tier 3 `navigation_resets_scroll_and_history_traversal_restores_it`
  (scroll long page → navigate short page = 0 → back =
  restored → forward = 0; fails pre-fix). Workspace
  197 → 198 tests, 0 warnings.
