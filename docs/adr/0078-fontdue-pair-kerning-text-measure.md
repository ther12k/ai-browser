# ADR-0078: Fontdue pair kerning + shared text measure

Status: accepted (Gemini sequence slice 4, closes #98)
Date: 2026-12-13

## Context

Gemini Neon (91/100 Conditional PASS on #86–#90)
ordered interim fontdue pair kerning plus text-heavy
oracle fixtures before any Parley adoption; Parley
(slice 5) is conditional on this slice failing the
≤2px structural oracle. The Parley spike measured the
unkerned advance sum 12.01px wider than Chromium on
`AVATAR Wave To Yo ffi office fluff — 1,234.56` at
16px (368.01 vs 356px), and layout measured text
leaves with a 0.55em average-char estimate, so layout
boxes, hit-testing, and paint disagreed with each
other and with Chromium on any text-sized box.

## Decision

1. **Pair kerning in measure and paint.**
   `kerned_text_width` sums glyph advances plus
   `fontdue::Font::horizontal_kern` for each adjacent
   pair; `draw_text_line` applies the same adjustment
   to the pen, so painted width equals measured width.
   Fontdue reads the `kern` table; for the pinned
   DejaVu Sans the GPOS `kern` feature (PairPos class
   adjustments) carries identical values (verified
   pair-by-pair: AV/VA −131, AT/TA −159, Wa −131,
   To −348, Yo −272 units), so this matches
   Chromium/HarfBuzz kerning without a hand-written
   GPOS parser. GSUB ligature substitution is still
   not applied (`ffi` paints as three glyphs) — that
   is the residual width delta.
2. **One shared text measure.** Public
   `compositor::raster::measure_text_width` (pinned
   font parsed once) replaces the 0.55em estimate for
   layout text leaves (intrinsic, min-content, wrap)
   and form-control label sizing. `size`/`cols`
   char-count sizing keeps the 0.55em average.
3. **Text-heavy oracle fixture.** `text_kerning`
   shrink-wrap boxes (28/16/12px, kern pairs, tags)
   join the structural oracle (15 fixtures). Its
   oracle copy loads the pinned font via `@font-face`
   so Chromium measures the same typeface on any
   runner; the probe copy gets a `<base href>` back
   to the fixture directory and measures after
   `document.fonts.ready`, never on fallback-font
   geometry.

## Consequences

- Kern fixture width 368.01 → 357.61px vs Chromium
  356.89px in the oracle (delta 1.11px ≤ 2px);
  text_kerning oracle max delta 1.11px, mean per
  side 0.087px. Parley is not needed for the ≤2px
  gate; slice 5 stays conditional/deferred.
- Golden (22) and corpus (8) baselines re-promoted
  explicitly: frame shas, text-box widths/heights
  (real measure; e.g. confirm-dialog text 38→19px
  height, one line), corpus still 8/8, 52/52 steps,
  score 100.
- Separator-space gap is the real DejaVu space
  advance (5.09px at 16px), not 8.8px estimate.
- Nothing loosens `PolicyEngine`, `NonceFramer`,
  `TaintFilter`, or epochs; no new dependency.
- Tests 603 -> 605.
