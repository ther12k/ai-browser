use crate::style_parser::{Rgba, TextAlignValue};
use crate::taint_filter::ComputedVisualStyle;
use ipc_proto::types::{AgentNodeId, DomEpoch, Rect, SemanticRole, VisibilityState};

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
    pub id: LayoutBoxId,
    pub parent: Option<LayoutBoxId>,
    pub children: Vec<LayoutBoxId>,
    /// Assigned by `dom_css` for semantic or interactive nodes; `None` for pure layout wrappers.
    pub agent_id: Option<AgentNodeId>,
    pub role: Option<SemanticRole>,
    pub raw_name: String,
    pub raw_value: Option<String>,
    pub raw_href: Option<String>,
    pub interactive: bool,
    pub disabled: bool,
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
    /// True if `overflow: hidden | clip | scroll` clips descendants to `border_box`.
    pub clips_children: bool,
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
}

/// Flattened paint-list item in back-to-front order (index 0 = bottom, last = top).
#[derive(Debug, Clone, Copy)]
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
}

impl LayoutTree {
    #[inline]
    pub fn get(&self, id: LayoutBoxId) -> &LayoutBox {
        &self.boxes[id.0]
    }

    /// Returns true if `maybe_ancestor` is equal to `node` or sits above it in the DOM/layout tree.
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
        None,
        (0.0, 0.0),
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
        None,
        (0.0, 0.0),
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
    clip: Option<Rect>,
    offset: (f32, f32),
    layer: u8,
    z: i32,
    kind: ParticipantKind,
}

impl Participant {
    fn sort_key(&self, tree: &LayoutTree) -> (u8, i32, usize) {
        (self.layer, self.z, tree.get(self.id).doc_order)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_stacking_context(
    tree: &LayoutTree,
    root_id: LayoutBoxId,
    inherited_clip: Option<Rect>,
    inherited_offset: (f32, f32),
    scroll_offset: (f32, f32),
    root_layer: u8,
    out: &mut Vec<PaintItem>,
    top_layer_roots: &mut Vec<LayoutBoxId>,
) {
    let root = tree.get(root_id);
    if root.style.display_none {
        return;
    }
    // Fixed/top-layer roots reset clip and accumulated
    // paint offset: their subtree is viewport space and
    // no ancestor overflow or sticky shift applies.
    let (clip, mut offset) = if root.position == PositionKind::Fixed || root.in_top_layer {
        (None, (0.0, 0.0))
    } else {
        (inherited_clip, inherited_offset)
    };
    // Sticky clamp (minimal, vertical + top only): the
    // box sticks at `sticky_top` once scrolled past it,
    // bounded by its containing block's bottom edge. The
    // delta shifts the whole subtree via `offset`.
    if root.position == PositionKind::Sticky {
        if let Some(threshold) = root.sticky_top {
            let rect = viewport_rect(root, scroll_offset, offset);
            let max_y = match root.parent {
                Some(parent_id) => {
                    let parent = viewport_rect(tree.get(parent_id), scroll_offset, offset);
                    parent.y + parent.height - rect.height
                }
                None => f32::INFINITY,
            };
            let delta = (threshold - rect.y).clamp(0.0, (max_y - rect.y).max(0.0));
            offset.1 += delta;
        }
    }
    emit_box(tree, root_id, clip, offset, scroll_offset, root_layer, out);
    let child_clip = if root.clips_children {
        let vp = viewport_rect(root, scroll_offset, offset);
        Some(clip.map_or(vp, |c| intersect_rect(vp, c)))
    } else {
        clip
    };
    let mut participants = Vec::new();
    gather_context_participants(
        tree,
        &root.children,
        child_clip,
        offset,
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
                participant.clip,
                participant.offset,
                scroll_offset,
                participant.layer,
                out,
                top_layer_roots,
            ),
            ParticipantKind::PseudoUnit => paint_pseudo_unit(
                tree,
                participant.id,
                participant.clip,
                participant.offset,
                scroll_offset,
                out,
            ),
            ParticipantKind::Box => emit_box(
                tree,
                participant.id,
                participant.clip,
                participant.offset,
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

/// Clip for descendants of `b`, given the clip inherited
/// by `b` itself.
fn descendant_clip(
    b: &LayoutBox,
    clip: Option<Rect>,
    offset: (f32, f32),
    scroll_offset: (f32, f32),
) -> Option<Rect> {
    if b.clips_children {
        let vp = viewport_rect(b, scroll_offset, offset);
        Some(clip.map_or(vp, |c| intersect_rect(vp, c)))
    } else {
        clip
    }
}

/// Gather every descendant that participates in this
/// stacking context: child contexts and positioned
/// pseudo-units as units, in-flow boxes flat (descending
/// through them).
#[allow(clippy::too_many_arguments)]
fn gather_context_participants(
    tree: &LayoutTree,
    children: &[LayoutBoxId],
    clip: Option<Rect>,
    offset: (f32, f32),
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
        // A fixed box starts a viewport-space subtree:
        // ancestor clip and sticky offset do not apply.
        let (clip, offset) = if b.position == PositionKind::Fixed {
            (None, (0.0, 0.0))
        } else {
            (clip, offset)
        };
        if b.creates_stacking_context {
            let z = b.z_index.unwrap_or(0);
            participants.push(Participant {
                id: cid,
                clip,
                offset,
                layer: context_layer(z),
                z,
                kind: ParticipantKind::Context,
            });
            continue;
        }
        let child_clip = descendant_clip(b, clip, offset, scroll_offset);
        if b.position != PositionKind::Static {
            participants.push(Participant {
                id: cid,
                clip,
                offset,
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
                child_clip,
                offset,
                scroll_offset,
                participants,
                top_layer_roots,
            );
        } else {
            participants.push(Participant {
                id: cid,
                clip,
                offset,
                layer: if b.is_inline_level { 3 } else { 2 },
                z: 0,
                kind: ParticipantKind::Box,
            });
            gather_context_participants(
                tree,
                &b.children,
                child_clip,
                offset,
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
#[allow(clippy::too_many_arguments)]
fn gather_escaping_participants(
    tree: &LayoutTree,
    children: &[LayoutBoxId],
    clip: Option<Rect>,
    offset: (f32, f32),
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
        let (clip, offset) = if b.position == PositionKind::Fixed {
            (None, (0.0, 0.0))
        } else {
            (clip, offset)
        };
        if b.creates_stacking_context {
            let z = b.z_index.unwrap_or(0);
            participants.push(Participant {
                id: cid,
                clip,
                offset,
                layer: context_layer(z),
                z,
                kind: ParticipantKind::Context,
            });
            continue;
        }
        let child_clip = descendant_clip(b, clip, offset, scroll_offset);
        gather_escaping_participants(
            tree,
            &b.children,
            child_clip,
            offset,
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
    clip: Option<Rect>,
    offset: (f32, f32),
    scroll_offset: (f32, f32),
    out: &mut Vec<PaintItem>,
) {
    let root = tree.get(root_id);
    emit_box(tree, root_id, clip, offset, scroll_offset, 4, out);
    let child_clip = descendant_clip(root, clip, offset, scroll_offset);
    let mut participants = Vec::new();
    gather_pseudo_participants(
        tree,
        &root.children,
        child_clip,
        offset,
        scroll_offset,
        &mut participants,
    );
    participants.sort_by_key(|participant| participant.sort_key(tree));
    for participant in &participants {
        match participant.kind {
            ParticipantKind::PseudoUnit => paint_pseudo_unit(
                tree,
                participant.id,
                participant.clip,
                participant.offset,
                scroll_offset,
                out,
            ),
            _ => emit_box(
                tree,
                participant.id,
                participant.clip,
                participant.offset,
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
    clip: Option<Rect>,
    offset: (f32, f32),
    scroll_offset: (f32, f32),
    participants: &mut Vec<Participant>,
) {
    for &cid in children {
        let b = tree.get(cid);
        if b.style.display_none || b.in_top_layer || b.creates_stacking_context {
            continue;
        }
        let child_clip = descendant_clip(b, clip, offset, scroll_offset);
        if b.position != PositionKind::Static {
            participants.push(Participant {
                id: cid,
                clip,
                offset,
                layer: 4,
                z: 0,
                kind: ParticipantKind::PseudoUnit,
            });
            // Nested unit paints its own subtree.
        } else {
            participants.push(Participant {
                id: cid,
                clip,
                offset,
                layer: if b.is_inline_level { 3 } else { 2 },
                z: 0,
                kind: ParticipantKind::Box,
            });
            gather_pseudo_participants(
                tree,
                &b.children,
                child_clip,
                offset,
                scroll_offset,
                participants,
            );
        }
    }
}

fn emit_box(
    tree: &LayoutTree,
    id: LayoutBoxId,
    clip: Option<Rect>,
    offset: (f32, f32),
    scroll_offset: (f32, f32),
    layer: u8,
    out: &mut Vec<PaintItem>,
) {
    let b = tree.get(id);
    let vp_rect = viewport_rect(b, scroll_offset, offset);
    let clipped = clip.map_or(vp_rect, |c| intersect_rect(vp_rect, c));
    out.push(PaintItem {
        box_id: id,
        agent_id: b.agent_id,
        clipped_viewport_rect: clipped,
        viewport_rect: vp_rect,
        paints_opaque_surface: b.paints_opaque_surface,
        blocks_pointer_events: b.blocks_pointer_events,
        is_visible_paint: !b.style.visibility_hidden && b.style.effective_opacity >= 0.05,
        layer,
        doc_order: b.doc_order,
    });
}

/// Border box in viewport space plus accumulated paint
/// offset (sticky ancestor deltas).
fn viewport_rect(b: &LayoutBox, scroll_offset: (f32, f32), offset: (f32, f32)) -> Rect {
    let rect = to_viewport_rect(b, scroll_offset);
    Rect {
        x: rect.x + offset.0,
        y: rect.y + offset.1,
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
    let target = paint_list[target_paint_idx];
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
/// through plain overlay divs (SPEC G12/G13).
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
        .copied()
        .find(|item| item.blocks_pointer_events && rect_contains(item.clipped_viewport_rect, x, y))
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
        if !rect_contains(item.clipped_viewport_rect, x, y) {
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
        return Some(*item);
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
