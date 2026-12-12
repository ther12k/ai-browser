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
    build_paint_list, hit_test_topmost, intersect_rect, LayoutTree, PaintItem,
};
use crate::taint_filter::TaintFilterConfig;
use ipc_proto::types::{AgentNodeId, DomEpoch, Rect};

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
}

impl Actionability {
    pub fn is_actionable(&self) -> bool {
        matches!(self, Actionability::Actionable { .. })
    }
}

/// Check whether `target` can be acted on in `tree` at
/// `expected_epoch`, building the paint list for the
/// given viewport/scroll. Snapshot extraction uses the
/// paint-list-sharing variant below so the list is built
/// once per snapshot, not once per node.
pub fn check_actionability(
    tree: &LayoutTree,
    expected_epoch: DomEpoch,
    target: AgentNodeId,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> Actionability {
    let paint_list = build_paint_list(tree, viewport, scroll_offset);
    check_actionability_with_paint_list(tree, &paint_list, expected_epoch, target, viewport)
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
    // 1. Epoch binding first, before anything else: the
    //    agent's observation and this layout must be the
    //    same page state. No "epoch 0 means ignore"
    //    shortcut — `layout_document` without an epoch
    //    records `DomEpoch(0)` and only matches a caller
    //    that honestly expects 0.
    if expected_epoch != tree.epoch {
        return Actionability::StaleEpoch {
            expected: expected_epoch,
            actual: tree.epoch,
        };
    }
    if !rect_is_finite(viewport) {
        return Actionability::Occluded { by: None };
    }

    // 2. Missing target fails closed. The old renderer
    //    treated `hit == None` as "not occluded, proceed"
    //    (SPEC G13); here every absence is a refusal.
    let Some(target_box) = tree.boxes.iter().find(|b| b.agent_id == Some(target)) else {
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
    //    unexpected) fails closed.
    let Some(item) = paint_list.iter().find(|item| item.box_id == target_box.id) else {
        return Actionability::Occluded { by: None };
    };
    if !rect_is_finite(item.viewport_rect) || !rect_is_finite(item.clipped_viewport_rect) {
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
    for (index, (x, y)) in candidates.iter().enumerate() {
        match hit_test_topmost(paint_list, *x, *y) {
            Some(hit) if tree.is_ancestor_or_self(target_box.id, hit.box_id) => {
                return Actionability::Actionable { point: (*x, *y) };
            }
            Some(hit) if index == 0 => {
                centre_blocker = hit.agent_id;
            }
            Some(_) => {}
            None => {}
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
}
