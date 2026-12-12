# ADR-0057: Share ASCII class tokenizer across readers and writers (issue #51)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #51, PR #44 (classList ASCII tokenization)

## Context

`classList` tokenizes on ASCII whitespace (PR #44), so
`a\u{a0}b` is one token. Class-name queries, CSS class
matching, selector matching, and legacy `add_class` /
`remove_class` / `toggle_class` still split Unicode
whitespace: half an NBSP token matched queries, and an
unrelated legacy edit split the token into two classes.

## Decision

- Every class reader/writer splits on ASCII whitespace
  only: `get_elements_by_class_name`, `matches_simple_selector`,
  legacy class edits (including ASCII-only trim/validation),
  and layout `cascaded_style` class extraction.
- `parse_simple_selector` rejects ASCII whitespace only, so
  an NBSP-containing class token stays addressable.

## Tests

- Tier 1 `nonbreaking_space_class_token_consistent_across_readers_and_writers`
  (classList, class-name query, selector, legacy add/remove;
  fails pre-fix). Workspace 193 → 194 tests, 0 warnings.
