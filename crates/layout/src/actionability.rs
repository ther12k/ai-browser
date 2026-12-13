//! Occlusion-aware actionability bound to `DomEpoch`
//! (PR4, SPEC §3). The agent may act only on an element a
//! human could actually click at the epoch it observed;
//! every doubt fails closed. This module is the single
//! check shared by the semantic snapshot (`actionable` /
//! `occluded_by`), `ai_bridge` policy (via the snapshot),
//! and the renderer's defense-in-depth re-check in
//! `execute_action` — policy approval never substitutes
//! for the renderer verifying again at dispatch time.
//!
//! The click point is deterministic: centre first, then
//! the four inset quadrants (the same stencil as
//! `classify_visibility`), then the edge midpoints. The
//! first point whose topmost hit is the target or one of
//! its descendants wins, so a partially covered target
//! stays clickable at a genuinely visible point while a
//! target whose centre sits under an overlay no longer
//! slips through (SPEC G13).

use crate::paint_order::{
    build_paint_list, hit_test_topmost, intersect_rect, paint_item_contains_point, LayoutBoxId,
    LayoutTree, PaintItem,
};
use crate::taint_filter::TaintFilterConfig;
use ipc_proto::types::{AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SnapshotEpochs};

/// Why a target can or cannot be acted on at the
/// expected epoch. Every variant except `Actionable` is
/// a refusal; callers map them to policy denials /
/// `ActionError`s without re-deciding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Actionability {
    /// A real click point (viewport space) whose topmost
    /// hit is the target or a descendant of it.
    Actionable {
        point: (f32, f32),
    },
    /// Another box (or nothing at all) wins every
    /// candidate point. `by` is the blocker at the centre
    /// point, as an id only — never page text, which
    /// would bypass `TaintedText`/`NonceFramer`. `None`
    /// when the blocker has no agent id (a plain overlay
    /// div) or no box was hit; both fail closed.
    Occluded {
        by: Option<AgentNodeId>,
    },
    /// The box lies outside the viewport; scrolling is
    /// the remedy, not clicking blind.
    Offscreen,
    /// An overflow ancestor's clip empties the rect even
    /// though the box itself intersects the viewport.
    Clipped,
    /// `display: none` (own or ancestor), `visibility:
    /// hidden`, `aria-hidden`, or effective opacity below
    /// the taint floor — the same threshold the snapshot
    /// uses, from the same config.
    Hidden,
    Disabled,
    NotInteractive,
    /// The box itself is under 1px on an axis (both axes
    /// checked; the old width-only check let zero-height
    /// targets through, SPEC G13).
    ZeroArea,
    /// The layout was computed from a different epoch
    /// than the one the agent observed. Abort fail-safe;
    /// never retry blind against a mutated page.
    StaleEpoch {
        expected: DomEpoch,
        actual: DomEpoch,
    },
    /// The layout/paint epoch moved since observation —
    /// scroll, resize, or reflow, with or without a DOM
    /// mutation (ADR-0070). Same fail-safe as `StaleEpoch`:
    /// the observed click point/clip/occlusion is stale.
    StaleLayoutEpoch {
        expected: LayoutPaintEpoch,
        actual: LayoutPaintEpoch,
    },
    /// Snapshot extraction ran out of its bounded
    /// actionability work budget before this target could
    /// be verified. This is not a claim that the target
    /// is occluded — it is unverified, and unverified is
    /// non-actionable (fail-safe, ADR-0068). The
    /// single-target dispatch check is unbudgeted and
    /// never returns this.
    UnverifiedBudgetExhausted,
}

impl Actionability {
    pub fn is_actionable(&self) -> bool {
        matches!(self, Actionability::Actionable { .. })
    }
}

/// Work units of snapshot actionability analysis allowed
/// per node of the snapshot's `max_nodes` output bound
/// (ADR-0068). One unit is one step of the analysis: the
/// base cost of a check, one ancestor edge walked, or one
/// paint item examined by a hit test. 256 units cover a
/// check's base cost and ancestor walk plus its nine
/// candidate points examining a few dozen indexed paint
/// items each, so ordinary documents verify every visible
/// target while the total analysis stays bounded by
/// `max_nodes * 256` units — never by the number of
/// interactive nodes in the document times the paint list.
pub(crate) const ACTIONABILITY_WORK_UNITS_PER_SNAPSHOT_NODE: usize = 256;

/// Bounded work budget for snapshot actionability
/// analysis. When it is exhausted, remaining targets are
/// [`Actionability::UnverifiedBudgetExhausted`] and stay
/// non-actionable; the budget never lets an unverified
/// target through.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActionabilityWorkBudget {
    limit: usize,
    spent: usize,
}

impl ActionabilityWorkBudget {
    /// The snapshot budget derived from its documented
    /// `max_nodes` output bound.
    pub(crate) fn for_snapshot(max_nodes: usize) -> Self {
        Self::with_limit(max_nodes.saturating_mul(ACTIONABILITY_WORK_UNITS_PER_SNAPSHOT_NODE))
    }

    pub(crate) fn with_limit(limit: usize) -> Self {
        Self { limit, spent: 0 }
    }

    #[cfg(test)]
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    #[cfg(test)]
    pub(crate) fn spent(&self) -> usize {
        self.spent
    }

    pub(crate) fn remaining(&self) -> usize {
        self.limit - self.spent
    }

    /// Spend one work unit; `false` when the budget is
    /// already exhausted (nothing is spent then, so
    /// `spent` never exceeds `limit`).
    fn try_spend(&mut self) -> bool {
        if self.spent >= self.limit {
            return false;
        }
        self.spent += 1;
        true
    }
}

/// Marker: the work budget ran out mid-analysis.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BudgetExhausted;

/// Spatial index over one paint list, built once per
/// snapshot and reused by every budgeted actionability
/// check, so a hit test examines only the paint items
/// near the point instead of scanning the whole list per
/// interactive node (ADR-0068).
///
/// Only pointer-blocking items whose clipped rect
/// intersects the viewport are indexed — candidate points
/// always lie inside the viewport, so nothing else can
/// win one. Building scans the paint list once (linear,
/// like building the list itself); an item is inserted
/// into at most [`HitTestIndex::MAX_CELLS_PER_ITEM`] grid
/// cells, and items spanning more cells (page-sized
/// wrappers, full-viewport overlays) go to a short
/// always-examined list instead, so index memory stays
/// linear in the paint list. Query results are identical
/// to [`hit_test_topmost`]: the containing item with the
/// highest paint index wins.
pub(crate) struct HitTestIndex<'a> {
    paint_list: &'a [PaintItem],
    viewport: Rect,
    cell_size: f32,
    cols: usize,
    rows: usize,
    /// Paint indices per grid cell, ascending paint order.
    buckets: Vec<Vec<usize>>,
    /// Paint indices of viewport-spanning items, ascending.
    large: Vec<usize>,
}

impl<'a> HitTestIndex<'a> {
    const MAX_CELLS_PER_ITEM: usize = 32;
    const MIN_CELL_SIZE_PX: f32 = 128.0;
    /// Cap the grid at roughly 64x64 cells however large
    /// the viewport is, by growing the cell size.
    const MAX_GRID_AXIS: f32 = 64.0;

    pub(crate) fn build(paint_list: &'a [PaintItem], viewport: Rect) -> Self {
        let mut index = Self {
            paint_list,
            viewport,
            cell_size: Self::MIN_CELL_SIZE_PX,
            cols: 0,
            rows: 0,
            buckets: Vec::new(),
            large: Vec::new(),
        };
        if !rect_is_finite(viewport) || viewport.width <= 0.0 || viewport.height <= 0.0 {
            // No candidate point can lie in this viewport;
            // queries fall back to the charged linear scan.
            return index;
        }
        index.cell_size = Self::MIN_CELL_SIZE_PX
            .max(viewport.width / Self::MAX_GRID_AXIS)
            .max(viewport.height / Self::MAX_GRID_AXIS);
        index.cols = ((viewport.width / index.cell_size).ceil() as usize).max(1);
        index.rows = ((viewport.height / index.cell_size).ceil() as usize).max(1);
        index.buckets = vec![Vec::new(); index.cols * index.rows];

        for (paint_idx, item) in paint_list.iter().enumerate() {
            let rect = item.clipped_viewport_rect;
            if !item.blocks_pointer_events
                || !rect_is_finite(rect)
                || rect.width <= 0.0
                || rect.height <= 0.0
                || rect.x > viewport.x + viewport.width
                || rect.x + rect.width < viewport.x
                || rect.y > viewport.y + viewport.height
                || rect.y + rect.height < viewport.y
            {
                continue;
            }
            let col0 = index.cell_coord(rect.x, viewport.x, index.cols);
            let col1 = index.cell_coord(rect.x + rect.width, viewport.x, index.cols);
            let row0 = index.cell_coord(rect.y, viewport.y, index.rows);
            let row1 = index.cell_coord(rect.y + rect.height, viewport.y, index.rows);
            if (col1 - col0 + 1) * (row1 - row0 + 1) > Self::MAX_CELLS_PER_ITEM {
                index.large.push(paint_idx);
                continue;
            }
            for row in row0..=row1 {
                for col in col0..=col1 {
                    index.buckets[row * index.cols + col].push(paint_idx);
                }
            }
        }
        index
    }

    fn cell_coord(&self, pos: f32, origin: f32, cells: usize) -> usize {
        let coord = ((pos - origin) / self.cell_size).floor();
        if coord <= 0.0 {
            0
        } else if coord >= cells as f32 {
            cells - 1
        } else {
            coord as usize
        }
    }

    /// Topmost pointer-blocking item at `(x, y)`, charging
    /// one work unit per paint item examined. Identical
    /// result to [`hit_test_topmost`] on the same list;
    /// `Err(BudgetExhausted)` when the budget runs out
    /// before the winner is proven.
    pub(crate) fn query(
        &self,
        x: f32,
        y: f32,
        budget: &mut ActionabilityWorkBudget,
    ) -> Result<Option<PaintItem>, BudgetExhausted> {
        if !x.is_finite() || !y.is_finite() {
            return Ok(None);
        }
        let in_viewport = self.cols > 0
            && x >= self.viewport.x
            && x <= self.viewport.x + self.viewport.width
            && y >= self.viewport.y
            && y <= self.viewport.y + self.viewport.height;
        if !in_viewport {
            // Outside the indexed area (never a snapshot
            // candidate point): fall back to the exact
            // linear scan, still charged per item examined
            // so the budget bound holds for any point.
            for item in self.paint_list.iter().rev() {
                if !budget.try_spend() {
                    return Err(BudgetExhausted);
                }
                if item.blocks_pointer_events && paint_item_contains_point(item, x, y) {
                    return Ok(Some(item.clone()));
                }
            }
            return Ok(None);
        }
        let col = self.cell_coord(x, self.viewport.x, self.cols);
        let row = self.cell_coord(y, self.viewport.y, self.rows);
        let bucket = &self.buckets[row * self.cols + col];
        // Merge the cell bucket and the large list in
        // descending paint order; the first containing
        // item is the topmost hit, exactly as the reverse
        // linear scan would find it.
        let mut bucket_pos = bucket.len();
        let mut large_pos = self.large.len();
        while bucket_pos > 0 || large_pos > 0 {
            let paint_idx = match (bucket_pos, large_pos) {
                (0, _) => {
                    large_pos -= 1;
                    self.large[large_pos]
                }
                (_, 0) => {
                    bucket_pos -= 1;
                    bucket[bucket_pos]
                }
                _ if bucket[bucket_pos - 1] > self.large[large_pos - 1] => {
                    bucket_pos -= 1;
                    bucket[bucket_pos]
                }
                _ => {
                    large_pos -= 1;
                    self.large[large_pos]
                }
            };
            if !budget.try_spend() {
                return Err(BudgetExhausted);
            }
            let item = &self.paint_list[paint_idx];
            if paint_item_contains_point(item, x, y) {
                return Ok(Some(item.clone()));
            }
        }
        Ok(None)
    }
}

/// Check whether `target` can be acted on in `tree` at
/// `expected_epoch`, building the paint list for the
/// given viewport/scroll. This single-target dispatch
/// check is exact and unbudgeted. Snapshot extraction
/// uses the budgeted, indexed variant below so the paint
/// list and hit-test index are built once per snapshot
/// and the total analysis work is bounded by the
/// snapshot's `max_nodes` (ADR-0068).
pub fn check_actionability(
    tree: &LayoutTree,
    expected_epoch: DomEpoch,
    target: AgentNodeId,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> Actionability {
    // Legacy DOM-epoch-only entry point (the append-only
    // redteam suite pins this signature). Live dispatch
    // uses `check_actionability_epochs`, which also binds
    // the layout/paint epoch; nothing in the renderer may
    // dispatch through this wrapper.
    check_actionability_epochs(
        tree,
        SnapshotEpochs {
            dom: expected_epoch,
            layout: tree.layout_epoch,
        },
        target,
        viewport,
        scroll_offset,
    )
}

/// [`check_actionability`] bound to the full epoch pair
/// the agent observed (ADR-0070): a scroll/resize/reflow
/// since observation refuses as `StaleLayoutEpoch` even
/// when the DOM epoch still matches.
pub fn check_actionability_epochs(
    tree: &LayoutTree,
    expected: SnapshotEpochs,
    target: AgentNodeId,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> Actionability {
    let paint_list = build_paint_list(tree, viewport, scroll_offset);
    check_actionability_inner(
        tree,
        &paint_list,
        None,
        None,
        expected,
        TargetRef::Agent(target),
        viewport,
    )
}

/// [`check_actionability`] against a paint list the
/// caller already built for the same tree/viewport/
/// scroll. The epoch check still runs first: a stale
/// epoch refuses before any geometry is trusted.
pub fn check_actionability_with_paint_list(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    expected_epoch: DomEpoch,
    target: AgentNodeId,
    viewport: Rect,
) -> Actionability {
    check_actionability_inner(
        tree,
        paint_list,
        None,
        None,
        SnapshotEpochs {
            dom: expected_epoch,
            layout: tree.layout_epoch,
        },
        TargetRef::Agent(target),
        viewport,
    )
}

/// Budgeted snapshot variant: the caller already holds
/// the target's box and paint index from its traversal
/// (no per-node linear search), hit tests go through the
/// shared [`HitTestIndex`], and every step of the
/// analysis charges `budget`. Exhaustion at any point
/// returns [`Actionability::UnverifiedBudgetExhausted`]
/// — non-actionable, never a guess.
#[allow(clippy::too_many_arguments)] // one snapshot extraction context
pub(crate) fn check_actionability_budgeted(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    index: &HitTestIndex<'_>,
    budget: &mut ActionabilityWorkBudget,
    expected_epoch: DomEpoch,
    target_box: LayoutBoxId,
    target_paint_idx: usize,
    viewport: Rect,
) -> Actionability {
    check_actionability_inner(
        tree,
        paint_list,
        Some(index),
        Some(budget),
        SnapshotEpochs {
            dom: expected_epoch,
            layout: tree.layout_epoch,
        },
        TargetRef::Indexed {
            box_id: target_box,
            paint_idx: target_paint_idx,
        },
        viewport,
    )
}

/// How the target box is resolved: by agent id (linear
/// search, single-target dispatch) or by the box/paint
/// indices snapshot extraction already holds.
#[derive(Clone, Copy)]
enum TargetRef {
    Agent(AgentNodeId),
    Indexed {
        box_id: LayoutBoxId,
        paint_idx: usize,
    },
}

/// Spend one work unit when budgeted; unbudgeted checks
/// always proceed.
fn spend(budget: &mut Option<&mut ActionabilityWorkBudget>) -> bool {
    match budget {
        Some(budget) => budget.try_spend(),
        None => true,
    }
}

/// `tree.is_ancestor_or_self`, charging one work unit
/// per ancestor edge walked when budgeted.
fn is_ancestor_or_self_budgeted(
    tree: &LayoutTree,
    maybe_ancestor: LayoutBoxId,
    mut node: LayoutBoxId,
    budget: &mut Option<&mut ActionabilityWorkBudget>,
) -> Result<bool, BudgetExhausted> {
    loop {
        if node == maybe_ancestor {
            return Ok(true);
        }
        match tree.get(node).parent {
            Some(parent) => {
                if !spend(budget) {
                    return Err(BudgetExhausted);
                }
                node = parent;
            }
            None => return Ok(false),
        }
    }
}

#[allow(clippy::too_many_arguments)] // one actionability context
fn check_actionability_inner(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    index: Option<&HitTestIndex<'_>>,
    mut budget: Option<&mut ActionabilityWorkBudget>,
    expected: SnapshotEpochs,
    target: TargetRef,
    viewport: Rect,
) -> Actionability {
    // 1. Epoch binding first, before anything else: the
    //    agent's observation and this layout must be the
    //    same page state. No "epoch 0 means ignore"
    //    shortcut — `layout_document` without an epoch
    //    records `DomEpoch(0)` and only matches a caller
    //    that honestly expects 0.
    if expected.dom != tree.epoch {
        return Actionability::StaleEpoch {
            expected: expected.dom,
            actual: tree.epoch,
        };
    }
    if expected.layout != tree.layout_epoch {
        return Actionability::StaleLayoutEpoch {
            expected: expected.layout,
            actual: tree.layout_epoch,
        };
    }
    // Base cost of one check, so the number of checks a
    // snapshot runs is itself inside the budget even when
    // every target refuses on a cheap pre-check.
    if !spend(&mut budget) {
        return Actionability::UnverifiedBudgetExhausted;
    }
    if !rect_is_finite(viewport) {
        return Actionability::Occluded { by: None };
    }

    // 2. Missing target fails closed. The old renderer
    //    treated `hit == None` as "not occluded, proceed"
    //    (SPEC G13); here every absence is a refusal. The
    //    indexed snapshot path reuses the box its
    //    traversal already holds instead of searching.
    let target_box = match target {
        TargetRef::Agent(agent_id) => tree.boxes.iter().find(|b| b.agent_id == Some(agent_id)),
        TargetRef::Indexed { box_id, .. } => tree
            .boxes
            .get(box_id.0)
            .filter(|b| b.id == box_id && b.agent_id.is_some()),
    };
    let Some(target_box) = target_box else {
        return Actionability::Occluded { by: None };
    };
    if !rect_is_finite(target_box.border_box) || !target_box.style.effective_opacity.is_finite() {
        return Actionability::Occluded { by: None };
    }

    // 3. Hidden by the same rules the taint filter applies
    //    to the snapshot, so a node the agent cannot see
    //    is a node it cannot act on. An ancestor's
    //    `display: none` hides the subtree even though the
    //    box's own style does not say so.
    let mut ancestor_display_none = false;
    let mut cursor = target_box.parent;
    while let Some(parent_id) = cursor {
        // One work unit per ancestor edge: a deeply
        // nested target cannot make this walk unbounded
        // snapshot work.
        if !spend(&mut budget) {
            return Actionability::UnverifiedBudgetExhausted;
        }
        let parent = tree.get(parent_id);
        if parent.style.display_none {
            ancestor_display_none = true;
            break;
        }
        cursor = parent.parent;
    }
    if target_box.style.display_none
        || ancestor_display_none
        || target_box.style.visibility_hidden
        || target_box.style.aria_hidden
        || target_box.style.effective_opacity < TaintFilterConfig::default().min_opacity
    {
        return Actionability::Hidden;
    }

    // 4. Disabled / non-interactive targets refuse here,
    //    in the renderer as well as in policy
    //    (defense-in-depth: policy is not the only gate).
    if target_box.disabled {
        return Actionability::Disabled;
    }
    if !target_box.interactive {
        return Actionability::NotInteractive;
    }

    // 5. Geometry: the paint item is authoritative for
    //    scroll/sticky/fixed/clip. Absence from the paint
    //    list (detached, top-layer bookkeeping, anything
    //    unexpected) fails closed. The indexed snapshot
    //    path reuses its paint index, verified against
    //    the target box so a stale index fails closed.
    let item = match target {
        TargetRef::Agent(_) => paint_list
            .iter()
            .find(|item| item.box_id == target_box.id)
            .cloned(),
        TargetRef::Indexed { paint_idx, .. } => paint_list
            .get(paint_idx)
            .filter(|item| item.box_id == target_box.id)
            .cloned(),
    };
    let Some(item) = item else {
        return Actionability::Occluded { by: None };
    };
    if !rect_is_finite(item.viewport_rect)
        || !rect_is_finite(item.clipped_viewport_rect)
        || item.clip_rect.is_some_and(|clip| !rect_is_finite(clip))
    {
        return Actionability::Occluded { by: None };
    }
    if item.viewport_rect.width < 1.0 || item.viewport_rect.height < 1.0 {
        return Actionability::ZeroArea;
    }
    let visible = intersect_rect(item.clipped_viewport_rect, viewport);
    if visible.width < 1.0 || visible.height < 1.0 {
        // Distinguish "scroll to it" from "an overflow
        // ancestor clips it away": if the unclipped box
        // intersects the viewport, the clip is what
        // emptied it.
        let unclipped_visible = intersect_rect(item.viewport_rect, viewport);
        if unclipped_visible.width < 1.0 || unclipped_visible.height < 1.0 {
            return Actionability::Offscreen;
        }
        return Actionability::Clipped;
    }

    // 6. Deterministic candidate points over the visible
    //    rect. A point counts only when the topmost hit
    //    there is the target or its descendant (clicking
    //    the label inside the button). An ancestor hit —
    //    e.g. the target itself is `pointer-events: none`
    //    — does not count, and neither does no hit.
    let candidates = candidate_points(visible);
    let mut centre_blocker: Option<AgentNodeId> = None;
    for (candidate_idx, (x, y)) in candidates.iter().enumerate() {
        // Snapshot checks hit-test through the shared
        // index, charging the budget per paint item
        // examined; dispatch checks scan exactly. Both
        // return the same topmost hit.
        let hit = match (index, budget.as_deref_mut()) {
            (Some(index), Some(budget)) => match index.query(*x, *y, budget) {
                Ok(hit) => hit,
                Err(BudgetExhausted) => {
                    return Actionability::UnverifiedBudgetExhausted;
                }
            },
            _ => hit_test_topmost(paint_list, *x, *y),
        };
        if let Some(hit) = hit {
            match is_ancestor_or_self_budgeted(tree, target_box.id, hit.box_id, &mut budget) {
                Ok(true) => {
                    return Actionability::Actionable { point: (*x, *y) };
                }
                Ok(false) => {
                    if candidate_idx == 0 {
                        centre_blocker = hit.agent_id;
                    }
                }
                Err(BudgetExhausted) => {
                    return Actionability::UnverifiedBudgetExhausted;
                }
            }
        }
    }
    Actionability::Occluded { by: centre_blocker }
}

/// Centre, four quadrants inset 15% (the
/// `classify_visibility` stencil), then edge midpoints
/// inset just inside the border so an abutting sibling
/// cannot win the shared edge.
fn candidate_points(rect: Rect) -> [(f32, f32); 9] {
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let dx = rect.width * 0.15;
    let dy = rect.height * 0.15;
    let ex = (rect.width * 0.05).min(0.5);
    let ey = (rect.height * 0.05).min(0.5);
    [
        (cx, cy),
        (rect.x + dx, rect.y + dy),
        (rect.x + rect.width - dx, rect.y + dy),
        (rect.x + dx, rect.y + rect.height - dy),
        (rect.x + rect.width - dx, rect.y + rect.height - dy),
        (rect.x + ex, cy),
        (rect.x + rect.width - ex, cy),
        (cx, rect.y + ey),
        (cx, rect.y + rect.height - ey),
    ]
}

fn rect_is_finite(rect: Rect) -> bool {
    rect.x.is_finite() && rect.y.is_finite() && rect.width.is_finite() && rect.height.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint_order::{classify_visibility, interactive_ancestor};
    use crate::semantic_extractor::SemanticExtractor;
    use ipc_proto::types::{SemanticRole, VisibilityState};

    fn viewport() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: 1280.0,
            height: 800.0,
        }
    }

    /// Layout at `DomEpoch(0)` (the epoch-less entry point)
    /// and return the tree plus the agent id of the button
    /// whose name contains `name`.
    fn tree_with_button(html: &str, name: &str) -> (LayoutTree, AgentNodeId) {
        let doc = dom_css::Document::parse_simple_html("https://example.test", html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let id = tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::Button) && b.raw_name.contains(name))
            .and_then(|b| b.agent_id)
            .expect("button agent id");
        (tree, id)
    }

    fn check(tree: &LayoutTree, id: AgentNodeId) -> Actionability {
        check_actionability(tree, DomEpoch(0), id, viewport(), (0.0, 0.0))
    }

    const STAGE: &str = "position:relative; width:400px; height:200px";
    const BTN: &str = "width:200px; height:40px";

    #[test]
    fn actionability_visible_button_returns_center_point() {
        let (tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        let btn = tree.boxes.iter().find(|b| b.agent_id == Some(id)).unwrap();
        let centre = (
            btn.border_box.x + btn.border_box.width * 0.5,
            btn.border_box.y + btn.border_box.height * 0.5,
        );
        assert_eq!(
            check(&tree, id),
            Actionability::Actionable { point: centre },
            "an uncovered button is clickable at its centre"
        );
    }

    #[test]
    fn actionability_overlay_div_occludes_button() {
        // The G12 hole: a plain opaque overlay div (no
        // role, no agent id) over the button. It must
        // occlude visually and block the click.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 background-color:#111111\"></div></div>"
            ),
            "Pay",
        );
        assert_eq!(
            check(&tree, id),
            Actionability::Occluded { by: None },
            "plain overlay div has no agent id, but still blocks"
        );
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let idx = paint_list
            .iter()
            .position(|item| item.agent_id == Some(id))
            .unwrap();
        assert_eq!(
            classify_visibility(&tree, &paint_list, idx, viewport()).visibility,
            VisibilityState::FullyOccluded,
            "opaque overlay marks the button fully occluded for the snapshot/taint path"
        );
    }

    #[test]
    fn actionability_transparent_overlay_blocks_pointer_not_visibility() {
        // Translucent overlay: the button stays visible in
        // the snapshot, but a human click would land on
        // the overlay, so the agent click must refuse.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 background-color:rgba(17,17,17,0.2)\"></div></div>"
            ),
            "Pay",
        );
        assert!(matches!(check(&tree, id), Actionability::Occluded { .. }));
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let idx = paint_list
            .iter()
            .position(|item| item.agent_id == Some(id))
            .unwrap();
        assert_eq!(
            classify_visibility(&tree, &paint_list, idx, viewport()).visibility,
            VisibilityState::Visible,
            "translucent surface does not hide the target visually"
        );
    }

    #[test]
    fn actionability_pointer_events_none_overlay_lets_click_through() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 background-color:rgba(17,17,17,0.2); pointer-events:none\"></div></div>"
            ),
            "Pay",
        );
        assert!(
            check(&tree, id).is_actionable(),
            "pointer-events:none overlay is transparent to hit-testing"
        );
    }

    #[test]
    fn actionability_pointer_events_auto_child_reblocks() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 pointer-events:none\">\
                 <div style=\"width:400px; height:200px; pointer-events:auto\"></div></div></div>"
            ),
            "Pay",
        );
        assert!(
            matches!(check(&tree, id), Actionability::Occluded { .. }),
            "explicit pointer-events:auto child blocks again under a none parent"
        );
    }

    #[test]
    fn actionability_partially_covered_button_picks_visible_point() {
        // Overlay covers the right 60% including the
        // centre; the left quadrant is genuinely visible
        // and must be chosen instead of refusing outright
        // or clicking through the overlay at the centre.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:80px; top:0; width:320px; height:200px; \
                 background-color:#111111\"></div></div>"
            ),
            "Pay",
        );
        match check(&tree, id) {
            Actionability::Actionable { point } => {
                assert!(
                    point.0 < 80.0,
                    "click point {point:?} must be on the uncovered left strip"
                );
            }
            other => panic!("partially covered button stays actionable, got {other:?}"),
        }
    }

    #[test]
    fn actionability_stale_epoch_is_rejected() {
        let (tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        assert_eq!(
            check_actionability(&tree, DomEpoch(7), id, viewport(), (0.0, 0.0)),
            Actionability::StaleEpoch {
                expected: DomEpoch(7),
                actual: DomEpoch(0),
            },
            "epoch mismatch aborts fail-safe, never retries blind"
        );
    }

    #[test]
    fn actionability_missing_target_fails_closed() {
        let (tree, _id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        assert_eq!(
            check(&tree, AgentNodeId(9999)),
            Actionability::Occluded { by: None },
            "unknown target is a refusal, not a pass"
        );
    }

    #[test]
    fn actionability_nan_rect_fails_closed() {
        let (mut tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        for b in &mut tree.boxes {
            if b.agent_id == Some(id) {
                b.border_box.width = f32::NAN;
            }
        }
        assert_eq!(
            check(&tree, id),
            Actionability::Occluded { by: None },
            "NaN geometry fails closed instead of panicking or passing"
        );
    }

    #[test]
    fn actionability_clipped_by_overflow_ancestor_reports_clipped() {
        let (tree, id) = tree_with_button(
            "<div style=\"position:relative; width:200px; height:50px; overflow:hidden\">\
             <button style=\"position:absolute; left:0; top:80px; width:100px; height:40px\">Pay</button></div>",
            "Pay",
        );
        assert_eq!(check(&tree, id), Actionability::Clipped);
    }

    #[test]
    fn actionability_target_clipped_by_scroll_container_reports_clipped() {
        // Button below the fold of a scroll container: not
        // actionable until the container scrolls it into
        // the clip, then actionable at the scrolled point.
        let (mut tree, id) = tree_with_button(
            "<div style=\"width:200px; height:50px; overflow:auto\">\
             <div style=\"height:100px\"></div>\
             <button style=\"width:100px; height:40px\">Pay</button></div>",
            "Pay",
        );
        assert_eq!(check(&tree, id), Actionability::Clipped);
        for b in &mut tree.boxes {
            if b.is_scroll_container() {
                b.scroll_offset = (0.0, 100.0);
            }
        }
        assert!(
            matches!(check(&tree, id), Actionability::Actionable { .. }),
            "after scrolling the container the button is clickable: {:?}",
            check(&tree, id)
        );
    }

    #[test]
    fn actionability_offscreen_below_viewport_reports_offscreen() {
        let (tree, id) = tree_with_button(
            &format!("<div style=\"padding-top:900px\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        assert_eq!(check(&tree, id), Actionability::Offscreen);
    }

    #[test]
    fn actionability_zero_height_target_reports_zero_area() {
        let (mut tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        for b in &mut tree.boxes {
            if b.agent_id == Some(id) {
                b.border_box.height = 0.0;
            }
        }
        assert_eq!(
            check(&tree, id),
            Actionability::ZeroArea,
            "height is checked too, not only width (SPEC G13)"
        );
    }

    #[test]
    fn actionability_disabled_button_reports_disabled() {
        let (tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\" disabled>Pay</button></div>"),
            "Pay",
        );
        assert_eq!(check(&tree, id), Actionability::Disabled);
    }

    #[test]
    fn actionability_opacity_below_taint_floor_reports_hidden() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}; opacity:0.1\">Pay</button></div>"
            ),
            "Pay",
        );
        assert_eq!(
            check(&tree, id),
            Actionability::Hidden,
            "below the taint opacity floor the agent cannot see it, so it cannot act on it"
        );
    }

    #[test]
    fn actionability_opacity_zero_overlay_still_blocks_pointer() {
        // A real browser delivers the click to an
        // opacity:0 overlay; hit-testing must not require
        // the overlay to paint visibly.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 opacity:0\"></div></div>"
            ),
            "Pay",
        );
        assert!(matches!(check(&tree, id), Actionability::Occluded { .. }));
    }

    #[test]
    fn actionability_pointer_events_none_target_fails_closed() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}; pointer-events:none\">Pay</button></div>"
            ),
            "Pay",
        );
        assert!(
            matches!(check(&tree, id), Actionability::Occluded { .. }),
            "a pointer-events:none target cannot be clicked by a human either"
        );
    }

    #[test]
    fn hit_test_topmost_returns_overlay_not_button_beneath() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:0; top:0; width:400px; height:200px; \
                 background-color:#111111\"></div></div>"
            ),
            "Pay",
        );
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let hit = hit_test_topmost(&paint_list, 100.0, 20.0).expect("overlay hit");
        assert_ne!(
            hit.agent_id,
            Some(id),
            "topmost hit is the overlay, not the button beneath it"
        );
        assert!(
            !tree.is_ancestor_or_self(
                tree.boxes
                    .iter()
                    .find(|b| b.agent_id == Some(id))
                    .unwrap()
                    .id,
                hit.box_id
            ),
            "overlay is not part of the button subtree"
        );
    }

    #[test]
    fn hit_test_human_click_span_resolves_to_button_ancestor() {
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\"><span>Pay now</span></button></div>"
            ),
            "Pay",
        );
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let btn = tree.boxes.iter().find(|b| b.agent_id == Some(id)).unwrap();
        let (cx, cy) = (
            btn.border_box.x + btn.border_box.width * 0.5,
            btn.border_box.y + btn.border_box.height * 0.5,
        );
        let hit = hit_test_topmost(&paint_list, cx, cy).expect("hit inside button");
        let resolved = interactive_ancestor(&tree, hit.box_id).expect("button ancestor");
        assert_eq!(
            resolved.agent_id,
            Some(id),
            "clicking the span/text inside a button activates the button"
        );
    }

    #[test]
    fn hit_test_rounded_clip_corner_misses_clipped_button() {
        // PR #84 review P3: the rasterizer clips the button
        // to the container's rounded shape (100x100,
        // radius 50 — a circle), so the pointer must miss
        // the corner cutouts the rectangular intersection
        // used to claim. (15, 15) is just inside the arc
        // (distance ~49.5 from the centre), (14, 14) just
        // outside it (~50.9).
        let (tree, id) = tree_with_button(
            "<div style=\"width:100px;height:100px;overflow:hidden;\
             border-radius:50px\">\
             <button style=\"width:100px;height:100px\">Pay</button></div>",
            "Pay",
        );
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let resolved_at = |x: f32, y: f32| {
            hit_test_topmost(&paint_list, x, y)
                .and_then(|hit| interactive_ancestor(&tree, hit.box_id))
                .and_then(|b| b.agent_id)
        };
        assert_eq!(
            resolved_at(15.0, 15.0),
            Some(id),
            "point inside the rounded clip hits the button"
        );
        assert_eq!(
            resolved_at(50.0, 50.0),
            Some(id),
            "centre still hits the button"
        );
        assert_ne!(
            resolved_at(14.0, 14.0),
            Some(id),
            "point in the clipped-away corner must not hit the button"
        );
        assert_ne!(
            resolved_at(2.0, 2.0),
            Some(id),
            "deep corner cutout must not hit the button"
        );
        // The snapshot spatial index shares the predicate,
        // so it agrees with the linear scan at the edge.
        let index = HitTestIndex::build(&paint_list, viewport());
        let mut budget = ActionabilityWorkBudget::with_limit(usize::MAX);
        for (x, y) in [(15.0, 15.0), (14.0, 14.0), (2.0, 2.0), (98.0, 98.0)] {
            let indexed = index
                .query(x, y, &mut budget)
                .expect("unbounded test budget")
                .map(|hit| hit.box_id);
            let scanned = hit_test_topmost(&paint_list, x, y).map(|hit| hit.box_id);
            assert_eq!(indexed, scanned, "index/scan mismatch at ({x}, {y})");
        }
    }

    #[test]
    fn hit_test_index_grid_points_match_topmost_scan() {
        // The snapshot index must return exactly the
        // topmost hit the linear scan returns, across
        // covered, uncovered, pointer-events:none, and
        // empty areas, including cell/viewport edges.
        let html = format!(
            "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
             <div style=\"position:absolute; left:80px; top:0; width:320px; height:200px; \
             background-color:rgba(17,17,17,0.2)\"></div>\
             <div style=\"position:absolute; left:0; top:100px; width:400px; height:100px; \
             pointer-events:none\"></div></div>\
             <button style=\"width:120px; height:36px\">Later</button>"
        );
        let doc = dom_css::Document::parse_simple_html("https://example.test", &html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let index = HitTestIndex::build(&paint_list, viewport());
        let mut budget = ActionabilityWorkBudget::with_limit(usize::MAX);
        for x in [
            0.0, 1.0, 40.0, 79.0, 80.0, 100.0, 127.0, 128.0, 129.0, 199.0, 200.0, 399.0, 400.0,
            640.0, 1279.0, 1280.0,
        ] {
            for y in [
                0.0, 1.0, 20.0, 39.0, 40.0, 99.0, 100.0, 127.0, 128.0, 199.0, 200.0, 400.0, 799.0,
                800.0,
            ] {
                let indexed = index
                    .query(x, y, &mut budget)
                    .expect("unbounded test budget")
                    .map(|hit| hit.box_id);
                let scanned = hit_test_topmost(&paint_list, x, y).map(|hit| hit.box_id);
                assert_eq!(indexed, scanned, "index/scan mismatch at ({x}, {y})");
            }
        }
    }

    #[test]
    fn actionability_budget_exhausted_reports_unverified_not_actionable() {
        let (tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        let paint_list = build_paint_list(&tree, viewport(), (0.0, 0.0));
        let index = HitTestIndex::build(&paint_list, viewport());
        let box_id = tree
            .boxes
            .iter()
            .find(|b| b.agent_id == Some(id))
            .unwrap()
            .id;
        let paint_idx = paint_list
            .iter()
            .position(|item| item.box_id == box_id)
            .unwrap();

        // One unit covers only the base cost of the
        // check; the ancestor walk then exhausts it.
        let mut budget = ActionabilityWorkBudget::with_limit(1);
        let result = check_actionability_budgeted(
            &tree,
            &paint_list,
            &index,
            &mut budget,
            DomEpoch(0),
            box_id,
            paint_idx,
            viewport(),
        );
        assert_eq!(result, Actionability::UnverifiedBudgetExhausted);
        assert!(!result.is_actionable(), "unverified must fail safe");
        assert_eq!(budget.spent(), budget.limit(), "spent never exceeds limit");

        // The same target verifies within a snapshot
        // budget, spending only a bounded slice of it.
        let mut budget = ActionabilityWorkBudget::for_snapshot(512);
        let result = check_actionability_budgeted(
            &tree,
            &paint_list,
            &index,
            &mut budget,
            DomEpoch(0),
            box_id,
            paint_idx,
            viewport(),
        );
        assert!(
            result.is_actionable(),
            "visible button verifies: {result:?}"
        );
        assert!(
            budget.spent() <= ACTIONABILITY_WORK_UNITS_PER_SNAPSHOT_NODE,
            "one ordinary check spends {} units",
            budget.spent()
        );
    }

    #[test]
    fn actionability_fixed_child_escaping_scroll_container_is_actionable() {
        // position:fixed inside an overflow:auto container,
        // placed outside the container's clip: fixed escapes
        // ancestor clip/scroll (PR5), so the button stays
        // clickable where it paints.
        let (tree, id) = tree_with_button(
            "<div style=\"width:200px; height:50px; overflow:auto\">\
             <div style=\"height:400px\"></div>\
             <button style=\"position:fixed; left:300px; top:100px; width:100px; height:40px\">Pay</button></div>",
            "Pay",
        );
        assert!(
            check(&tree, id).is_actionable(),
            "fixed child outside the scroll clip is actionable: {:?}",
            check(&tree, id)
        );
    }

    #[test]
    fn actionability_absolute_clip_escape_child_is_actionable() {
        // Static overflow:hidden ancestor is not the
        // containing block of the absolute button, so it
        // neither clips nor blocks it (clip-escape, PR5).
        let (tree, id) = tree_with_button(
            "<div style=\"width:200px; height:50px; overflow:hidden\">\
             <button style=\"position:absolute; left:300px; top:100px; width:100px; height:40px\">Pay</button></div>",
            "Pay",
        );
        assert!(
            check(&tree, id).is_actionable(),
            "clip-escaped absolute child is actionable: {:?}",
            check(&tree, id)
        );
    }

    #[test]
    fn actionability_clipped_occluder_does_not_block_target() {
        // The overlay's unclipped box covers the button, but
        // its own overflow:hidden ancestor clips it away:
        // hit-testing follows the clip stack, so the button
        // is not occluded by a box that never paints there.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button>\
                 <div style=\"position:absolute; left:300px; top:0; width:50px; height:50px; overflow:hidden\">\
                 <div style=\"position:absolute; left:-300px; top:0; width:400px; height:200px; \
                 background-color:#111111\"></div></div></div>"
            ),
            "Pay",
        );
        assert!(
            check(&tree, id).is_actionable(),
            "clipped-away overlay must not occlude: {:?}",
            check(&tree, id)
        );
    }

    #[test]
    fn actionability_partially_clipped_target_picks_point_inside_clip() {
        // Half the button is clipped by the container; the
        // visible half stays actionable and the click point
        // lies inside the clip, never in the clipped half.
        let (tree, id) = tree_with_button(
            "<div style=\"width:100px; height:100px; overflow:hidden\">\
             <button style=\"width:200px; height:40px\">Pay</button></div>",
            "Pay",
        );
        match check(&tree, id) {
            Actionability::Actionable { point } => {
                assert!(point.0 < 100.0, "point {point:?} inside the clip");
            }
            other => panic!("partially clipped button stays actionable, got {other:?}"),
        }
    }

    #[test]
    fn actionability_pointer_events_auto_target_under_none_parent_is_actionable() {
        // pointer-events is inherited but an explicit auto
        // on the target re-enables hit-testing for it, even
        // under a none parent (CSS UI): the button itself
        // is the descendant that opts back in.
        let (tree, id) = tree_with_button(
            &format!(
                "<div style=\"{STAGE}; pointer-events:none\">\
                 <button style=\"{BTN}; pointer-events:auto\">Pay</button></div>"
            ),
            "Pay",
        );
        assert!(
            check(&tree, id).is_actionable(),
            "explicit pointer-events:auto target is actionable: {:?}",
            check(&tree, id)
        );
    }

    #[test]
    fn actionability_stale_layout_epoch_scroll_without_dom_change_is_rejected() {
        // Scroll/resize/reflow moves only the layout epoch:
        // same DOM epoch, different layout epoch must refuse
        // fail-safe instead of clicking at stale geometry.
        let (mut tree, id) = tree_with_button(
            &format!("<div style=\"{STAGE}\"><button style=\"{BTN}\">Pay</button></div>"),
            "Pay",
        );
        tree.layout_epoch = LayoutPaintEpoch(2);
        assert_eq!(
            check_actionability_epochs(
                &tree,
                SnapshotEpochs {
                    dom: DomEpoch(0),
                    layout: LayoutPaintEpoch(1),
                },
                id,
                viewport(),
                (0.0, 0.0),
            ),
            Actionability::StaleLayoutEpoch {
                expected: LayoutPaintEpoch(1),
                actual: LayoutPaintEpoch(2),
            },
            "layout-only change invalidates the observed snapshot"
        );
        assert!(
            check_actionability_epochs(
                &tree,
                SnapshotEpochs {
                    dom: DomEpoch(0),
                    layout: LayoutPaintEpoch(2),
                },
                id,
                viewport(),
                (0.0, 0.0),
            )
            .is_actionable(),
            "matching epoch pair stays actionable"
        );
    }
}
