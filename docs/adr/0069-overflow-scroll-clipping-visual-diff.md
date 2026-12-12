# ADR-0069: Overflow/scroll clipping, scroll containers, verified visual diff

Status: accepted (PR5 of the layout/paint sequence)
Date: 2026-12-13

## Context

Overflow was one sticky boolean. `overflow-x: hidden`
could not be undone per axis, absolute descendants were
clipped by ancestors that were not their containing
block, text glyphs were never clipped at all (fills were
rect-intersected in layout, glyphs painted wherever they
landed), and there was exactly one scroll offset — the
document's (SPEC G15–G17). A button below the fold of a
scroll container could therefore report actionable, and
clipped-away text could paint over the page. Separately,
there was no way to compare two captured frames except
by eye (SPEC §4.3).

## Decision

1. **Per-axis overflow in `dom_css`.** `OverflowValue`
   (`Visible | Hidden | Clip | Scroll | Auto`) per axis
   `[x, y]`; shorthand takes one or two values,
   `overflow-x`/`overflow-y` are independent, invalid
   values keep the cascade winner. The CSS computed-value
   adjustment applies in `resolve_style`: a `visible`
   axis beside a non-`visible`/non-`clip` axis computes
   to `auto`, a `clip` axis beside one computes to
   `hidden`. Taffy mapping stays in `layout`
   (`Scroll`/`Auto` → taffy `Scroll`, `scrollbar_width:
   0.0`): no scrollbar is painted and none reserves
   layout space (deviation, see below).

2. **Paint effects, not a single clip.** `paint_order`
   carries a stack of per-owner effects (optional clip
   rect + scroll/sticky shift) down the tree. A fixed or
   top-layer box starts with an empty stack. An absolute
   box keeps only effects owned by an ancestor-or-self of
   its containing block — intermediate overflow/scroll/
   sticky ancestors between the containing block and the
   box neither clip nor shift it. Everyone else inherits
   the full stack. This one mechanism gives clip-escape,
   scroll-escape, and sticky-escape with the same rule.
   `transform`/`filter` are not parsed yet; when they
   land, they must retain a fixed descendant's effects
   (noted at the escape site).
   The clip rect is the padding box; a non-clipping axis
   expands to a huge finite range. The clip radius is
   the border radius reduced by the widest border width,
   applied only when both axes clip. `PaintItem` carries
   the unclipped `viewport_rect`, the clip intersection,
   and the full `clip_stack` (outermost first).
   Hit-testing, the actionability spatial index, and
   occlusion sampling share one point predicate over
   that stack: a point must lie inside every clip's
   rounded shape (the rasterizer's exact
   point-in-rounded-rect semantics), not merely inside
   the rectangular clip intersection — a corner the clip
   cut away neither paints, occludes, nor takes the
   pointer. The taint honesty check keeps working on
   the rectangular clipped geometry.

3. **Display-list clip ops.** `DisplayOp::PushClip` /
   `PopClip` in `compositor`. Paint order is layered, so
   a clipper's subtree is not contiguous in the list:
   the builder diffs each item's clip stack against the
   currently open stack (common prefix stays, the rest
   pops/pushes) and closes everything at the end. Stacks
   deeper than `MAX_CLIP_DEPTH` (64) collapse their
   outermost entries into one square intersection clip —
   rect-exact, only outer rounded corners are lost. The
   rasterizer validates balance, depth, and finite rects
   before painting (`UnbalancedClip`,
   `ClipDepthExceeded`) and clips fill, stroke, glyphs,
   faux-bold, and underline per pixel. Display-list
   geometry is now the unclipped rect; the raster clip
   does the clipping, which is what finally clips text
   (G16).

4. **Scroll containers.** `LayoutBox` gains `overflow`,
   `scroll_offset`, and `max_scroll_offset`. The max
   offset is hand-computed from scrollable-overflow
   extents (one post-order pass): a clipping child caps
   its contribution at its border box, fixed children
   contribute nothing, an absolute child contributes
   through its containing block only, and end padding is
   included. Offsets clamp to `[0, max]`; a non-finite
   or negative offset reads as zero (fail closed). The
   renderer owns `container_scroll` by agent id, prunes
   vanished containers on relayout, clears it on
   navigation to a different document, and applies it to
   snapshot, capture, and headed frames alike.
   A plain scrollable element has no semantic role, so
   the extractor gives it a synthetic agent id
   (`0x8000_0000 + arena index`) and role
   `GenericInteractive`, named by `aria-label` only —
   never descendant text, so clipped content cannot leak
   through the container's name. There is deliberately
   no `SemanticNode.scrollable` field: adding one would
   rewrite the append-only redteam node constructor.
   `GenericInteractive` is the signal; the renderer
   refuses a non-scrollable target with
   `NodeNotScrollable`.

5. **Agent and human scrolling.** New
   `AgentAction::ScrollContainer`, exposed by extending
   the existing `scroll` tool with `container_node_id`
   (both ids together is an error). Policy treats it
   like `ScrollToNode`: exempt from the non-interactive
   and non-actionable hard-denies, still hard-denied for
   password/unknown/disabled/fully-occluded targets,
   epoch and budget checks unchanged and first. The
   renderer re-checks (password, display-none chain,
   hidden, non-scrollable) and advances the epoch even
   at the bound, like `ScrollBy`. `ScrollToNode` reveals
   through scroll containers first — the containers that
   clip the target are exactly the scrollable owners in
   its clip stack, adjusted innermost to outermost with
   the paint list rebuilt between steps — then scrolls
   the document. Human wheel events now carry pointer
   coordinates; the renderer hit-tests and chains the
   scroll from the innermost container under the pointer
   outward, consuming per axis: a container takes only
   the part of each delta it can still move (a
   horizontal-only scroller takes no vertical delta, one
   reaching its edge mid-event takes only up to the
   edge), the unconsumed remainder of each axis carries
   to the next eligible ancestor, and whatever is left
   scrolls the document — a diagonal trackpad scroll is
   never partially dropped.

6. **Verified visual diff (thin hook).** Exact per-pixel
   diff in `compositor::visual_diff`, re-exported by
   `diff_harness`, with a metadata-only report (identical,
   differing/total pixels, ratio, max channel delta,
   diff bbox, SHA-256 of both inputs) and fail-closed
   errors (dimension mismatch, over-cap, decode failed).
   `agent_visual_verify --compare <png>` prints it
   without changing the gate verdict. In `ai_bridge`,
   `VerifiedFrame` has private fields and one
   constructor, `from_capture(CapturedFramePng)`, which
   re-verifies size cap, SHA-256, decodability, and
   declared-vs-decoded dimensions;
   `GatedTabClient::capture_verified_frame_png` binds it
   to the existing gated capture path
   (`PolicyEngine::evaluate_capture` + `DomEpoch` +
   taint gate). No arbitrary bytes become a verified
   frame in `ai_bridge`, no page text enters the report,
   and no new LLM tool is added. Both epochs are
   reported and may differ. To keep wgpu out of the
   bridge, `compositor`'s GPU/SHM/SOM surface is behind
   a `gpu` feature, opted into only by `browser_shell`
   and `tab_renderer`.

## Deviations and limits

- No painted scrollbar and no scrollbar layout space;
  `overflow: scroll` and `auto` behave identically.
- Clip radius is an approximation (widest border width,
  both-axes only); one-axis clips are square, and past
  64 nested clippers the outermost clips merge square.
- Negative-direction overflow (content above/left of
  the padding box) is unreachable by scrolling in this
  LTR clamp model.
- Human wheel ancestor-walk: an absolute overlay that
  escapes a container but paints over it still scrolls
  that container, because the hit box's DOM ancestors
  include it. Agent scrolling is exact (clip stack).
- Sticky threshold now measures from the nearest
  scroll-container clip top when one exists.
- Synthetic scroll-container ids are stable for the
  document's lifetime (arena index), not across
  navigations; the snapshot epoch rules still apply.

## Consequences

Golden fixtures `overflow_clip` and `scroll_container`
pin the new geometry, snapshot, and raster. Existing
baselines are unchanged: no existing fixture used
overflow, and unclipped paint geometry is identical.
Workspace tests: see CHANGELOG entry for this PR.
