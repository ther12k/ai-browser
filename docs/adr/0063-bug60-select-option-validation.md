# ADR-0063: SelectOption validates against dropdown options (issue #60)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #60

## Context
SelectOption wrote any requested value into the generic Input
event and reported success, even if the dropdown never
offered it.

## Decision
- Renderer validates before dispatch: target must be a
  `<select>` and the value must match a descendant `<option>`
  (`value` attribute, else text content). Otherwise
  `ActionError::InvalidOption`, selection unchanged.

## Tests
- Tier 3 `select_option_rejects_value_not_offered_by_dropdown`
  (valid applies, unknown rejected + unchanged; fails
  pre-fix). Workspace 199 → 200 tests, 0 warnings.
