# ADR-0068: Occlusion-aware hit-testing bound to DomEpoch

Status: accepted (PR4 of the layout/paint sequence)
Date: 2026-12-12

## Context

Hit-testing conflated two different facts into one flag:
`paints_opaque_surface = blocks_pointer_events =
interactive || in_top_layer`. A plain overlay `<div>` —
the standard modal/backdrop shape — therefore neither
occluded nor blocked: a button under a modal div stayed
`Visible` in the snapshot and the agent's click passed
straight through it (SPEC G12). The renderer's click
check sampled only the target's centre, only against
interactive boxes, checked width but not height, and
treated "no hit" as "not occluded, proceed".
TypeText/SelectOption/Focus had no occlusion check at
all, and the renderer never checked disabled/visibility
itself, trusting policy upstream (SPEC G13). `LayoutTree`
gained its epoch in PR3 (ADR-0067) precisely so this
check could bind to the epoch the agent observed.

## Decision

1. **Two surfaces, separated.** `paints_opaque_surface`
   (visual occlusion) is true when the composited surface
   alpha reaches `OPAQUE_SURFACE_MIN_ALPHA` (0.95):
   authored `background-color` alpha × effective opacity,
   or a default-filled control / replaced element
   (img/canvas/video) / top-layer box at full opacity.
   An authored translucent background replaces the
   default control fill, so its alpha is the surface
   alpha. Text alone is never opaque. A link has no
   default fill and is not opaque by itself.
   `blocks_pointer_events` (hit-testing) is true for
   every painted box whose `pointer-events` is not
   `none` and which is not `visibility: hidden` —
   transparent and `opacity: 0` overlays block, exactly
   as in a real browser. `classify_visibility` occludes
   only on opaque surfaces, so a translucent overlay
   leaves the target visible in the snapshot while
   actionability refuses the click.
2. **`pointer-events` parses in `dom_css`** (`auto|none`,
   inherited, explicit `auto` re-enables under a `none`
   ancestor, text nodes inherit). SVG-only values are
   invalid and keep the cascade winner; no SVG geometry
   is laid out to hit-test against.
3. **One hit-test semantics.** `hit_test_topmost`
   returns the topmost pointer-blocking box in actual
   paint order and replaces `hit_test_point` everywhere
   (agent and human). Human clicks resolve the hit to
   its nearest interactive ancestor (span/text inside a
   button activates the button); a hit with no
   interactive ancestor, or on a disabled control, does
   nothing — the overlay swallows the click.
4. **`layout::actionability::check_actionability`** is
   the single fail-safe check, bound to `tree.epoch`:
   stale epoch aborts before any geometry is trusted
   (no blind retry, no "epoch 0 means ignore"); missing
   target, NaN geometry, absence from the paint list,
   and no-hit all refuse. It distinguishes `Hidden`
   (display/visibility/aria, or opacity below the taint
   floor from the same `TaintFilterConfig`), `Disabled`,
   `NotInteractive`, `ZeroArea` (both axes), `Offscreen`,
   `Clipped` (overflow ancestor emptied the rect), and
   `Occluded`. The click point is deterministic —
   centre, four 15%-inset quadrants, edge midpoints —
   and counts only when the topmost hit there is the
   target or a descendant, so a partially covered target
   stays clickable at a genuinely visible point.
5. **IPC contract.** `SemanticNode` gains `actionable`
   (at the snapshot epoch; non-interactive always false;
   a snapshot epoch that does not match the layout epoch
   fails closed) and `occluded_by: Option<AgentNodeId>`
   — an id only, never a name or page text, which would
   bypass `TaintedText`/`NonceFramer`. A plain overlay
   div has no agent id, so `occluded_by` is `None` there
   while `actionable` is still false. `ActionError`
   gains `NodeHidden`/`NodeDisabled`/`NodeClipped`.
   Postcard is not forward-compatible across mixed
   binary versions; both processes build from this
   workspace. Diff comparison and snapshot truncation
   account for the new fields, so an overlay appearing
   surfaces as an updated node.
6. **Policy tightens, never loosens.**
   `!actionable` hard-denies Click/TypeText/
   SelectOption/Focus before IPC. Partially occluded
   but actionable keeps the existing confirmation.
   ScrollToNode stays allowed for a non-actionable node
   (its purpose is to make the node visible), while the
   pre-existing password/unknown/disabled/fully-occluded
   denials still apply to it. Epoch, budget, approval
   keys, high-impact, and cross-origin checks are
   unchanged; framing shows `actionable=` /
   `occluded_by=#id` as our metadata, inside the
   existing nonce delimiters.
7. **Renderer defense-in-depth.** `execute_action`
   re-runs `check_actionability` at the expected epoch
   for Click/TypeText/SelectOption/Focus and maps the
   result to `ActionError`; clicks re-hit-test the
   verified point as a final guard. Password and
   non-left-button rejections keep their precedence.
   ScrollToNode refuses display-none (own or ancestor)
   and hidden targets instead of scrolling to a stale
   box, and does not scroll for fixed/top-layer targets
   already in viewport space.
8. **Snapshot actionability work is bounded by
   `max_nodes`.** The node limit caps snapshot output,
   so it also caps the analysis that runs before
   truncation: extraction collects interactive entries
   as non-actionable placeholders, then verifies them
   under a work budget of 256 units per `max_nodes`
   node (`ACTIONABILITY_WORK_UNITS_PER_SNAPSHOT_NODE`).
   One unit is one analysis step — a check's base cost,
   one ancestor edge walked, or one paint item examined
   by a hit test — so total snapshot actionability work
   is at most `max_nodes * 256` units plus building the
   shared hit-test index, never interactive-nodes ×
   paint-list. The index is built once per snapshot
   (one linear paint-list scan; each pointer-blocking,
   viewport-intersecting item enters at most 32 grid
   cells, viewport-spanning items go to a short
   always-examined list, so index memory is linear in
   the paint list) and returns exactly the topmost hit
   the linear scan returns. Targets verify in the order
   truncation values them — visible, then partially
   occluded, then the rest, document order within a
   tier — so an offscreen tail cannot starve visible
   controls. When the budget is exhausted, remaining
   entries are unverified: they stay non-actionable
   with `occluded_by: None` (no blocker is claimed for
   a check that did not complete), and policy therefore
   hard-denies acting on them. The single-target
   dispatch re-check in decision 7 is unbudgeted and
   exact; the budget only limits how much of a large
   document one snapshot verifies.

## Deviations (known, recorded)

- Hit-testing is rectangular: `border-radius` corners
  remain clickable. No hover/drag, no free-coordinate
  agent clicks (still node-id addressed), no
  iframe/shadow DOM (the engine has neither).
- Edge-midpoint candidates inset just inside the border
  so an abutting sibling cannot win the shared edge;
  centre/quadrant order is the SPEC stencil.
- A `pointer-events: none` overlay with an opaque
  background still marks the target fully occluded for
  the snapshot (it genuinely hides it), even though
  actionability would let a click through; policy then
  denies because the node is absent. Seeing is required
  for acting, not merely landing the click.
- Snapshot actionability analysis is bounded by the
  `max_nodes`-derived work budget in decision 8; on a
  document with more interactive targets than the
  budget verifies, the unverified tail is
  non-actionable in that snapshot (scrolling or a
  larger `max_nodes` snapshot is the remedy), never
  optimistically actionable.
- Real pages with decorative `pointer-events: auto`
  overlays (hero gradients) will make covered controls
  non-actionable. That is correct browser behaviour;
  the agent's remedy is ScrollToNode/confirmation, not
  a silent loosening.

## Consequences

- An overlay div — opaque, transparent, or `opacity: 0`
  — now occludes and/or blocks agent actions exactly as
  it blocks a human; the G12/G13 click-through is closed
  at snapshot, policy, dispatch, and renderer layers.
- Taint thresholds, NonceFramer, PolicyEngine budgets/
  approvals, and DomEpoch optimistic concurrency are
  unchanged in strength; every change is a tightening.
- Golden fixture `occlusion` gates the behaviour, and
  the golden snapshot text now carries
  `actionable`/`occluded_by`, so existing baselines were
  promoted for that format change (geometry and raster
  digests unchanged).
- PR5 consumes the same clipped rects for overflow/
  scroll clipping; actionability already distinguishes
  `Clipped` from `Offscreen` for it.

## Alternatives

- Keeping centre-only hit-testing with a wider blocker
  set: rejected — a partially covered target whose
  centre is covered but whose edge is visible is
  clickable by a human, and a centre-only check both
  over-refuses there and under-refuses when only the
  centre is covered in the old interactive-only set.
- Putting the blocker's name in the snapshot for model
  reasoning: rejected — that is page text and would
  bypass `TaintedText`/`NonceFramer`; the id plus the
  blocker's own snapshot node (when it has one) is
  enough.
- Trusting policy and skipping the renderer re-check:
  rejected — defense-in-depth is the established
  contract (ADR-0003); the renderer is the last gate
  before mutation and must verify at dispatch epoch.
