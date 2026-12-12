# ADR-0065: Radio inputs select exclusively per form/name group (issue #62)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #62

## Context
The click default flipped `checked` like a checkbox, so two
radios in one group could both be checked and clicking the
selected one cleared it.

## Decision
- Radio default: check the target, clear same form/name
  peers (formless = document scope; nameless = own group).
  Checkbox still toggles. `preventDefault()` cancels both.

## Tests
- Tier 1 `radio_click_selects_exclusively_within_form_name_group`
  (peer clears, other form untouched, re-click keeps,
  canceled click no-op; fails pre-fix). Workspace
  201 → 202 tests, 0 warnings.
