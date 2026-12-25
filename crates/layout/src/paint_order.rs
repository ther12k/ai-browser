use crate::style_parser::{OverflowValue, Rgba, TextAlignValue};
use crate::taint_filter::ComputedVisualStyle;
use ipc_proto::types::{
    AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SemanticRole, VisibilityState,
};
use std::rc::Rc;

/// Minimum composited alpha for a painted surface to count
/// as visually opaque (PR4): `background alpha *
/// effective opacity >= 0.95` occludes what is beneath;
/// below it the surface is translucent — it does not hide
/// the target from the snapshot, but it still blocks
/// pointer events like a real browser overlay.
pub const OPAQUE_SURFACE_MIN_ALPHA: f32 = 0.95;

/// Paint-only style resolved from CSS for the display-list
/// builder (PR #73): own background (not the effective/
/// inherited one), corner radius, and inherited text
/// properties. Kept separate from `ComputedVisualStyle`
/// (the taint filter's input) so the honesty checks keep
/// their exact existing shape.
#[derive(Debug, Clone, Copy)]
pub struct PaintStyle {
    pub background_color: Option<Rgba>,
    /// See `ParsedStyle::background_from_ua_seed`.
    pub background_from_ua_seed: bool,
    /// CSS `border-color`; `None` = `currentColor` at paint.
    pub border_color: Option<Rgba>,
    pub border_radius_px: f32,
    pub text_align: TextAlignValue,
    pub bold: bool,
    pub underline: bool,
    pub line_height_mult: f32,
}

impl Default for PaintStyle {
    fn default() -> Self {
        Self {
            background_color: None,
            background_from_ua_seed: false,
            border_color: None,
            border_radius_px: 0.0,
            text_align: TextAlignValue::Left,
            bold: false,
            underline: false,
            line_height_mult: 1.25,
        }
    }
}

/// Arena index inside `LayoutTree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutBoxId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionKind {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// Internal DOM identity, including elements with no agent ID.
    /// Never exported in snapshots or over IPC.
    pub dom_node_id: Option<dom_css::DomNodeId>,
    pub id: LayoutBoxId,
    pub parent: Option<LayoutBoxId>,
    pub children: Vec<LayoutBoxId>,
    /// Assigned by `dom_css` for semantic or interactive nodes; `None` for pure layout wrappers.
    pub agent_id: Option<AgentNodeId>,
    pub role: Option<SemanticRole>,
    pub raw_name: String,
    pub raw_value: Option<String>,
    /// Explicit `placeholder` attribute (input/textarea):
    /// the only text paint may show for an empty value.
    /// `raw_name` (aria-label / initial text) must never
    /// resurrect as a stale placeholder after clearing.
    pub placeholder: Option<String>,
    /// Painted label of an `input[type=submit|button]`
    /// (value attribute, `"Submit"` default for submit):
    /// the control has no text child, so the box itself
    /// paints it, clipped to its content box (Dot #89
    /// loop 2 P3). `None` for every other box, including
    /// `<button>`, whose text child paints instead.
    pub control_label: Option<String>,
    pub raw_href: Option<String>,
    /// Final submission destination for submitting
    /// nodes (ADR-0082/0085, Dot #107 loop1):
    /// GET = action + encoded fields, POST = bare
    /// action. Computed in the extractor; surfaced
    /// whole in the policy-only
    /// `ObservedSnapshot::form_actions` sidecar.
    pub raw_form_action: Option<String>,
    /// Encoded POST body length when this node's
    /// form submits as POST (ADR-0085); surfaced in
    /// the `form_post_bodies` sidecar. `None` for
    /// GET and non-submitting nodes.
    pub raw_form_post_body_len: Option<usize>,
    /// Encoded length of this node's own submitted
    /// value when its form submits as POST and the
    /// node contributes an entry (Dot #114 loop1
    /// P2); surfaced in the `form_post_field_lens`
    /// sidecar so policy sizes a typed replacement
    /// exactly. `None` otherwise.
    pub raw_form_post_field_len: Option<usize>,
    pub interactive: bool,
    /// Effective disabled state (ADR-0073): own
    /// `disabled`/`aria-disabled`, or a disabled
    /// `fieldset` ancestor (first-`legend` exception) —
    /// computed once in the extractor via
    /// `dom_css::Document::is_disabled`.
    pub disabled: bool,
    /// Readonly input/textarea (ADR-0073): focusable and
    /// clickable, typing refused. Painted with a distinct
    /// fill; carried to policy via
    /// `ObservedSnapshot::readonly_nodes`.
    pub readonly: bool,
    pub focused: bool,
    pub checked: Option<bool>,

    /// Document-space border box before scroll/clip adjustment.
    pub border_box: Rect,
    /// Document-space padding box (border box inset by the
    /// resolved border widths).
    pub padding_box: Rect,
    /// Document-space content box (padding box inset by the
    /// resolved padding).
    pub content_box: Rect,
    /// Resolved border widths `[top, right, bottom, left]`
    /// in px, as laid out by taffy.
    pub border_widths: [f32; 4],
    /// Preorder index in the connected tree (document order);
    /// orphaned arena nodes continue after the connected
    /// tree. Deterministic tie-break for paint order (PR3).
    pub doc_order: usize,
    /// Computed `overflow` per axis `[x, y]` (PR5).
    pub overflow: [OverflowValue; 2],
    /// Scroll offset applied to descendants, owned by the
    /// renderer (`container_scroll` state keyed by agent
    /// id) and written onto the box after layout. Only
    /// scrollable axes move; paint clamps to
    /// `max_scroll_offset`, so a stale offset from a taller
    /// layout can never scroll past the content.
    pub scroll_offset: (f32, f32),
    /// Largest scroll offset per axis: scrollable-overflow
    /// extent (descendants, with clip-escape and nested
    /// clipping accounted) plus end padding, minus the
    /// padding box. Zero on non-scrollable axes.
    pub max_scroll_offset: (f32, f32),
    pub position: PositionKind,
    /// Containing block for positioned layout (PR3): for
    /// `absolute`, the nearest positioned ancestor (its
    /// padding box is the reference), else the root
    /// (initial containing block); for `fixed`, `None`
    /// (the viewport); otherwise the parent. PR5 uses this
    /// for overflow clip-escape.
    pub containing_block: Option<LayoutBoxId>,
    /// True for a `fixed` box, a top-layer box, and all
    /// their descendants: their `border_box` is stored in
    /// viewport space and paint must not subtract scroll
    /// (per-subtree, not per-box — SPEC G9).
    pub in_fixed_subtree: bool,
    /// Inline-level box (text, `display:inline*` not
    /// blockified by a flex parent or abs/fixed
    /// positioning): paints in the inline layer above
    /// in-flow block backgrounds.
    pub is_inline_level: bool,
    /// Resolved `top` threshold for `position: sticky`
    /// in px (percentages resolved against the parent
    /// height); `None` = no sticky clamp.
    pub sticky_top: Option<f32>,
    /// Resolved stack level, not the raw authored
    /// `z-index`: `Some` only where z-index applies
    /// (positioned boxes and static flex items); `None`
    /// is auto, including a static non-flex box whose
    /// authored z-index is inapplicable even when opacity
    /// or isolation makes it a stacking context (it then
    /// sorts at level 0). Paint sorting reads this field.
    pub z_index: Option<i32>,
    pub creates_stacking_context: bool,
    /// True for `<dialog>::showModal()`, popovers, or fullscreen top-layer elements.
    pub in_top_layer: bool,
    /// True if the box paints a surface that visually
    /// covers what is beneath it (PR4): an opaque
    /// background (`alpha * effective opacity >=
    /// OPAQUE_SURFACE_MIN_ALPHA`), a default-filled
    /// control, a replaced element (img/canvas/video), or
    /// a top-layer box. Text alone is not opaque: glyphs
    /// do not cover the box. Drives `classify_visibility`.
    pub paints_opaque_surface: bool,
    /// True if hit-testing lands on this box (PR4): every
    /// painted box with `pointer-events` not `none` and
    /// not `visibility: hidden`, whatever its colour — a
    /// transparent overlay still swallows the click, and
    /// so does an `opacity: 0` one, exactly as in a real
    /// browser. Drives `hit_test_topmost`/actionability.
    /// Deliberately separate from `paints_opaque_surface`:
    /// blocking the pointer and hiding the pixels are
    /// different facts (SPEC G12).
    pub blocks_pointer_events: bool,
    pub style: ComputedVisualStyle,
    pub paint: PaintStyle,
    /// True for DOM text nodes (their `role` is often `None`
    /// when the parent carries the semantic role, e.g. text
    /// inside `<h1>`/`<button>`/`<a>`).
    pub is_text: bool,
    /// Structural layout-box oracle identity (ADR-0071):
    /// the sanitized `data-oracle` attribute, or `None`.
    /// Page-controlled input, so only a short
    /// `[a-z0-9_-]` token survives (see
    /// [`sanitize_oracle_id`]); every other attribute is
    /// dropped. This field is for the `diff_harness`
    /// Chromium comparison only — it must never enter the
    /// semantic snapshot, IPC, or any LLM-facing surface.
    pub oracle_id: Option<String>,
}

/// Cap on a sanitized oracle id; fixture ids are short
/// ASCII labels, anything longer is not a fixture id.
pub const ORACLE_ID_MAX_LEN: usize = 64;

/// Validate a raw `data-oracle` attribute value for the
/// structural oracle. Returns the id unchanged only when
/// it is 1..=[`ORACLE_ID_MAX_LEN`] chars of `[a-z0-9_-]`;
/// anything else (empty, uppercase, whitespace, markup,
/// overlong) is `None`, so untrusted page text can never
/// ride this field into a log or scorecard.
pub fn sanitize_oracle_id(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > ORACLE_ID_MAX_LEN {
        return None;
    }
    if raw
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        Some(raw.to_string())
    } else {
        None
    }
}

impl LayoutBox {
    /// Any axis clips descendants to the padding box.
    pub fn clips_children(&self) -> bool {
        self.overflow.iter().any(|axis| axis.clips())
    }

    /// Any axis is a scroll container the agent/human can move.
    pub fn is_scroll_container(&self) -> bool {
        self.overflow.iter().any(|axis| axis.is_scrollable())
    }

    /// `scroll_offset` clamped to `[0, max_scroll_offset]`
    /// per scrollable axis; non-scrollable axes and
    /// non-finite values read as zero (fail closed: a
    /// poisoned offset must not shift paint arbitrarily).
    pub fn clamped_scroll_offset(&self) -> (f32, f32) {
        let clamp_axis = |offset: f32, max: f32, scrollable: bool| {
            if !scrollable || !offset.is_finite() || !max.is_finite() {
                0.0
            } else {
                offset.clamp(0.0, max.max(0.0))
            }
        };
        (
            clamp_axis(
                self.scroll_offset.0,
                self.max_scroll_offset.0,
                self.overflow[0].is_scrollable(),
            ),
            clamp_axis(
                self.scroll_offset.1,
                self.max_scroll_offset.1,
                self.overflow[1].is_scrollable(),
            ),
        )
    }
}

/// One ancestor clip in viewport space (PR5): the padding
/// box of `owner` on the axes it clips (a non-clipping axis
/// is expanded to a huge finite range, so intersection
/// stays plain rect math), with the owner's corner radius
/// when both axes clip. The display-list builder turns a
/// paint item's clip stack into `PushClip`/`PopClip` ops;
/// hit-testing checks the point against every entry's
/// rounded shape, so pointer geometry matches the raster
/// clip instead of only its rectangular intersection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipEntry {
    pub owner: LayoutBoxId,
    pub rect: Rect,
    pub radius: f32,
}

/// Flattened paint-list item in back-to-front order (index 0 = bottom, last = top).
#[derive(Debug, Clone)]
pub struct PaintItem {
    pub box_id: LayoutBoxId,
    pub agent_id: Option<AgentNodeId>,
    /// Viewport-space rectangle after scroll offset and ancestor clip intersection.
    pub clipped_viewport_rect: Rect,
    /// Viewport-space rectangle after scroll/sticky offset
    /// but before ancestor clip. Actionability compares
    /// the two to tell `Clipped` (an overflow ancestor
    /// emptied the rect) from `Offscreen`/`ZeroArea`.
    pub viewport_rect: Rect,
    /// Intersection of every applicable ancestor clip, or
    /// `None` when no ancestor clips this box. A descendant
    /// whose containing block escapes a clipper (absolute)
    /// or that lives in a fixed/top-layer subtree does not
    /// carry that clipper here (PR5 clip-escape).
    pub clip_rect: Option<Rect>,
    /// The applicable ancestor clips, outermost first.
    /// Shared (`Rc`) so cloning a paint item stays cheap.
    pub clip_stack: Rc<[ClipEntry]>,
    pub paints_opaque_surface: bool,
    pub blocks_pointer_events: bool,
    pub is_visible_paint: bool,
    /// Paint layer within the owning stacking context
    /// (PR3): 0 = context root, 1 = negative-z child
    /// contexts, 2 = in-flow blocks, 3 = in-flow
    /// inline-level, 4 = positioned z-auto/0 (and
    /// pseudo-units), 5 = positive-z child contexts.
    /// A child context root carries its layer in the
    /// parent context; a top-layer root carries 6.
    pub layer: u8,
    /// Document order of the box; the explicit tie-break
    /// for every paint sort.
    pub doc_order: usize,
}

pub struct LayoutTree {
    pub root: LayoutBoxId,
    pub boxes: Vec<LayoutBox>,
    /// Epoch this layout was computed from (PR3, SPEC
    /// G18): actionability (PR4) binds hit-testing to the
    /// epoch the agent observed. `layout_document` without
    /// an epoch argument records `DomEpoch(0)`.
    pub epoch: DomEpoch,
    /// Layout/paint epoch of this tree (ADR-0070): the
    /// renderer stamps it on every commit (scroll, resize,
    /// reflow); a bare `layout_document` records
    /// `LayoutPaintEpoch(0)`. Paired actionability checks
    /// refuse when the observed layout epoch differs, even
    /// with an unchanged DOM.
    pub layout_epoch: LayoutPaintEpoch,
}

impl LayoutTree {
    #[inline]
    pub fn get(&self, id: LayoutBoxId) -> &LayoutBox {
        &self.boxes[id.0]
    }

    /// Returns true if `maybe_ancestor` is equal to `node` or sits above it in the DOM/layout tree.
    /// Write renderer-owned scroll-container offsets onto
    /// the boxes they belong to (PR5), matched by agent id.
    /// Boxes without a matching entry keep offset zero;
    /// entries naming a missing or non-scrollable box are
    /// ignored here (the renderer prunes its map). Paint
    /// clamps each offset to the box's content extent.
    pub fn apply_container_scroll(
        &mut self,
        offsets: &std::collections::HashMap<AgentNodeId, (f32, f32)>,
    ) {
        if offsets.is_empty() {
            return;
        }
        for b in &mut self.boxes {
            if let Some(offset) = b.agent_id.and_then(|id| offsets.get(&id)) {
                if b.is_scroll_container() {
                    b.scroll_offset = *offset;
                }
            }
        }
    }

    pub fn is_ancestor_or_self(&self, maybe_ancestor: LayoutBoxId, mut node: LayoutBoxId) -> bool {
        loop {
            if node == maybe_ancestor {
                return true;
            }
            match self.get(node).parent {
                Some(p) => node = p,
                None => return false,
            }
        }
    }
}

/// Flattens `LayoutTree` into back-to-front CSS paint order, computing viewport-clipped rects.
///
/// Layered order inside each stacking context (CSS 2.1
/// Appendix E, simplified to the supported subset):
/// context root, negative-z child contexts, in-flow
/// blocks, in-flow inline-level, positioned z-auto/0,
/// positive-z child contexts. Every sort key is explicit
/// `(layer, z, doc_order)`;
/// nothing relies on gather order or sort stability, so
/// the result is a pure function of the tree. Top-layer
/// boxes paint after all normal contexts, in document
/// order, with nested top-layer boxes inside their
/// top-layer ancestor. This list is the single paint
/// order source for snapshot, display list, raster, and
/// hit-testing.
pub fn build_paint_list(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> Vec<PaintItem> {
    let mut items = Vec::with_capacity(tree.boxes.len());
    let mut top_layer_roots = Vec::new();
    collect_stacking_context(
        tree,
        tree.root,
        &Rc::new(Vec::new()),
        scroll_offset,
        0,
        &mut items,
        &mut top_layer_roots,
    );
    top_layer_roots.sort_by_key(|id| tree.get(*id).doc_order);
    top_layer_roots.dedup();
    for top_id in top_layer_roots {
        paint_top_layer(tree, top_id, scroll_offset, &mut items);
    }
    let _ = viewport;
    items
}

/// Paint one top-layer box and, after its own stacking
/// context, any top-layer boxes nested inside it (they
/// are not dropped and do not escape to the global
/// top-layer sequence).
fn paint_top_layer(
    tree: &LayoutTree,
    top_id: LayoutBoxId,
    scroll_offset: (f32, f32),
    out: &mut Vec<PaintItem>,
) {
    let mut nested = Vec::new();
    collect_stacking_context(
        tree,
        top_id,
        &Rc::new(Vec::new()),
        scroll_offset,
        6,
        out,
        &mut nested,
    );
    nested.sort_by_key(|id| tree.get(*id).doc_order);
    nested.dedup();
    for nested_id in nested {
        paint_top_layer(tree, nested_id, scroll_offset, out);
    }
}

/// One ancestor effect on a box's painting (PR5): an
/// overflow clip and/or a paint shift (scroll-container
/// offset, sticky clamp) contributed by `owner`. Keeping
/// effects as a per-owner stack — instead of one
/// intersected clip rect and one accumulated offset — is
/// what makes clip-escape expressible: an absolutely
/// positioned box keeps only the effects whose owner is
/// an ancestor-or-self of its containing block, and a
/// fixed/top-layer box keeps none. Transform/filter
/// ancestors would retain fixed boxes in a real browser;
/// neither property is parsed, so no such effect exists
/// here (adding them must add a retaining effect).
#[derive(Clone, Copy)]
struct PaintEffect {
    owner: LayoutBoxId,
    clip: Option<ClipEntry>,
    shift: (f32, f32),
    /// Axes on which `owner` is a scroll container; sticky
    /// thresholds resolve against the nearest such owner.
    scroll_axes: (bool, bool),
}

/// The effects inherited by a box, outermost first.
/// `Rc` so participants share the stack until a clipper,
/// sticky box, or clip-escape actually changes it.
type PaintEffects = Rc<Vec<PaintEffect>>;

fn push_effect(base: &PaintEffects, effect: PaintEffect) -> PaintEffects {
    let mut next = (**base).clone();
    next.push(effect);
    Rc::new(next)
}

/// Effects a child inherits from the effects accumulated
/// at its parent (parent's own overflow effect included):
/// fixed/top-layer children escape everything; absolute
/// children keep only effects from ancestors-or-self of
/// their containing block — an intermediate overflow
/// ancestor between the containing block and the box
/// neither clips nor scrolls it (CSS Overflow clip-escape,
/// SPEC G15); everyone else inherits the full stack.
fn effects_for_child(tree: &LayoutTree, child: &LayoutBox, base: &PaintEffects) -> PaintEffects {
    if child.position == PositionKind::Fixed || child.in_top_layer {
        return Rc::new(Vec::new());
    }
    if child.position == PositionKind::Absolute {
        let Some(cb) = child.containing_block else {
            return Rc::new(Vec::new());
        };
        if base
            .iter()
            .all(|effect| tree.is_ancestor_or_self(effect.owner, cb))
        {
            return Rc::clone(base);
        }
        return Rc::new(
            base.iter()
                .copied()
                .filter(|effect| tree.is_ancestor_or_self(effect.owner, cb))
                .collect(),
        );
    }
    Rc::clone(base)
}

/// The overflow effect `b` contributes to its descendants,
/// given the effects `b` itself inherited (its padding box
/// must be placed in viewport space with the same shifts
/// that place `b`). `None` when `b` clips on neither axis.
/// The clip rect is the padding box (not the border box:
/// descendants paint over the border area only when the
/// border is transparent in a real browser — the padding
/// box is the CSS clip edge); a non-clipping axis expands
/// to a huge finite range. The shift is the clamped
/// scroll offset, per scrollable axis only: the container
/// itself is not moved by its own offset, descendants are.
fn overflow_effect(
    b: &LayoutBox,
    inherited: &PaintEffects,
    scroll_offset: (f32, f32),
) -> Option<PaintEffect> {
    if !b.clips_children() {
        return None;
    }
    const UNCLIPPED: f32 = 1.0e9;
    let vp = viewport_rect(b, inherited, scroll_offset);
    let mut rect = Rect {
        x: vp.x + (b.padding_box.x - b.border_box.x),
        y: vp.y + (b.padding_box.y - b.border_box.y),
        width: b.padding_box.width,
        height: b.padding_box.height,
    };
    if !b.overflow[0].clips() {
        rect.x = -UNCLIPPED;
        rect.width = 2.0 * UNCLIPPED;
    }
    if !b.overflow[1].clips() {
        rect.y = -UNCLIPPED;
        rect.height = 2.0 * UNCLIPPED;
    }
    let radius = if b.overflow[0].clips() && b.overflow[1].clips() {
        let widest_border = b.border_widths.iter().copied().fold(0.0f32, f32::max);
        (b.paint.border_radius_px - widest_border).max(0.0)
    } else {
        0.0
    };
    let clamped = b.clamped_scroll_offset();
    Some(PaintEffect {
        owner: b.id,
        clip: Some(ClipEntry {
            owner: b.id,
            rect,
            radius,
        }),
        shift: (-clamped.0, -clamped.1),
        scroll_axes: (b.overflow[0].is_scrollable(), b.overflow[1].is_scrollable()),
    })
}

/// Effects for `b`'s descendants: what `b` inherited, plus
/// `b`'s own overflow effect when it clips.
fn descendant_effects(
    b: &LayoutBox,
    inherited: &PaintEffects,
    scroll_offset: (f32, f32),
) -> PaintEffects {
    match overflow_effect(b, inherited, scroll_offset) {
        Some(effect) => push_effect(inherited, effect),
        None => Rc::clone(inherited),
    }
}

/// One participant in a stacking context's paint order:
/// a child stacking context (painted recursively), a
/// positioned z-auto pseudo-unit (painted recursively,
/// its context descendants escape to this context), or a
/// single in-flow box (its descendants are participants
/// of the same context, gathered flat).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParticipantKind {
    Context,
    PseudoUnit,
    Box,
}

struct Participant {
    id: LayoutBoxId,
    effects: PaintEffects,
    layer: u8,
    z: i32,
    kind: ParticipantKind,
}

impl Participant {
    fn sort_key(&self, tree: &LayoutTree) -> (u8, i32, usize) {
        (self.layer, self.z, tree.get(self.id).doc_order)
    }
}

fn collect_stacking_context(
    tree: &LayoutTree,
    root_id: LayoutBoxId,
    inherited: &PaintEffects,
    scroll_offset: (f32, f32),
    root_layer: u8,
    out: &mut Vec<PaintItem>,
    top_layer_roots: &mut Vec<LayoutBoxId>,
) {
    let root = tree.get(root_id);
    if root.style.display_none {
        return;
    }
    // Fixed/top-layer roots reset inherited effects: their
    // subtree is viewport space and no ancestor overflow,
    // scroll, or sticky shift applies.
    let mut effects = if root.position == PositionKind::Fixed || root.in_top_layer {
        Rc::new(Vec::new())
    } else {
        Rc::clone(inherited)
    };
    // Sticky clamp (minimal, vertical + top only): the
    // box sticks at `sticky_top` once scrolled past it,
    // bounded by its parent's bottom edge. The threshold
    // is measured from the nearest scroll container's
    // padding-box top when there is one (PR5), else from
    // the viewport top. The delta is an effect owned by
    // the sticky box, so an absolute descendant whose
    // containing block is above it escapes the shift while
    // one anchored to it follows.
    if root.position == PositionKind::Sticky {
        if let Some(threshold) = root.sticky_top {
            let rect = viewport_rect(root, &effects, scroll_offset);
            let base_y = effects
                .iter()
                .rev()
                .find(|effect| effect.scroll_axes.1)
                .and_then(|effect| effect.clip)
                .map(|clip| clip.rect.y)
                .unwrap_or(0.0);
            let max_y = match root.parent {
                Some(parent_id) => {
                    // The parent's own overflow effect moves
                    // the sticky box, not the parent; place
                    // the parent without it.
                    let parent_effects: PaintEffects = Rc::new(
                        effects
                            .iter()
                            .copied()
                            .filter(|effect| effect.owner != parent_id)
                            .collect(),
                    );
                    let parent = viewport_rect(tree.get(parent_id), &parent_effects, scroll_offset);
                    parent.y + parent.height - rect.height
                }
                None => f32::INFINITY,
            };
            let delta = (base_y + threshold - rect.y).clamp(0.0, (max_y - rect.y).max(0.0));
            if delta != 0.0 {
                effects = push_effect(
                    &effects,
                    PaintEffect {
                        owner: root_id,
                        clip: None,
                        shift: (0.0, delta),
                        scroll_axes: (false, false),
                    },
                );
            }
        }
    }
    emit_box(tree, root_id, &effects, scroll_offset, root_layer, out);
    let child_base = descendant_effects(root, &effects, scroll_offset);
    let mut participants = Vec::new();
    gather_context_participants(
        tree,
        &root.children,
        &child_base,
        scroll_offset,
        &mut participants,
        top_layer_roots,
    );
    participants.sort_by_key(|participant| participant.sort_key(tree));
    for participant in &participants {
        match participant.kind {
            ParticipantKind::Context => collect_stacking_context(
                tree,
                participant.id,
                &participant.effects,
                scroll_offset,
                participant.layer,
                out,
                top_layer_roots,
            ),
            ParticipantKind::PseudoUnit => paint_pseudo_unit(
                tree,
                participant.id,
                &participant.effects,
                scroll_offset,
                out,
            ),
            ParticipantKind::Box => emit_box(
                tree,
                participant.id,
                &participant.effects,
                scroll_offset,
                participant.layer,
                out,
            ),
        }
    }
}

fn context_layer(z: i32) -> u8 {
    match z {
        z if z < 0 => 1,
        0 => 4,
        _ => 5,
    }
}

/// Gather every descendant that participates in this
/// stacking context: child contexts and positioned
/// pseudo-units as units, in-flow boxes flat (descending
/// through them).
fn gather_context_participants(
    tree: &LayoutTree,
    children: &[LayoutBoxId],
    base: &PaintEffects,
    scroll_offset: (f32, f32),
    participants: &mut Vec<Participant>,
    top_layer_roots: &mut Vec<LayoutBoxId>,
) {
    for &cid in children {
        let b = tree.get(cid);
        if b.style.display_none {
            continue;
        }
        if b.in_top_layer {
            top_layer_roots.push(cid);
            continue;
        }
        let effects = effects_for_child(tree, b, base);
        if b.creates_stacking_context {
            let z = b.z_index.unwrap_or(0);
            participants.push(Participant {
                id: cid,
                effects,
                layer: context_layer(z),
                z,
                kind: ParticipantKind::Context,
            });
            continue;
        }
        let child_base = descendant_effects(b, &effects, scroll_offset);
        if b.position != PositionKind::Static {
            participants.push(Participant {
                id: cid,
                effects,
                layer: 4,
                z: 0,
                kind: ParticipantKind::PseudoUnit,
            });
            // Context/top-layer descendants escape the
            // pseudo-unit into this context's layers; the
            // rest paint inside the unit.
            gather_escaping_participants(
                tree,
                &b.children,
                &child_base,
                scroll_offset,
                participants,
                top_layer_roots,
            );
        } else {
            participants.push(Participant {
                id: cid,
                effects,
                layer: if b.is_inline_level { 3 } else { 2 },
                z: 0,
                kind: ParticipantKind::Box,
            });
            gather_context_participants(
                tree,
                &b.children,
                &child_base,
                scroll_offset,
                participants,
                top_layer_roots,
            );
        }
    }
}

/// Inside a pseudo-unit, only stacking-context and
/// top-layer descendants participate in the ancestor
/// context; everything else paints inside the unit.
fn gather_escaping_participants(
    tree: &LayoutTree,
    children: &[LayoutBoxId],
    base: &PaintEffects,
    scroll_offset: (f32, f32),
    participants: &mut Vec<Participant>,
    top_layer_roots: &mut Vec<LayoutBoxId>,
) {
    for &cid in children {
        let b = tree.get(cid);
        if b.style.display_none {
            continue;
        }
        if b.in_top_layer {
            top_layer_roots.push(cid);
            continue;
        }
        let effects = effects_for_child(tree, b, base);
        if b.creates_stacking_context {
            let z = b.z_index.unwrap_or(0);
            participants.push(Participant {
                id: cid,
                effects,
                layer: context_layer(z),
                z,
                kind: ParticipantKind::Context,
            });
            continue;
        }
        let child_base = descendant_effects(b, &effects, scroll_offset);
        gather_escaping_participants(
            tree,
            &b.children,
            &child_base,
            scroll_offset,
            participants,
            top_layer_roots,
        );
    }
}

/// Paint a positioned z-auto pseudo-unit: the root, then
/// its in-flow block/inline descendants and nested
/// pseudo-units in local layered order, as one unit.
/// Context descendants are skipped here; they escaped to
/// the ancestor context during gather.
fn paint_pseudo_unit(
    tree: &LayoutTree,
    root_id: LayoutBoxId,
    effects: &PaintEffects,
    scroll_offset: (f32, f32),
    out: &mut Vec<PaintItem>,
) {
    let root = tree.get(root_id);
    emit_box(tree, root_id, effects, scroll_offset, 4, out);
    let child_base = descendant_effects(root, effects, scroll_offset);
    let mut participants = Vec::new();
    gather_pseudo_participants(
        tree,
        &root.children,
        &child_base,
        scroll_offset,
        &mut participants,
    );
    participants.sort_by_key(|participant| participant.sort_key(tree));
    for participant in &participants {
        match participant.kind {
            ParticipantKind::PseudoUnit => paint_pseudo_unit(
                tree,
                participant.id,
                &participant.effects,
                scroll_offset,
                out,
            ),
            _ => emit_box(
                tree,
                participant.id,
                &participant.effects,
                scroll_offset,
                participant.layer,
                out,
            ),
        }
    }
}

fn gather_pseudo_participants(
    tree: &LayoutTree,
    children: &[LayoutBoxId],
    base: &PaintEffects,
    scroll_offset: (f32, f32),
    participants: &mut Vec<Participant>,
) {
    for &cid in children {
        let b = tree.get(cid);
        if b.style.display_none || b.in_top_layer || b.creates_stacking_context {
            continue;
        }
        let effects = effects_for_child(tree, b, base);
        let child_base = descendant_effects(b, &effects, scroll_offset);
        if b.position != PositionKind::Static {
            participants.push(Participant {
                id: cid,
                effects,
                layer: 4,
                z: 0,
                kind: ParticipantKind::PseudoUnit,
            });
            // Nested unit paints its own subtree.
        } else {
            participants.push(Participant {
                id: cid,
                effects,
                layer: if b.is_inline_level { 3 } else { 2 },
                z: 0,
                kind: ParticipantKind::Box,
            });
            gather_pseudo_participants(tree, &b.children, &child_base, scroll_offset, participants);
        }
    }
}

fn emit_box(
    tree: &LayoutTree,
    id: LayoutBoxId,
    effects: &PaintEffects,
    scroll_offset: (f32, f32),
    layer: u8,
    out: &mut Vec<PaintItem>,
) {
    let b = tree.get(id);
    let vp_rect = viewport_rect(b, effects, scroll_offset);
    let clip_stack: Rc<[ClipEntry]> = Rc::from(
        effects
            .iter()
            .filter_map(|effect| effect.clip)
            .collect::<Vec<_>>(),
    );
    let clip_rect = clip_stack.iter().fold(None::<Rect>, |acc, entry| {
        Some(acc.map_or(entry.rect, |c| intersect_rect(entry.rect, c)))
    });
    let clipped = clip_rect.map_or(vp_rect, |c| intersect_rect(vp_rect, c));
    out.push(PaintItem {
        box_id: id,
        agent_id: b.agent_id,
        clipped_viewport_rect: clipped,
        viewport_rect: vp_rect,
        clip_rect,
        clip_stack,
        paints_opaque_surface: b.paints_opaque_surface,
        blocks_pointer_events: b.blocks_pointer_events,
        is_visible_paint: !b.style.visibility_hidden && b.style.effective_opacity >= 0.05,
        layer,
        doc_order: b.doc_order,
    });
}

/// Border box in viewport space plus the accumulated
/// paint shifts of applicable ancestor effects (scroll
/// containers, sticky clamps).
fn viewport_rect(b: &LayoutBox, effects: &PaintEffects, scroll_offset: (f32, f32)) -> Rect {
    let rect = to_viewport_rect(b, scroll_offset);
    let (shift_x, shift_y) = effects.iter().fold((0.0, 0.0), |(x, y), effect| {
        (x + effect.shift.0, y + effect.shift.1)
    });
    Rect {
        x: rect.x + shift_x,
        y: rect.y + shift_y,
        width: rect.width,
        height: rect.height,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OcclusionResult {
    pub visibility: VisibilityState,
    pub occluded_by: Option<AgentNodeId>,
}

/// Samples a 5-point stencil (center + 4 inset quadrants) in reverse paint order
/// to determine whether a box is visible, partially occluded, fully occluded, or offscreen.
pub fn classify_visibility(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    target_paint_idx: usize,
    viewport: Rect,
) -> OcclusionResult {
    let target = paint_list[target_paint_idx].clone();
    let visible_rect = intersect_rect(target.clipped_viewport_rect, viewport);

    if visible_rect.width < 1.0 || visible_rect.height < 1.0 {
        return OcclusionResult {
            visibility: VisibilityState::Offscreen,
            occluded_by: None,
        };
    }

    let dx = visible_rect.width * 0.15;
    let dy = visible_rect.height * 0.15;
    let cx = visible_rect.x + visible_rect.width * 0.5;
    let cy = visible_rect.y + visible_rect.height * 0.5;
    let samples = [
        (cx, cy),
        (visible_rect.x + dx, visible_rect.y + dy),
        (
            visible_rect.x + visible_rect.width - dx,
            visible_rect.y + dy,
        ),
        (
            visible_rect.x + dx,
            visible_rect.y + visible_rect.height - dy,
        ),
        (
            visible_rect.x + visible_rect.width - dx,
            visible_rect.y + visible_rect.height - dy,
        ),
    ];

    let mut blocked_samples = 0usize;
    let mut primary_occluder: Option<AgentNodeId> = None;

    for (px, py) in samples {
        if let Some(occluder) =
            find_occluder_at_point(tree, paint_list, target_paint_idx, target.box_id, px, py)
        {
            blocked_samples += 1;
            if primary_occluder.is_none() {
                primary_occluder = occluder.agent_id;
            }
        }
    }

    let visibility = match blocked_samples {
        0 => VisibilityState::Visible,
        5 => VisibilityState::FullyOccluded,
        _ => VisibilityState::PartiallyOccluded,
    };

    OcclusionResult {
        visibility,
        occluded_by: primary_occluder,
    }
}

/// Front-to-back point hit test (PR4): the topmost box
/// that blocks pointer events at `(x, y)`, following the
/// actual paint order. This is the one hit-test semantics
/// for agent actionability and human clicks alike; the
/// old centre-only, interactive-only test let clicks pass
/// through plain overlay divs (SPEC G12/G13). A point in
/// the rounded corner a clip cut away does not hit the
/// clipped box, matching what the rasterizer painted.
///
/// `is_visible_paint` is deliberately not required: an
/// `opacity: 0` overlay still swallows clicks in a real
/// browser. `visibility: hidden` and `pointer-events:
/// none` are already encoded in `blocks_pointer_events`
/// by the extractor, and `display: none` boxes never
/// reach the paint list.
pub fn hit_test_topmost(paint_list: &[PaintItem], x: f32, y: f32) -> Option<PaintItem> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    paint_list
        .iter()
        .rev()
        .find(|item| item.blocks_pointer_events && paint_item_contains_point(item, x, y))
        .cloned()
}

/// Nearest interactive ancestor-or-self of a hit box, for
/// human clicks: clicking the span/text inside a button
/// activates the button, as in a browser. `None` when the
/// hit lands on non-interactive surface (an overlay
/// swallowing the click) — the click then does nothing.
pub fn interactive_ancestor(tree: &LayoutTree, mut box_id: LayoutBoxId) -> Option<&LayoutBox> {
    loop {
        let b = tree.get(box_id);
        if b.interactive && b.agent_id.is_some() {
            return Some(b);
        }
        box_id = b.parent?;
    }
}

fn find_occluder_at_point(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    target_paint_idx: usize,
    target_box: LayoutBoxId,
    x: f32,
    y: f32,
) -> Option<PaintItem> {
    for item in paint_list[target_paint_idx + 1..].iter().rev() {
        if !item.is_visible_paint {
            continue;
        }
        // Visual occlusion only: a transparent (or
        // translucent) overlay blocks the pointer but does
        // not hide the target, so it must not mark the
        // target occluded here — actionability rejects the
        // click instead (PR4, SPEC G12/G13).
        if !item.paints_opaque_surface {
            continue;
        }
        // Same rounded-clip geometry as the pointer: a
        // corner the clip cut away paints nothing there,
        // so it occludes nothing there either.
        if !paint_item_contains_point(item, x, y) {
            continue;
        }
        if tree.is_ancestor_or_self(target_box, item.box_id) {
            continue;
        }
        // An ancestor's own surface never occludes its
        // descendant (a modal dialog does not hide the
        // button inside it), whatever the paint order.
        if tree.is_ancestor_or_self(item.box_id, target_box) {
            continue;
        }
        return Some(item.clone());
    }
    None
}

fn to_viewport_rect(b: &LayoutBox, scroll_offset: (f32, f32)) -> Rect {
    // Fixed/top-layer subtrees are stored in viewport
    // space already; everything else is document space.
    if b.in_fixed_subtree {
        b.border_box
    } else {
        Rect {
            x: b.border_box.x - scroll_offset.0,
            y: b.border_box.y - scroll_offset.1,
            width: b.border_box.width,
            height: b.border_box.height,
        }
    }
}

#[inline]
pub fn intersect_rect(a: Rect, b: Rect) -> Rect {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);
    Rect {
        x: x1,
        y: y1,
        width: (x2 - x1).max(0.0),
        height: (y2 - y1).max(0.0),
    }
}

#[inline]
pub(crate) fn rect_contains(r: Rect, x: f32, y: f32) -> bool {
    r.width > 0.0
        && r.height > 0.0
        && x >= r.x
        && x <= r.x + r.width
        && y >= r.y
        && y <= r.y + r.height
}

/// Point-in-rounded-rect test with the rasterizer's exact
/// semantics (`compositor::raster::inside_rounded`, which
/// tests pixel centres): far edges exclusive, radius
/// capped at half the smaller side. Pointer hit-testing
/// must agree with the painted clip shape, corner cutouts
/// included (PR #84 review P3).
fn rounded_rect_contains(r: Rect, radius: f32, x: f32, y: f32) -> bool {
    if x < r.x || y < r.y || x >= r.x + r.width || y >= r.y + r.height {
        return false;
    }
    let radius = radius.min(r.width / 2.0).min(r.height / 2.0).max(0.0);
    if radius <= 0.0 {
        return true;
    }
    let cx = if x < r.x + radius {
        r.x + radius
    } else if x >= r.x + r.width - radius {
        r.x + r.width - radius
    } else {
        return true;
    };
    let cy = if y < r.y + radius {
        r.y + radius
    } else if y >= r.y + r.height - radius {
        r.y + r.height - radius
    } else {
        return true;
    };
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= radius * radius
}

/// Whether `(x, y)` lands on the area `item` actually
/// paints: inside its clipped rect and inside every
/// ancestor clip's rounded shape. The one point predicate
/// for `hit_test_topmost`, occlusion sampling, and the
/// actionability spatial index, so all three agree with
/// the rasterizer (PR #84 review P3). An item's own
/// border radius is not part of this test — only the
/// ancestor clip shape.
pub(crate) fn paint_item_contains_point(item: &PaintItem, x: f32, y: f32) -> bool {
    rect_contains(item.clipped_viewport_rect, x, y)
        && item
            .clip_stack
            .iter()
            .all(|entry| rounded_rect_contains(entry.rect, entry.radius, x, y))
}
