# ADR-0083: Aligned scroll-into-view, release p95, final-frame verification

Status: accepted (closes #108)
Date: 2026-12-14

## Context

The agent could reveal a node only with the minimal
nearest-edge `ScrollToNode` (via the `scroll` tool):
no way to center a target in its scroll containers or
align it to an edge, as DOM `scrollIntoView({block,
inline})` allows. The corpus benchmark reported
capture/hit-test latency p95 without saying which build
profile produced the numbers or how many samples they
came from, and CI ran it only in debug. The final
verified capture was checked piecemeal (provenance
viewport, sampled-hash determinism, baseline sha), but
no single gated scorecard field stated that the final
frame was visually verified against the final snapshot.

## Decision

1. **Aligned scroll-into-view.** New IPC action
   `AgentAction::ScrollIntoView { node_id, block,
   inline }` with `ScrollAlignment`
   (`start|center|end|nearest`, default `nearest`) and a
   new subagent tool `scroll_into_view`; the existing
   `scroll` tool / `ScrollToNode` are unchanged. Policy
   parity with `ScrollToNode`: password hard-deny,
   unknown/stale-epoch deny, occluded/non-actionable
   allowed (revealing is the point), epoch-pair bound,
   auto-allow. The renderer shares one branch for both
   actions (password/display-none/hidden refusals,
   fixed-subtree no-op, no focus change) and aligns
   through nested scroll containers innermost-first,
   then the document; `nearest` reproduces the previous
   minimal reveal exactly, explicit alignments move even
   an already-visible target.
2. **Corpus.** New `scroll_into_view` step kind (typed
   alignment; unknown spellings refuse at parse) and an
   `expect_node` `visible` assertion. New
   `scroll-into-view` fixture: password scroll refused
   by policy, center alignment through nested containers
   and end alignment in the document, each followed by
   actionable+visible+unfocused expectations. Its
   baseline was promoted only via the explicit
   `--promote-baseline` flag and reviewed; existing
   baselines are unchanged.
3. **Release p95.** Every scorecard and the report
   summary carry `build_profile` (`debug`/`release` via
   `cfg!(debug_assertions)`) and `latency_sample_count`
   (configured in the summary, actually taken per
   fixture). CI additionally builds release
   `browser_shell`+`tab_renderer` and runs the corpus
   benchmark as a gate under `build_profile=release`;
   p95 values are reported, never threshold-gated, and
   the debug gate is retained. Profile/sample fields are
   not part of the baseline: one baseline gates both
   profiles.
4. **Final-frame visual verification.** Scorecards carry
   gated `final_frame_verified`: provenance present,
   frame+provenance epoch pair equal to the final
   snapshot's, provenance viewport equal to the task
   viewport, and every deterministic sampled recapture
   reproducing the final frame hash.
   `compare_to_baseline` fails when it is false or
   mismatches the baseline, on top of the existing final
   frame sha256 equality; promotion requires it too.
   Baselines promoted before the field existed read it
   as `true` (same verified capture path), so they need
   no rewrite; a hand-edited `false` mismatches and
   fails. Nothing is weakened.

## Consequences

- Corpus: 11/11 fixtures (see evidence for steps/score);
  release benchmark reports p95 under
  `build_profile=release` in CI and locally.
- Residuals: no smooth-scroll behavior option (instant
  only, like the rest of the engine); alignment assumes
  horizontal writing mode (block=vertical, inline=
  horizontal); a target larger than its clip aligns by
  the same start/center/end formulas (center overflows
  both edges); latency p95 remains informational.
