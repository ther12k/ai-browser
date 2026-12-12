# ADR-0049: dataset ownKeys includes target symbol keys (PR #57 review)

- Status: Accepted (implementation complete, Dot review of PR #57,
  2026-12-12, 89/100)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved —
  review-loop fix)
- Related: PR #57 (Task 48) / Dot review, comment
  https://github.com/ther12k/ai-browser/pull/57#issuecomment-7644744221;
  ADR-0048

## Context

Dot's review of PR #57 (head `c55b6b5`, Score: 89/100) found
one issue in the new `dataset` proxy:

- P2: symbol properties stored through a held `dataset` proxy
  round-trip through direct access and the descriptor trap
  (both pass through to the target object), but the `ownKeys`
  trap returned only the virtual DOM string keys, so the
  symbols disappeared from `Reflect.ownKeys` and object
  spread. A plain object would enumerate them.

## Decision

- The `ownKeys` trap appends the target's own symbol keys
  (via `own_property_keys`, filtered to `PropertyKey::Symbol`)
  after the sorted live data-property names. String keys on
  the target cannot exist — string writes always land in
  attributes — so nothing else needs merging.
- `Object.keys` still excludes symbols (standard semantics);
  the regression assertions cover `Reflect.ownKeys` order
  (data keys, then symbols) and spread copying both kinds on
  the same held proxy, verified failing pre-fix.

## Tests

- Extended `dataset_detached_same_value_and_symbol_writes_behave`
  with `Reflect.ownKeys` + spread symbol assertions (fails
  pre-fix, passes post-fix).
- Workspace stays 179 tests, 0 warnings; redteam suite
  unchanged.
