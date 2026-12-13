# ADR-0080: Unified line-wrapping + verified-font oracle

Status: accepted (Gemini Neon 93/100 next slice, closes #102)
Date: 2026-12-13

## Context

Dot #99 residuals promoted by Gemini Neon: layout and
raster ran two line-breaking implementations despite
sharing `measure_text_width` (layout summed word+space
widths, never broke long words, ignored paragraphs;
raster measured whole candidates, broke over-wide words
by character), so multi-line hit-test geometry could
desynchronise from painted output. The Chromium oracle
waited only on `document.fonts.ready`, which resolves
even when the pinned `@font-face` src fails and Chromium
silently falls back to a host font — a false pass on the
≤2px gate that keeps Parley deferred. Kerning breadth
was one single-line fixture.

## Decision

1. **One line breaker.** `wrap_lines_with_measure` in
   compositor is the only implementation; raster paint
   calls it with its font, layout calls public
   `wrap_text_lines` (pinned font) and reserves
   `lines * line_height`. Min-content width is the
   widest single character, matching char-breaking of
   over-wide words (previously a long word pinned the
   leaf unwrapped: layout 2 lines vs paint 5).
2. **Verified pinned font, fail-closed.** The oracle
   probe explicitly `document.fonts.load`s the pinned
   family and reports `font_verified` only when the
   FontFace list is non-empty, all `loaded`, and
   `fonts.check` passes. Fixtures declaring `@font-face`
   error out when unverified; scorecards carry
   `font_verified` (null when no @font-face).
3. **Multi-line fixture.** `text_multiline` (28/16/14/
   12px wrapped columns, kern pairs + ffi ligature
   words) joins golden (23) and the structural oracle
   (16 fixtures), oracle copy with pinned @font-face.

## Consequences

- Oracle 16/16 pass locally (Chromium), worst delta
  1.109375px (text_kerning, unchanged), mean-of-means
  0.00844px, excepted 0; `text_multiline` delta 0.0px,
  `font_verified: true` on both @font-face fixtures.
  Parley stays deferred — the verified-font multi-line
  gate holds ≤2px.
- Painted width equals measured width only up to GSUB
  ligature substitution, still not applied (`ffi`
  paints as three glyphs); that residual is the
  1.11px kern-body delta, not a wrapping divergence.
- No existing golden/corpus baseline changed; only the
  new `text_multiline` baseline was added.
- Tests 608 -> 611.
