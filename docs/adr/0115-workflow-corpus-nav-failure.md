# ADR-0115: Workflow corpus C1 nav-failure fixture

**Status:** Accepted
**Refs:** #152 (final planned C1 fixture; the issue
closes only with the merged evidence recorded)

## Context

ADR-0110..0114 catalogued WF-01..WF-16 under the
pinned 24-fixture cap (committed count 21).
`redirect-gate` (WF-04) locks one escape-redirect
hop failing, but no committed fixture proved the
navigation-failure workflow end to end: a typed
draft surviving a failed link navigation and a
failed form submission, the failure surfaced
explicitly (never a silent success snapshot of
the old document, ADR-0089), and recovery via a
working link afterwards.

## Decision

- New fictional fixture `nav-failure` (WF-17,
  manifest version 6, committed count 22 under
  the unchanged cap of 24): 11 steps — a typed
  draft, a link to a
  fixture-owned failure boundary fails with
  `navigation_failed` and the do-not-retry
  warning, the original heading and URL marker remain
  observable and the draft value is asserted
  unchanged, a form POST to the same
  failure boundary fails with
  `navigation_failed` and the
  completion-unknown warning, the draft value is
  asserted unchanged again, and a recovery link
  lands on the done page.
- The failure boundary is a `*.fail` fixture
  file: the corpus server drops the connection
  with no response, so the failure is
  deterministic and fixture-owned, never a
  fixed host port assumed dead; no external
  network, real site, or real account is
  involved. Whether a real server processed a
  submission is explicitly not claimed — the
  fixture locks the unknown-completion warning,
  not server behaviour.
- Baseline promoted from the CI benchmark
  scorecard of run 49609251307 at 9734093
  (11/11 steps, baseline-mismatch failures only;
  no local Rust run), reviewed as a diff, and
  verified green at the exact PR head; the run
  and capture commit are recorded in the PR
  body.
  Synthetic/fictional only; G-REAL HOLD.

## Consequences

- Navigation failure with draft retention and
  recovery is a first-class corpus outcome with
  the refusing layer named: the fetch/navigation
  layer (`navigation_failure`), never policy.
- Adding each further fixture remains a
  deliberate manifest + baseline decision under
  the pinned cap; exceeding 24 needs a new ADR.
- `PolicyEngine`, `NonceFramer`,
  `TaintFilterConfig`, and `DomEpoch` untouched;
  `redteam_security` append-only and untouched.
