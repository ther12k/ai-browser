# ADR-0076: Oracle, raster-form, and subprocess integrity

Status: accepted (step 2 of the Gemini sequence, after PR #93)
Date: 2026-12-13

## Context

Gemini Neon review of #86–#90 (91/100, Conditional PASS)
flagged a visual-gate integrity gap: the corpus reported
`png_diff_percent` up to 17.6563% (search-results) beside
score 100 with no explanation, form-clipping tests (#89)
verified display-list ops rather than rasterized pixels,
the Chromium oracle (#87) only cleaned up its process
group on failure paths, a descendant-liveness test read
`/proc` unconditionally under `cfg(unix)`, and the oracle
summary's `mean_delta_px` did not say what it averaged.
The review packet also omitted actual p95 numbers.

## Decisions

1. **The PNG metric is named for what it measures.**
   `png_diff_percent` is renamed
   `initial_to_final_png_change_percent` in the scorecard,
   the committed baselines, and this ADR series: it is the
   percent of pixels that changed between a fixture's
   initial frame and its final frame — how much the task
   itself visibly changed the page. It is not a diff
   against the baseline or Chromium, so 17.6563% at score
   100 is consistent: search-results replaces most of the
   page, and the value is gated by exact comparison
   (±0.01) to the recorded baseline. Baselines written
   under the old name still deserialize (serde alias).
   Values outside 0..=100 (including the -1.0
   could-not-compute sentinel, now also an explicit
   failure) fail the gate outright on either side.

2. **Form clipping is proven in pixels, on all four
   sides.** A raster test renders an over-wide text-input
   value, an over-wide centered submit label, and an
   overflowing textarea, each inset from every frame
   edge, and asserts no glyph pixel lands outside the
   border box on the left, right, top, or bottom while
   glyphs still paint inside the content box — the
   rasterizer honouring the #89 PushClip, not just the
   op existing. (Fix loop 1, Dot 89: the first version
   only checked the right side.)

3. **Oracle subprocess cleanup runs on every path.**
   `run_chromium_with_limits` kills the process group,
   reaps the leader (bounded), and confirms both reader
   threads finished (bounded) after success as well as
   failure: a leader that exits cleanly can leave
   descendants with closed pipes that would otherwise
   leak. Cleanup failure is fail-closed even when the
   run succeeded; on failure the original error is kept
   and the cleanup error appended. Cleanup success is
   never reported on the kill signal alone (fix loop 1,
   Dot 89 P2-01): the leader must be reaped (bounded,
   wait errors fail) and the whole process group then
   verified gone via `kill -0 -- -pgid` (bounded);
   a group still alive, or one whose death cannot be
   verified, is a cleanup error.

4. **`/proc` is Linux-only, and a failed probe is not
   proof of death.** The descendant-liveness probe uses
   `/proc/<pid>` under `cfg(target_os = "linux")` and
   `kill -0` on other Unixes. Only ESRCH ("No such
   process") / NotFound counts as gone; EPERM or any
   other probe failure is unknown and fails closed
   (fix loop 1, Dot 89 P3).

5. **Mean-delta fields say what they average.** The
   per-fixture field is `mean_per_side_delta_px` (mean
   absolute delta per box side over that fixture's
   elements); the summary field is
   `mean_of_fixture_mean_per_side_delta_px` (unweighted
   mean of the per-fixture means — each fixture counts
   once, not a pooled per-side mean).

## Consequences

- Scorecard/baseline JSON field names change; values do
  not. No baseline promotion was needed (rename only,
  old name readable).
- Review packets for this sequence carry actual capture
  and hit-test p95 numbers per fixture, not just ranges.
- No invariant is weakened; thresholds are unchanged.
