# ADR-0114: Workflow corpus C1 spa-handoff fixture

**Status:** Accepted
**Refs:** #152 (not closed — further C1 fixture
nav-failure remains a later slice)

## Context

ADR-0110 catalogued WF-01..WF-12, ADR-0111 added
WF-13 `login-post`, ADR-0112 added WF-14
`form-validation`, and ADR-0113 added WF-15
`form-review` under the pinned 24-fixture cap
(committed count 20). `spa-history` (WF-05) locks
pushState/replaceState/popstate route rendering,
but no committed fixture proved the SPA draft
handoff workflow: a value typed on one route
carried through history state to the next route,
restored exactly on history back, re-rendered on
forward, and replaced — not stale — after an edit.

## Decision

- New fictional fixture `spa-handoff` (WF-16,
  manifest version 5, committed count 21 under
  the unchanged cap of 24): 28 steps — an empty
  draft shows the in-page `draft required` error
  with the URL label unchanged; a typed draft is
  handed to a
  `pushState` route through history state and
  rendered exactly there with the input cleared
  (asserted via the input's actual value, so
  mere retention cannot satisfy the step);
  history back restores the exact draft from the
  draft entry state (input value asserted);
  forward re-renders the handoff from state;
  back again, editing the draft, and handing off
  again renders the distinct updated value,
  which is then traversed back and forward again
  with the input value asserted at each stop,
  and the old handoff asserted absent, so stale
  state cannot satisfy the step; readonly typing
  is policy-refused
  (`policy_refusal`) and the rendered reference
  value proves it was not mutated; a final
  local link lands on the done page.
- The handoff under test is same-document page
  script plus history state. No server-side
  session, cross-document state transfer, or
  storage persistence is claimed.
- Baseline promoted from the CI benchmark
  scorecard (no local Rust run) and reviewed as a
  diff; promotion evidence is recorded in the PR.
  Synthetic/fictional only; G-REAL HOLD.

## Consequences

- Draft handoff across SPA routes is a
  first-class corpus outcome with the refusing
  layer named: `PolicyEngine` for readonly
  typing, page script + history state for the
  handoff/restore rendering.
- Adding each further C1 fixture remains a
  deliberate manifest + baseline decision under
  the pinned cap; exceeding 24 needs a new ADR.
- `PolicyEngine`, `NonceFramer`,
  `TaintFilterConfig`, and `DomEpoch` untouched;
  `redteam_security` append-only and untouched.
