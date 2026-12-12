# ADR-0066: Taffy layout bridge + CSS box model contract

Status: accepted (PR2 of the layout/paint sequence)
Date: 2026-12-12

## Context

Taffy was already the layout engine, but only a subset of
the computed style reached it, and one default was wrong:
`box_sizing` was never set, so taffy's `BorderBox` default
silently replaced the CSS initial `content-box`
(`width:60%;padding:20px` laid out 768px instead of 808px
in a 1280px viewport, and the `box_model` golden baseline
enshrined the deviation). Flexbox stopped at
`flex-direction` + `gap`; there were no border widths, no
`min/max-height`, no UA display defaults (every element
was `block`, including `a`/`span`/`head`), `display:inline`
and `inline-flex` were reported Supported but applied as
block, `display:grid` was reported Supported and silently
became block, and negative margins were dropped. Inline
formatting did not exist: text and inline elements stacked
vertically as block leaves.

## Decision

1. **Parsing stays in `dom_css`, mapping stays in
   `layout`.** New `ParsedStyle` fields (box-sizing, border
   widths/color, min/max-height, flex-wrap/flow,
   justify/align longhands, flex-grow/shrink/basis,
   row/column gap) are parsed and cascaded in
   `dom_css::style_parser`; `layout::to_taffy_style` is the
   only taffy mapping. `dom_css` does not depend on taffy.
   A property is Supported only if it is both parsed and
   applied; known-but-unimplemented display types
   (`grid`, `table*`, `contents`, `list-item`) are
   Unsupported diagnostics, never approximated as block.
   Invalid values keep the earlier cascade winner.
2. **`box_sizing` is always set explicitly** from the CSS
   computed value (initial `content-box`). The same holds
   for every other parsed property: taffy defaults are
   never relied on where CSS defines the initial value.
3. **Minimal UA display defaults**: `none` for
   head/title/meta/link/style/script/base/noscript,
   `inline` for a/span/em/strong/small/label/code and
   friends, `inline-block` for
   button/input/select/textarea/img/video/canvas, `block`
   otherwise. This is deliberately not a UA stylesheet:
   no body margin, heading sizes, or paragraph margins
   (separate decision; fixtures write explicit resets).
   The `hidden` attribute still wins over author
   `display` — a taint-safety behaviour, kept knowingly.
4. **Inline-level layout via anonymous line containers.**
   Taffy has no inline formatting context, so runs of
   inline-level children of a block container are wrapped
   in an anonymous wrapping row-flex box
   (`align_items: flex-start`, justify from the
   container's `text-align`). Inline-level boxes do not
   shrink (they wrap); text leaves shrink and wrap
   (min-content = longest word). Non-replaced `inline`
   ignores width/height and vertical margins.
   `display:none` does not break a run; absolutely
   positioned children do. Absolute origins accumulate
   through the taffy parent chain (memoized), because
   line containers exist only there — this also keeps
   reparented nodes correct (#59).
5. **Box geometry is exposed, not recomputed.**
   `LayoutBox` gains `padding_box`, `content_box`,
   `border_widths`, and `doc_order` (preorder index, for
   deterministic paint order in PR3), filled from
   taffy's resolved border/padding rects in the single
   production constructor and the test `base_box`.
6. **CSS borders paint.** Uniform widths stroke the
   border box; non-uniform widths paint per-side fills;
   `border-color` defaults to `currentColor`; a CSS
   border replaces the default control outline.

## Deviations (known, recorded)

- Border style is stored per side as an enabled flag
  (Dot PR #79 P2): the initial style is `none`, so
  `border-width` alone lays out and paints as zero, and a
  width override after `border: none` stays borderless
  until `border-style` enables it. Non-solid styles paint
  solid. `border-color` stores one color (first of a 1–4
  list) for all sides.
- `flex-basis: content` maps to taffy `Dimension::Auto`
  (taffy 0.7 has no pure content basis); identical when
  width/height are auto, the common case.
- No baseline alignment between inline-level boxes
  (line containers align flex-start); an inline box
  containing block children is blockified instead of
  splitting; vertical padding on inline boxes affects
  layout (CSS paints it without affecting line height).
- `align-content: baseline` maps to flex-start (taffy
  has no baseline content distribution). `order`,
  grid, table, float, and `aspect-ratio` remain
  Unsupported with diagnostics.
- Text metrics stay the 0.55em estimate; single-line
  text leaves do not re-wrap at paint time when real
  glyphs exceed the estimate.

## Consequences

- Geometry shifts wherever width/max-width meets padding
  or border (content-box), and wherever inline content
  now flows instead of stacking. Golden baselines were
  promoted per fixture with the content-box arithmetic
  reviewed (see the `test(golden)` commit); new fixtures
  `flex_core`, `inline_block`, `box_sizing` gate the new
  behaviour. Snapshot bounds for links/labels/text now
  shrink-wrap their content.
- No IPC, policy, nonce, taint, or epoch contract
  changes: `ipc_proto`, `ai_bridge`, and the compositor
  are untouched, and the display list keeps the same
  taint gate as the snapshot.
- PR3 (positioning/stacking) builds on `doc_order` and
  the taffy-chain origin; PR4/PR5 consume
  `padding_box`/`content_box` for clip geometry.

## Alternatives

- Writing a real inline formatting context outside taffy
  (line breaking, baselines, floats): rejected for PR2 —
  the line-container wrapper gives wrap + alignment with
  the existing solver and measure function.
- Keeping border-box as the engine default and treating
  `box-sizing: content-box` as the opt-in: rejected —
  pages are authored against the CSS initial value;
  the old golden baselines were the deviation, not the
  spec.
