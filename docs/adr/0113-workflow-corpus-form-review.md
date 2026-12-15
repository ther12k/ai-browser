# ADR-0113: Workflow corpus C1 form-review fixture

**Status:** Accepted
**Refs:** #152 (not closed — further C1 fixtures
spa-handoff and nav-failure remain later slices)

## Context

ADR-0110 catalogued WF-01..WF-12, ADR-0111 added
WF-13 `login-post`, and ADR-0112 added WF-14
`form-validation` under the pinned 24-fixture cap
(committed count 19). No committed fixture proved
the review-before-confirm workflow: a summary of
the exact entered values shown before the final
submit, an edit after review invalidating that
summary, and the final human confirmation gating
dispatch. `confirm-dialog` (WF-11) locks a single
high-impact confirmation, but not review state.

## Decision

- New fictional fixture `form-review` (WF-15,
  manifest version 4, committed count 20 under
  the unchanged cap of 24): 17 steps — confirming
  before any review stays on `page.html` with
  `review required`; the review panel shows the
  exact entered values; editing the display name
  after review makes the next confirm stay
  in-page with `review stale` while the old
  summary is still shown; re-review replaces the
  summary with the distinct updated values (the
  old summary is asserted absent, so a stale
  panel cannot satisfy the step); the final
  confirmation is rejected once
  (`human_refusal`, nothing dispatched) and then
  approved, submitting to `accepted.html`.
- The review/stale gate under test is page script
  comparing the submitted values with the values
  captured at review time. No server-side review
  session, multi-page review flow, or native
  browser review UI is claimed.
- Baseline promoted from the CI benchmark
  scorecard (no local Rust run) and reviewed as a
  diff; promotion evidence is recorded in the PR.
  Synthetic/fictional only; G-REAL HOLD.

## Consequences

- Review state is a first-class corpus outcome
  with the refusing layer named: page script for
  unreviewed/stale confirms, the human
  confirmation modal for the rejected final
  confirm.
- Adding each further C1 fixture remains a
  deliberate manifest + baseline decision under
  the pinned cap; exceeding 24 needs a new ADR.
- `PolicyEngine`, `NonceFramer`,
  `TaintFilterConfig`, and `DomEpoch` untouched;
  `redteam_security` append-only and untouched.
