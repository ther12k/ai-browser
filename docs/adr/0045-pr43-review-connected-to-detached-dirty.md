# ADR-0045: Connected-to-detached move marks the DOM dirty (PR #43 review)

- Status: Accepted (implementation complete, Dot review of PR #43,
  2026-12-12, 84/100)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved —
  review-loop fix)
- Related: PR #43 (PR 7, Tasks 37–40) / Dot review, comment
  https://github.com/ther12k/ai-browser/pull/43#issuecomment-7643338648;
  ADR-0028, ADR-0029, ADR-0030

## Context

Dot's review of PR #43 (head `7885f0f`, Score: 84/100) found one
issue in the new modern-mutation bindings:

- P2: moving a connected node into a detached subtree did not
  mark the live DOM dirty. `before` / `after` / `prepend` /
  `replaceWith` / `append` / `replaceChildren` checked only
  whether the destination was connected, but the dom_css helpers
  still remove the incoming node from its old parent — so a move
  from the live tree into a detached container changed the live
  tree while the runtime reported no mutation and `DomEpoch`
  never advanced.

## Decision

- Each of the six bindings captures connectivity BEFORE the move
  for both sides — the target/parent element and the incoming
  node (`replaceChildren` checks its optional new child) — and
  marks the DOM dirty on a real change when either side affects
  the live tree (`affects_live`).
- Detached-to-detached moves keep the existing no-dirty
  behavior, and helper no-ops (self, cycle, already-in-place)
  still never mark dirty.
- Binding comments updated to state the either-side rule.

## Tests

- Tier 1 regression
  `moving_connected_node_into_detached_subtree_marks_dom_dirty`:
  for each of the six bindings, a connected `#a` is moved into a
  detached container (detached parent with anchor for
  `before` / `after` / `replaceWith`); the move must mark
  `dom_mutated` and `#a` must leave the live tree. A
  detached-to-detached `append` stays clean. Verified FAIL
  pre-fix, PASS after. Workspace 151 tests, 0 warnings.

## Consequences

- `DomEpoch` now advances for every mutation that changes the
  live tree through the modern mutation APIs, including moves
  whose destination is detached. No change to PolicyEngine,
  NonceFramer, TaintFilterConfig, or crate isolation.
