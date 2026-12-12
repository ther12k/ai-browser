# ADR-0058: Scoped querySelector stops at first match (issue #53)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #53, PR #7 review P3

## Context

`find_within` materialized the entire subtree via
`walk_from` before calling `find`, so even a first-child
match paid for visiting and allocating every descendant.
`querySelectorAll`'s complete traversal is unchanged.

## Decision

- `find_within` uses a depth-first stack (children pushed
  reversed, document order preserved) and returns on the
  first match. Steps are bounded by arena size and
  out-of-range ids skipped, matching
  `collect_within_bounded`, so a corrupted children cycle
  terminates instead of looping.

## Tests

- Tier 1 `scoped_query_selector_stops_at_first_match_in_document_order`
  (document order + corrupted cycle after the match;
  pre-fix walk never terminates). Workspace 194 → 195
  tests, 0 warnings; behavior otherwise identical.
