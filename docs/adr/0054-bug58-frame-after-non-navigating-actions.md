# ADR-0054: Present a fresh frame after non-navigating actions (issue #58)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #58

## Context

The tab_renderer's `PerformAction` handler sent `ActionResult`
+ `DomEpochAdvanced` without presenting a frame. The desktop
shell only replaces its pending frame on `FramePresented`, so
a successful non-navigating action (scroll-by, typing, click)
left stale pixels on screen. Human-input handlers already
presented after relayout; only the agent action path missed it.

## Decision

- In the `PerformAction` handler, after the epoch push,
  present the frame when the action succeeded and
  `triggered_navigation == false`. Navigation already
  presented its frame inside `navigate_to`, so presenting
  again would duplicate it. Failed actions present nothing.
- Placing this in the handler (not per-action) also covers
  `ScrollToNode` (#47 fix) and future non-navigating actions.

## Tests

- Tier 3 `scroll_by_action_presents_fresh_frame_for_new_epoch`
  (fails pre-fix: FramePresented timed out). Workspace
  190 → 191 tests, 0 warnings; redteam suite unchanged.
