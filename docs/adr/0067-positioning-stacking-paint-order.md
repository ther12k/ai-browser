# ADR-0067: Positioning, stacking contexts, deterministic paint order

Status: accepted (PR3 of the layout/paint sequence)
Date: 2026-12-12

## Context

`position` parsed but did not move boxes: `top/right/
bottom/left/inset` were not parsed at all, so absolute and
fixed boxes sat at their static-ish taffy position and
relative boxes never shifted. Fixed was a per-box paint
flag, so descendants of a fixed box still scrolled away.
Stacking contexts came only from top-layer, opacity, or
positioned z-index (fixed/sticky, flex-item z-index, and
`isolation` were missing). Paint order was four buckets
with z-only sorting: in-flow block and inline content
shared a bucket, ties relied on gather order, and a
top-layer box nested inside a top-layer box was silently
dropped. `visibility` was not inherited, so text under
`visibility: hidden` could paint and snapshot as its own
visible box. `LayoutTree` carried no epoch, so later
actionability work could not bind hit-testing to the
observed epoch at the layout level.

A characterization probe against taffy 0.7.7 (run before
the mapping was written) established: an absolutely
positioned box anchors to its immediate parent's padding
box — not the CSS containing block — with percentage
insets resolving against that padding box; relative
offsets already implement the LTR rule (left beats right,
top beats bottom); both-insets with auto size stretches;
and taffy's static position for an auto inset axis matches
the CSS static position (including flex alignment).

## Decision

1. **Parsing stays in `dom_css`.** `inset` longhands and
   shorthand (signed lengths, percentages kept unresolved
   for containing-block resolution, `auto` resets),
   `isolation: isolate|auto`, and `visibility` as
   `Option<VisibilityValue>`: undeclared inherits, an
   explicit `visible` descendant re-shows under a hidden
   ancestor (real CSS semantics), `collapse` hides outside
   table internals. `ResolvedStyle::visibility_hidden` is
   the effective value the taint filter and paint consume;
   text nodes inherit it, closing the hidden-text leak
   without weakening any taint threshold. Invalid values
   keep the cascade winner.
2. **Containing block by reparenting in the taffy tree.**
   Because taffy anchors absolute boxes to the immediate
   parent, abs/fixed taffy nodes are moved onto their CSS
   containing block before the final layout: nearest
   positioned ancestor (its padding box), the root
   (initial containing block), or the root for fixed (the
   viewport). Inset, percentage inset/size, and
   both-insets stretch then resolve against the containing
   block inside the solver. A probe layout first records
   the static position of boxes with an auto inset axis;
   that axis is restored after reparenting, so
   `position:absolute; top:10px` keeps its static left.
   Boxes under `display: none` are never reparented.
   `LayoutBox::containing_block` records the result
   (`None` = viewport for fixed) for PR5 clip-escape.
3. **Fixed/top-layer subtrees are viewport space.**
   `in_fixed_subtree` is per-subtree: border boxes are
   stored in viewport coordinates and paint does not
   subtract scroll for any descendant. Fixed/top-layer
   paint resets ancestor clip and accumulated paint
   offset. The top-layer dialog keeps its established
   centred 420×240 placement, reached through the same
   rebase shift so its descendants follow it.
4. **Stacking-context rules for the supported subset:**
   root/top-layer, fixed/sticky always, positioned with
   z-index, flex item with z-index (even static),
   own `opacity < 1`, `isolation: isolate`. Ancestor
   opacity does not contextualize ordinary descendants;
   the ancestor-multiplied effective opacity remains a
   visibility input only. Stack level resolves
   independently of context creation: the layout box
   stores z-index only where it applies (positioned
   boxes and static flex items), so a static non-flex
   opacity/isolation context sorts at level 0.
   Transform/filter/will-change are not parsed and create
   no context; adding those properties must add rules.
5. **Layered deterministic paint order.** Inside each
   context: root, negative-z child contexts, in-flow
   blocks, in-flow inline-level, positioned z-auto/0,
   positive-z child contexts. Sort keys are explicit
   `(layer, z, doc_order)`; `PaintItem` carries `layer`
   and `doc_order`. Positioned z-auto boxes paint as
   pseudo-units (in-flow descendants inside the unit,
   context descendants escape to the ancestor context's
   layers). Top-layer boxes paint after all normal
   contexts in document order; nested top-layer boxes
   paint inside their top-layer ancestor. The paint list
   remains the single order source for snapshot, display
   list, raster, and hit-testing.
6. **Sticky is minimal:** `position: sticky; top: N`
   clamps the painted rect at the threshold, bounded by
   the parent's bottom edge, shifting the subtree. Layout
   itself is in-flow (insets stay out of taffy). No
   horizontal/bottom sticky.
7. **`LayoutTree::epoch`** records the epoch the layout
   was computed from (`DomEpoch(0)` for the epoch-less
   entry point), preparing PR4 actionability binding. No
   consumer yet; no IPC, policy, nonce, or taint contract
   changes in this PR.

## Deviations (known, recorded)

- Static position on an auto inset axis comes from
  taffy's probe layout; it matches CSS for block and flex
  parents in characterization, but exotic cases (abs box
  inside a line container's anonymous wrapper, margin
  collapsing interactions) follow taffy's approximation.
- A top-layer dialog still occupies flow space in taffy
  layout (siblings do not close up) and keeps the
  hardcoded centred 420×240 size regardless of authored
  size; only its origin/subtree rebase changed.
- Sticky percentage `top` resolves against parent height
  at layout time; sticky inside a scroll container waits
  for PR5 (there is one document scroll offset today).
- `z-index` on a static non-flex box is ignored, per CSS;
  grid-item z-index does not exist (no grid).
- Overflow clipping still clips absolute descendants
  whose containing block is outside the clipper; PR5
  fixes clip-escape using `containing_block`.

## Consequences

- Positioned pages lay out where CSS says: badges anchor
  to cards, fixed bars stay put under scroll with their
  children, modal dialogs centre with their content.
- Snapshot bounds for fixed/sticky boxes are the painted
  viewport rects, so policy/SOM see what capture shows.
- Text under `visibility: hidden` no longer reaches the
  snapshot or capture; an explicitly `visible` descendant
  does, because it genuinely paints. This is a security
  tightening, called out in the changelog.
- Golden fixtures `positioning` and `stacking` gate the
  new behaviour; existing baselines were unchanged (no
  promotion), including `hidden_tainted`.
- PR4 consumes `LayoutTree::epoch` and the deterministic
  paint list for occlusion-aware actionability; PR5
  consumes `containing_block` for clip-escape.

## Alternatives

- Correcting absolute geometry after layout (shift by
  containing-block delta): rejected — percentage size,
  percentage inset, and both-insets stretch would each
  need manual size correction, and descendants'
  percentages would need relayout. Reparenting lets the
  solver resolve all of it against the right box.
- Two-pass inset rewriting (convert insets to px against
  the containing block, keep DOM parent): rejected for
  the same sizing reasons, plus nested fixed/absolute
  shift bookkeeping that reparenting makes unnecessary.
- Forking or patching taffy for containing-block
  semantics: rejected; reparenting is a contained adapter
  behaviour with characterization tests pinning it.
