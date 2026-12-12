# ADR-0064: Right/middle clicks are rejected, never primary (issue #61)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #61

## Context
The click tool offers left/right/middle, but the renderer
discarded the button and dispatched the primary Click path
for each; human Take Over clicks did the same.

## Decision
- Until non-primary behavior exists, agent right/middle
  clicks return `ActionError::UnsupportedMouseButton`
  before occlusion/dispatch; human non-left clicks are
  ignored. Left click unchanged.

## Tests
- Tier 3 `right_and_middle_clicks_do_not_run_primary_click_handler`
  (both rejected, handler idle, left still works; fails
  pre-fix). Workspace 200 → 201 tests, 0 warnings.
