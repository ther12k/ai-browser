# ADR-0112: Workflow corpus C1 form-validation fixture

**Status:** Accepted
**Refs:** #152 (not closed — further C1 fixtures
form-review, spa-handoff, nav-failure remain later
slices)

## Context

ADR-0110 catalogued WF-01..WF-12 and ADR-0111
added WF-13 `login-post` under the pinned
24-fixture cap (committed count 18). No committed
fixture proved the validation workflow: an invalid
submit refused in-page with an exact, observable
reason and no navigation, repeated per rule, until
only a fully valid form submits. The engine has no
native HTML constraint validation (`required`,
`pattern`, `checkValidity` are not enforced), so a
fixture claiming browser-native validation would
lock behaviour that does not exist.

## Decision

- New fictional fixture `form-validation`
  (WF-14, manifest version 3, committed count 19
  under the unchanged cap of 24): 18 steps —
  readonly reference typing refused
  (`policy_refusal`), then four invalid submits
  each confirmed and each staying on `page.html`
  with an exact status (empty required display
  name, invite code too short twice — empty and
  `ab` — and unchecked agree), fixing one rule at
  a time, and the fully valid form submitting to
  `accepted.html`.
- The validator under test is the page script
  (`preventDefault` + status text), stated
  explicitly in the manifest. The `required`
  attributes are present as realistic markup, but
  native constraint validation is not claimed; if
  the engine gains it, this fixture's expected
  outcomes must be re-reviewed, not silently
  reinterpreted.
- Baseline promoted from the CI benchmark
  scorecard (no local Rust run) and reviewed as a
  diff; promotion evidence is recorded in the PR.
  Synthetic/fictional only; G-REAL HOLD.

## Consequences

- Validation refusals are first-class corpus
  outcomes with the refusing layer named: page
  script for invalid submits, `PolicyEngine` for
  readonly typing.
- Adding each further C1 fixture remains a
  deliberate manifest + baseline decision under
  the pinned cap; exceeding 24 needs a new ADR.
- `PolicyEngine`, `NonceFramer`,
  `TaintFilterConfig`, and `DomEpoch` untouched;
  `redteam_security` append-only and untouched.
