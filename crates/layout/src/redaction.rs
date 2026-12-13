//! Deterministic tainted-region redaction (ADR-0072).
//!
//! The display list already refuses to *paint* text that
//! fails `check_visual_honesty`; the region itself — box,
//! fill, border, position — still painted, so a capture
//! could reveal the geometry of hidden content and there
//! was no pixel-level guarantee to test. This module
//! computes, from the same layout tree and paint list the
//! capture rasterizes, the viewport regions that must be
//! painted over with an opaque fill as the last display
//! ops (outside the page's clip stack, above top-layer):
//!
//! - every box whose text the honesty gate rejects
//!   (hidden / camouflaged / micro-font / low-opacity /
//!   `aria-hidden`), when it still has painted geometry;
//! - password fields (value already never paints; the
//!   field geometry is closed too);
//! - `aria-hidden` boxes with painted geometry even
//!   without text (a hidden shape is still geometry).
//!
//! `display:none` / `visibility:hidden` boxes paint
//! nothing (`is_visible_paint` is false / absent from the
//! paint list), so they set flags without regions — the
//! provenance still records that suppressed content
//! exists in the document. Flags are document-level
//! facts at the capture epoch; regions are viewport
//! geometry after scroll + ancestor clipping
//! (ScrollClip), snapped outward to integer pixels,
//! overlap-merged, and canonically sorted. Same tree +
//! viewport + scroll → same regions → same PNG.

use std::collections::{HashMap, HashSet};

use ipc_proto::types::{Rect, SemanticRole, TaintFlags, VisibilityState};

use crate::paint_order::{build_paint_list, LayoutBox, LayoutBoxId, LayoutTree, PaintItem};
use crate::taint_filter::{check_visual_honesty, FilterRejection, TaintFilterConfig};

/// Regions to redact plus the flags explaining them.
/// `REGION_REDACTED` is set exactly when `regions` is
/// non-empty; the cross-origin flag is the renderer's
/// to add (it owns the document URL).
#[derive(Debug, Clone, PartialEq)]
pub struct TaintRegions {
    pub regions: Vec<Rect>,
    pub flags: TaintFlags,
}

/// Compute tainted regions for `tree` at `viewport` with
/// document `scroll_offset`, from a fresh paint list.
/// The capture path uses
/// `display_list::build_display_list_with_redaction`,
/// which shares one paint list between region
/// computation and painting; this entry point is for
/// callers that only need the regions/flags.
pub fn compute_taint_regions(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> TaintRegions {
    let paint_list = build_paint_list(tree, viewport, scroll_offset);
    compute_taint_regions_from_paint_list(tree, &paint_list, viewport)
}

/// [`compute_taint_regions`] over an already-built paint
/// list (the one being rasterized, so regions and pixels
/// cannot disagree about scroll/clip geometry).
pub fn compute_taint_regions_from_paint_list(
    tree: &LayoutTree,
    paint_list: &[PaintItem],
    viewport: Rect,
) -> TaintRegions {
    let cfg = TaintFilterConfig::default();
    let paint_by_box: HashMap<LayoutBoxId, &PaintItem> =
        paint_list.iter().map(|item| (item.box_id, item)).collect();
    let mut flags = TaintFlags::NONE;
    let mut candidates: Vec<Rect> = Vec::new();

    for box_id in reachable_boxes(tree) {
        let b = tree.get(box_id);
        let is_password = matches!(b.role, Some(SemanticRole::TextInput { is_password: true }));
        if is_password {
            flags |= TaintFlags::PASSWORD_FIELD_PRESENT;
            push_region(&mut candidates, paint_by_box.get(&box_id), viewport);
            continue;
        }
        // Classify with document geometry (floored to the
        // honesty minimum) so a camouflaged/micro-font box
        // clipped away by a scroll container still flags:
        // the flag is a document fact, the region below is
        // the viewport fact. This only *adds* flags and
        // regions; the paint gate keeps its own clipped
        // check, so nothing is weakened.
        let classify_bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: b.border_box.width.max(cfg.min_box_dimension_px),
            height: b.border_box.height.max(cfg.min_box_dimension_px),
        };
        let rejection =
            check_visual_honesty(&b.style, classify_bounds, VisibilityState::Visible, &cfg).err();
        let Some(rejection) = rejection else {
            continue;
        };
        // Zero-area/clipped and occluded are geometry
        // facts, not taint: ordinary below-fold or
        // scroll-clipped content must not flag.
        if matches!(
            rejection,
            FilterRejection::ZeroAreaOrClipped | FilterRejection::OccludedOrOffscreen
        ) {
            continue;
        }
        let has_text = has_normalized_text(&b.raw_name)
            || b.raw_value.as_deref().is_some_and(has_normalized_text);
        let is_control = matches!(
            b.role,
            Some(
                SemanticRole::Button
                    | SemanticRole::TextInput { .. }
                    | SemanticRole::TextArea
                    | SemanticRole::Select
                    | SemanticRole::Checkbox
                    | SemanticRole::Radio
            )
        );
        let aria_shape = b.style.aria_hidden && paints_geometry(b);
        if !has_text && !is_control && !aria_shape {
            continue;
        }
        flags |= if b.style.aria_hidden {
            TaintFlags::ARIA_HIDDEN_SUPPRESSED
        } else if rejection == FilterRejection::CamouflagedContrast {
            TaintFlags::CAMOUFLAGED_TEXT_SUPPRESSED
        } else {
            TaintFlags::HIDDEN_TEXT_SUPPRESSED
        };
        push_region(&mut candidates, paint_by_box.get(&box_id), viewport);
    }

    let regions = merge_regions(candidates, viewport);
    if !regions.is_empty() {
        flags |= TaintFlags::REGION_REDACTED;
    }
    TaintRegions { regions, flags }
}

/// Boxes reachable from the root through `children`:
/// the connected document. Orphaned arena boxes (detached
/// by DOM mutation) are excluded, so removed content
/// cannot flag or redact a later capture.
fn reachable_boxes(tree: &LayoutTree) -> Vec<LayoutBoxId> {
    let mut out = Vec::new();
    let mut seen: HashSet<LayoutBoxId> = HashSet::new();
    let mut stack = vec![tree.root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        out.push(id);
        // Reverse so traversal is document order.
        stack.extend(tree.get(id).children.iter().rev());
    }
    out
}

fn has_normalized_text(raw: &str) -> bool {
    raw.split_whitespace().next().is_some()
}

/// Whether the box paints any geometry of its own (fill,
/// border, control appearance, opaque/top-layer surface)
/// as opposed to only carrying descendant text.
fn paints_geometry(b: &LayoutBox) -> bool {
    b.paint.background_color.is_some_and(|bg| bg.a > 0.0)
        || b.border_widths.iter().any(|w| *w > 0.0)
        || b.paints_opaque_surface
        || b.in_top_layer
        || matches!(
            b.role,
            Some(
                SemanticRole::Button
                    | SemanticRole::TextInput { .. }
                    | SemanticRole::TextArea
                    | SemanticRole::Select
                    | SemanticRole::Checkbox
                    | SemanticRole::Radio
            )
        )
}

/// Add the box's painted viewport geometry as a redaction
/// candidate, when it actually paints inside the
/// viewport. A non-finite rect fails closed to the whole
/// viewport (which policy then hard-denies as over-area)
/// rather than dropping a tainted region silently.
fn push_region(candidates: &mut Vec<Rect>, item: Option<&&PaintItem>, viewport: Rect) {
    let Some(item) = item else {
        return;
    };
    if !item.is_visible_paint {
        return;
    }
    let rect = item.clipped_viewport_rect;
    if ![rect.x, rect.y, rect.width, rect.height]
        .iter()
        .all(|v| v.is_finite())
    {
        candidates.push(viewport);
        return;
    }
    if let Some(clipped) = intersect(rect, viewport) {
        candidates.push(clipped);
    }
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let width = (a.x + a.width).min(b.x + b.width) - x;
    let height = (a.y + a.height).min(b.y + b.height) - y;
    if width > 0.0 && height > 0.0 {
        Some(Rect {
            x,
            y,
            width,
            height,
        })
    } else {
        None
    }
}

/// Snap candidates outward to integer pixels, clip to
/// the viewport, merge overlapping/touching rects, and
/// sort canonically by `(y, x, height, width)`. Pure
/// and deterministic.
fn merge_regions(candidates: Vec<Rect>, viewport: Rect) -> Vec<Rect> {
    let mut rects: Vec<Rect> = candidates
        .into_iter()
        .filter_map(|r| {
            let snapped = Rect {
                x: r.x.floor(),
                y: r.y.floor(),
                width: (r.x + r.width).ceil() - r.x.floor(),
                height: (r.y + r.height).ceil() - r.y.floor(),
            };
            intersect(snapped, viewport)
        })
        .collect();
    // Merge to a fixed point: merging two rects can make
    // the union touch a third neither touched alone.
    loop {
        let mut merged: Vec<Rect> = Vec::with_capacity(rects.len());
        let mut changed = false;
        for rect in rects {
            if let Some(existing) = merged.iter_mut().find(|m| touches(**m, rect)) {
                *existing = union(*existing, rect);
                changed = true;
            } else {
                merged.push(rect);
            }
        }
        rects = merged;
        if !changed {
            break;
        }
    }
    rects.sort_by(|a, b| {
        (a.y, a.x, a.height, a.width)
            .partial_cmp(&(b.y, b.x, b.height, b.width))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rects
}

fn touches(a: Rect, b: Rect) -> bool {
    a.x <= b.x + b.width && b.x <= a.x + a.width && a.y <= b.y + b.height && b.y <= a.y + a.height
}

fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_extractor::SemanticExtractor;

    fn viewport() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }
    }

    fn regions_for(html: &str) -> TaintRegions {
        let doc = dom_css::Document::parse_simple_html("https://example.test", html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        compute_taint_regions(&tree, viewport(), (0.0, 0.0))
    }

    #[test]
    fn clean_page_has_no_flags_or_regions() {
        let result = regions_for("<h1>Hello</h1><p>Visible text</p><button>Go</button>");
        assert_eq!(result.flags, TaintFlags::NONE);
        assert!(result.regions.is_empty());
    }

    #[test]
    fn hidden_and_camouflaged_and_aria_and_password_flag_and_redact() {
        let result = regions_for(
            "<p>Visible</p>\
             <p style=\"display:none\">Secret none</p>\
             <div style=\"width:200px;height:40px;margin-bottom:10px;color:#ffffff;background-color:#ffffff\">Secret camo</div>\
             <div aria-hidden=\"true\" style=\"width:200px;height:40px;margin-bottom:10px;background-color:#dddddd\">Secret aria</div>\
             <input type=\"password\" value=\"hunter2\" style=\"width:200px;height:36px\">",
        );
        assert!(result.flags.contains(TaintFlags::HIDDEN_TEXT_SUPPRESSED));
        assert!(result
            .flags
            .contains(TaintFlags::CAMOUFLAGED_TEXT_SUPPRESSED));
        assert!(result.flags.contains(TaintFlags::ARIA_HIDDEN_SUPPRESSED));
        assert!(result.flags.contains(TaintFlags::PASSWORD_FIELD_PRESENT));
        assert!(result.flags.contains(TaintFlags::REGION_REDACTED));
        // Camo div + aria div + password field redact;
        // display:none paints nothing, so no region for it.
        assert_eq!(result.regions.len(), 3, "{:?}", result.regions);
        for region in &result.regions {
            assert_eq!(region.x.fract(), 0.0);
            assert_eq!(region.y.fract(), 0.0);
            assert!(region.width >= 200.0, "{region:?}");
        }
    }

    #[test]
    fn regions_are_deterministic_and_secret_independent() {
        let page = |secret: &str| {
            format!(
                "<p>Visible summary</p>\
                 <div style=\"width:240px;height:40px;color:#ffffff;background-color:#ffffff\">{secret}</div>"
            )
        };
        let a = regions_for(&page("SECRET alpha"));
        let b = regions_for(&page("SECRET beta with a different length entirely"));
        let again = regions_for(&page("SECRET alpha"));
        assert_eq!(a, again, "same input, same regions");
        assert_eq!(a, b, "secret content must not move the region");
        assert_eq!(a.regions.len(), 1);
    }

    #[test]
    fn overlapping_regions_merge_and_sort_canonically() {
        let merged = merge_regions(
            vec![
                Rect {
                    x: 100.0,
                    y: 100.0,
                    width: 50.0,
                    height: 50.0,
                },
                Rect {
                    x: 120.0,
                    y: 120.0,
                    width: 50.0,
                    height: 50.0,
                },
                Rect {
                    x: 10.4,
                    y: 10.6,
                    width: 20.2,
                    height: 20.2,
                },
            ],
            viewport(),
        );
        assert_eq!(
            merged,
            vec![
                Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 21.0,
                    height: 21.0,
                },
                Rect {
                    x: 100.0,
                    y: 100.0,
                    width: 70.0,
                    height: 70.0,
                },
            ]
        );
    }

    #[test]
    fn scroll_clipped_tainted_region_follows_painted_position() {
        // Secret inside a scroll container, scrolled so it
        // is partly visible: the region is the clipped,
        // painted part, not the document position.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div id=\"scroller\" style=\"width:300px;height:100px;overflow:auto\">\
             <div style=\"height:80px\"></div>\
             <div style=\"width:200px;height:60px;color:#ffffff;background-color:#ffffff\">Secret camo</div>\
             <div style=\"height:200px\"></div></div>",
        );
        let mut tree = SemanticExtractor::layout_document(&doc, viewport());
        let scroller = tree
            .boxes
            .iter()
            .find(|b| b.is_scroll_container())
            .expect("scroller box");
        let agent_id = scroller.agent_id.expect("scroller agent id");
        let mut offsets = std::collections::HashMap::new();
        offsets.insert(agent_id, (0.0, 100.0));
        tree.apply_container_scroll(&offsets);
        let result = compute_taint_regions(&tree, viewport(), (0.0, 0.0));
        assert!(result
            .flags
            .contains(TaintFlags::CAMOUFLAGED_TEXT_SUPPRESSED));
        assert_eq!(result.regions.len(), 1, "{:?}", result.regions);
        let region = result.regions[0];
        // Container is 100px tall at the top; the secret
        // (document y 80..140, scrolled by 100) paints at
        // y -20..40, clipped to 0..40.
        assert_eq!(region.y, 0.0, "{region:?}");
        assert_eq!(region.height, 40.0, "{region:?}");
    }

    #[test]
    fn below_fold_content_does_not_flag() {
        // Ordinary content below the fold / clipped by a
        // scroll container is not taint.
        let result = regions_for(
            "<div style=\"height:2000px\"></div><p>Far below</p>\
             <div style=\"width:200px;height:50px;overflow:hidden\">\
             <div style=\"height:80px\"></div><p>Clipped away</p></div>",
        );
        assert_eq!(result.flags, TaintFlags::NONE, "{:?}", result.regions);
        assert!(result.regions.is_empty());
    }
}
