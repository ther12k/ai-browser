# ADR-0046: classList tokens split on ASCII whitespace only (PR #44 review)

- Status: Accepted (implementation complete, Dot review of PR #44,
  2026-12-12, 88/100)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved —
  review-loop fix)
- Related: PR #44 (PR 8, Tasks 41–44) / Dot review, comment
  https://github.com/ther12k/ai-browser/pull/44#issuecomment-7644021618;
  ADR-0034

## Context

Dot's review of PR #44 (head `368b572`, Score: 88/100) found one
issue in the new classList helpers:

- P2: a valid class token could be added but not found or
  removed. `valid_class_token` rejects ASCII whitespace, but the
  helpers read the stored `class` attribute with Unicode
  whitespace splitting (`split_whitespace`), and `class_list_add`
  / `class_list_remove` delegated to the Task 18 `add_class` /
  `remove_class`, which reject Unicode-whitespace tokens. A token
  containing a nonbreaking space (U+00A0) therefore passed
  validation, reported a mutation, and then failed `contains`
  and `remove`.

## Decision

- All classList token handling uses ASCII whitespace only, the
  same rule as validation: `class_list_contains` splits with
  `split_ascii_whitespace`, and `class_list_add` /
  `class_list_remove` do their own ASCII token manipulation
  instead of delegating to the Task 18 helpers.
  `class_list_toggle` now delegates to the class_list helpers.
- The Task 18 `add_class` / `remove_class` / `toggle_class`
  helpers are unchanged (their own stricter contract).

## Tests

- Tier 1 regression
  `element_class_list_nonbreaking_space_token_round_trips`:
  adds a token containing U+00A0, asserts `contains` finds it,
  removes it, and asserts the class attribute is restored.
  Verified FAIL pre-fix, PASS after. Workspace 164 tests,
  0 warnings.

## Consequences

- classList add/contains/remove/toggle agree on what a token is,
  matching the HTML ASCII-whitespace definition. No change to
  PolicyEngine, NonceFramer, TaintFilterConfig, DomEpoch, or
  crate isolation.
