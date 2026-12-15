# ADR-0111: Workflow corpus C1 login-post fixture

**Status:** Accepted
**Refs:** #152 (not closed — further C1 fixtures
form-validation, form-review, spa-handoff,
nav-failure remain later slices)

## Context

ADR-0110 catalogued WF-01..WF-12 over the merged
fictional corpus at exactly the 17-fixture runner
cap, with no new fixture. The login workflow there
(`login-form`) never submits: no committed fixture
proved that a login-shaped POST excludes the
credential field from the wire body after password
typing is refused. The corpus sanitizer also did
not refuse a prefilled password value
(`<input type="password" value="...">`), which is
credential material in a committed fixture even
though no key=value pattern trips.

## Decision

- `MAX_CORPUS_FIXTURES` raised deliberately
  17 -> 24 for the C1 workflow slices; the
  committed count (18) and the cap (24) are both
  pinned exactly in
  `crates/ai_bridge/tests/workflow_corpus.rs`, so
  headroom cannot grow silently.
- Sanitizer tightened only: a non-empty `value`
  on a `type="password"` input is refused as
  `prefilled_password_value`, judged by the
  renderer-aligned `dom_css`/html5ever parser on
  the original markup (effective attributes, not a
  text scan; empty/absent value and non-password
  values still pass).
- New fictional fixture `login-post` (WF-13,
  manifest version 2): 12 steps — type the
  non-secret account, password typing refused
  (`policy_refusal`), capture redaction flags,
  remember-me checkbox, confirmed sign-in submit,
  and the exact echo body
  `account=fictional-user&remember=on` proving
  the refused secret and the credential field
  never reached the wire.
- Baseline promoted from the CI benchmark
  scorecard (no local Rust run) and reviewed as
  a diff; promotion evidence is recorded in the
  PR. Synthetic/fictional only; G-REAL HOLD.

## Consequences

- The custody boundary is now locked at the real
  renderer for a submitting login-shaped form,
  not only a non-submitting one. No renderer
  session/cookie login is claimed; the
  two-account authenticated flow remains
  #139/#151.
- Adding each further C1 fixture is a deliberate
  manifest + baseline decision under the pinned
  cap; exceeding 24 needs a new ADR.
- `PolicyEngine`, `NonceFramer`,
  `TaintFilterConfig`, and `DomEpoch` untouched;
  `redteam_security` append-only and untouched.
