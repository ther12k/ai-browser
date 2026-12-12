# ADR-0060: GET form query goes before the URL fragment (issue #55)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #55

## Context

GET submission appended fields to the raw action string, so
`/results#summary` became `/results#summary?q=...` and the
destination received no values.

## Decision

- Split the fragment off the action, append fields to the
  query component (`?` or `&` when a query already exists),
  then re-attach the fragment. Empty query keeps the action
  unchanged.

## Tests

- Tier 1 `submit_puts_query_before_url_fragment` (fragment
  only, existing query + fragment, existing query; fails
  pre-fix). Workspace 196 → 197 tests, 0 warnings.
