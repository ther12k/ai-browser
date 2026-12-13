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
//! (ScrollClip), quantized outward to a fixed grid
//! (so the mask does not trace the exact geometry of
//! the tainted element), overlap-merged, and
//! canonically sorted. Same tree + viewport + scroll →
//! same regions → same PNG.

use std::collections::{HashMap, HashSet};

use ipc_proto::types::{
    Rect, SemanticRole, TaintFlags, VisibilityState, REDACTION_GRID_PX as GRID_PX,
    REDACTION_WIDTH_BUCKET_PX,
};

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
    // Bound candidate memory before any merge work: one
    // past the cap is enough for merge_regions to fail
    // closed to the whole viewport.
    if candidates.len() > MAX_REDACTION_CANDIDATES {
        return;
    }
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

/// Mask quantization grid (CSS px), the
/// `ipc_proto` coarse disclosure policy (ADR-0077).
/// Region origin
/// floors to this grid; mask width is a whole number
/// of [`REDACTION_MIN_WIDTH_PX`] buckets and height a
/// whole number of grid rows, with a minimum mask of
/// one bucket wide / one row tall. The 16px grid of
/// loop 1 still leaked geometry: an automatic/inline
/// box grows with secret length and a wrapping box
/// grows a line at a time, both visible at 16px
/// resolution. At 64px origin / 256px width buckets /
/// 64px height rows, secret swaps that change the
/// element's exact size produce the identical mask
/// (Dot #88 loop 2 P2-02; pinned by tests).
pub const REDACTION_GRID_PX: f32 = GRID_PX as f32;

/// Minimum mask width and width bucket (CSS px): mask
/// widths are multiples of this, so inline/automatic
/// secret length is visible only in 256px steps.
pub const REDACTION_MIN_WIDTH_PX: f32 = REDACTION_WIDTH_BUCKET_PX as f32;

/// Cap on redaction candidates fed to the merge. Past
/// it the merge fails closed to the whole viewport
/// (policy then hard-denies the over-area frame)
/// instead of doing unbounded work on an adversarial
/// page (Dot P2-03).
pub const MAX_REDACTION_CANDIDATES: usize = 1024;

/// Explicit work budget for the spatial merge (cell
/// scans + candidate comparisons). Dense-overlap
/// adversarial input that would exceed it fails closed
/// to the whole viewport instead of burning unbounded
/// CPU (Dot #88 loop 2 P2-03). Generous for legitimate
/// pages: 1024 candidates over a 4096px viewport touch
/// at most ~64x64 cells each in the worst case, and
/// merged-away IDs are removed from the index (below),
/// so real comparisons stay far under this.
pub const MAX_MERGE_WORK: usize = 1 << 20;

/// Quantize candidates outward to the fixed grid, clip
/// to the viewport, merge overlapping rects, and sort
/// canonically by `(y, x, height, width)`. Pure and
/// deterministic, with work bounded by
/// [`MAX_REDACTION_CANDIDATES`]: over-cap input fails
/// closed to the whole viewport before any merging.
fn merge_regions(candidates: Vec<Rect>, viewport: Rect) -> Vec<Rect> {
    merge_regions_with_budget(candidates, viewport, MAX_MERGE_WORK)
}

fn merge_regions_with_budget(
    candidates: Vec<Rect>,
    viewport: Rect,
    work_budget: usize,
) -> Vec<Rect> {
    if candidates.len() > MAX_REDACTION_CANDIDATES {
        return vec![viewport];
    }
    let grid = REDACTION_GRID_PX;
    let mut rects: Vec<Rect> = candidates
        .into_iter()
        .filter_map(|r| {
            if ![r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite()) {
                return Some(viewport);
            }
            let x = (r.x / grid).floor() * grid;
            let y = (r.y / grid).floor() * grid;
            // Fixed-bucket mask size anchored at the
            // quantized origin: width in whole 256px
            // buckets (minimum one), height in whole
            // 64px rows (minimum one). Exact element
            // size — hence secret length / line count —
            // does not survive quantization.
            let raw_width = (r.x + r.width) - x;
            let raw_height = (r.y + r.height) - y;
            let quantized = Rect {
                x,
                y,
                width: (raw_width / REDACTION_MIN_WIDTH_PX).ceil() * REDACTION_MIN_WIDTH_PX,
                height: (raw_height / grid).ceil() * grid,
            };
            intersect(quantized, viewport)
        })
        .collect();
    rects.sort_by(|a, b| {
        (a.y, a.x, a.height, a.width)
            .partial_cmp(&(b.y, b.x, b.height, b.width))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rects.dedup();
    // Spatial-grid merge: each rect is inserted into the
    // 64px cells it covers and only compared against
    // rects sharing a cell. A union that expands is
    // re-queried until stable; every merge shrinks the
    // live count, so total work stays bounded by the
    // candidate cap — no fixed-point rescan of the
    // whole list. Touching edges do not merge (the
    // provenance contract forbids overlap, not contact),
    // which keeps quantized neighbours distinct.
    const CELL: f32 = 64.0;
    let cells_of = |r: Rect| {
        let x0 = (r.x / CELL).floor() as i32;
        let y0 = (r.y / CELL).floor() as i32;
        let x1 = ((r.x + r.width) / CELL).ceil() as i32;
        let y1 = ((r.y + r.height) / CELL).ceil() as i32;
        (x0, y0, x1, y1)
    };
    let mut merged: Vec<Option<Rect>> = Vec::new();
    let mut index: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    // Explicit work budget (Dot P2-03): every cell scan
    // and candidate comparison counts; exceeding the
    // budget fails closed to the whole viewport.
    let mut work: usize = 0;
    for rect in rects {
        let mut current = rect;
        loop {
            let (x0, y0, x1, y1) = cells_of(current);
            let mut hits: Vec<usize> = Vec::new();
            for cy in y0..y1 {
                for cx in x0..x1 {
                    work += 1;
                    if work > work_budget {
                        return vec![viewport];
                    }
                    if let Some(ids) = index.get(&(cx, cy)) {
                        hits.extend(ids.iter().copied());
                    }
                }
            }
            hits.sort_unstable();
            hits.dedup();
            let mut grew = false;
            for id in hits {
                work += 1;
                if work > work_budget {
                    return vec![viewport];
                }
                if let Some(existing) = merged[id] {
                    if overlaps(existing, current) {
                        current = requantize(union(existing, current), viewport);
                        merged[id] = None;
                        // Remove the merged-away ID from
                        // every index cell it occupied:
                        // stale IDs otherwise accumulate
                        // and every later query rescans
                        // them (Dot P2-03).
                        let (ex0, ey0, ex1, ey1) = cells_of(existing);
                        for cy in ey0..ey1 {
                            for cx in ex0..ex1 {
                                work += 1;
                                if work > work_budget {
                                    return vec![viewport];
                                }
                                if let Some(ids) = index.get_mut(&(cx, cy)) {
                                    ids.retain(|&kept| kept != id);
                                }
                            }
                        }
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }
        let id = merged.len();
        merged.push(Some(current));
        let (x0, y0, x1, y1) = cells_of(current);
        for cy in y0..y1 {
            for cx in x0..x1 {
                work += 1;
                if work > work_budget {
                    return vec![viewport];
                }
                index.entry((cx, cy)).or_default().push(id);
            }
        }
    }
    let mut out: Vec<Rect> = merged.into_iter().flatten().collect();
    out.sort_by(|a, b| {
        (a.y, a.x, a.height, a.width)
            .partial_cmp(&(b.y, b.x, b.height, b.width))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Expand a merged union back to the coarse policy
/// (ADR-0077): merging two bucket masks offset on the
/// grid can yield a width/height that is not a whole
/// bucket/row, which would both leak finer geometry
/// and fail receive-side validation. Expansion is
/// outward-only and clipped to the viewport (edge
/// clip is the policy's one exception); the merge
/// loop re-queries after growth, so overlaps the
/// expansion creates are merged in turn.
fn requantize(rect: Rect, viewport: Rect) -> Rect {
    let expanded = Rect {
        x: rect.x,
        y: rect.y,
        width: (rect.width / REDACTION_MIN_WIDTH_PX).ceil() * REDACTION_MIN_WIDTH_PX,
        height: (rect.height / REDACTION_GRID_PX).ceil() * REDACTION_GRID_PX,
    };
    intersect(expanded, viewport).unwrap_or(viewport)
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
        // display:none paints nothing, so no region for
        // it. Coarse 256x64 masks of the aria div and
        // password field overlap and merge into one.
        assert_eq!(result.regions.len(), 2, "{:?}", result.regions);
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
    fn merged_offset_buckets_requantize_to_coarse_policy() {
        // ADR-0077: two 256px-bucket masks offset by
        // 192px merge to a 448px union — finer than the
        // policy and invalid on receipt. The merge must
        // re-quantize outward to a whole bucket.
        let merged = merge_regions(
            vec![
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 200.0,
                    height: 40.0,
                },
                Rect {
                    x: 192.0,
                    y: 0.0,
                    width: 200.0,
                    height: 40.0,
                },
            ],
            viewport(),
        );
        assert_eq!(merged.len(), 1, "{merged:?}");
        let region = merged[0];
        assert_eq!(region.x % REDACTION_GRID_PX, 0.0);
        assert_eq!(region.y % REDACTION_GRID_PX, 0.0);
        assert!(
            region.width % REDACTION_MIN_WIDTH_PX == 0.0
                || region.x + region.width == viewport().width,
            "{region:?}"
        );
        assert_eq!(region.height % REDACTION_GRID_PX, 0.0);
        // And it covers both inputs.
        assert!(region.x <= 0.0 && region.x + region.width >= 392.0);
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
        // Quantized to 64px origin / 256px width bucket
        // / 64px height rows, then overlap-merged: exact
        // input geometry is gone.
        assert_eq!(
            merged,
            vec![
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 256.0,
                    height: 64.0,
                },
                Rect {
                    x: 64.0,
                    y: 64.0,
                    width: 256.0,
                    height: 128.0,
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
        // Painted part is 40px; the mask quantizes to a
        // 64px row, never the exact clip height.
        assert_eq!(region.height, 64.0, "{region:?}");
    }

    #[test]
    fn mask_geometry_secret_independent_variable_container() {
        // Dot P2-02: container geometry varies with the
        // secret (123x29 vs 127x33) yet the quantized
        // mask is identical, so mask size cannot leak
        // secret length.
        let page = |w: u32, h: u32, secret: &str| {
            format!(
                "<p>Visible</p><div style=\"width:{w}px;height:{h}px;overflow:hidden;\
                 color:#ffffff;background-color:#ffffff\">{secret}</div>"
            )
        };
        let a = regions_for(&page(123, 29, "SECRET a"));
        let b = regions_for(&page(127, 33, "SECRET a much longer secret value here"));
        assert_eq!(a.regions.len(), 1, "{:?}", a.regions);
        assert_eq!(a.regions, b.regions);
        assert_eq!(a.regions[0].width % REDACTION_GRID_PX, 0.0);
        assert_eq!(a.regions[0].height % REDACTION_GRID_PX, 0.0);
    }

    #[test]
    fn mask_identical_across_secret_swap_automatic_inline_wrapping() {
        // Dot #88 loop 2 P2-02: element geometry grows
        // with the secret in all three sizing modes; the
        // mask must not. Short vs long secret, same page
        // otherwise, identical regions.
        let cases: [(&str, &str, &str); 3] = [
            // Automatic block width/height.
            (
                "automatic",
                "<div style=\"color:#ffffff;background-color:#ffffff\">SECRET a</div>",
                "<div style=\"color:#ffffff;background-color:#ffffff\">SECRET a considerably longer secret value</div>",
            ),
            // Inline box sized by its text.
            (
                "inline",
                "<p>Visible <span style=\"color:#ffffff;background-color:#ffffff\">SECRET a</span></p>",
                "<p>Visible <span style=\"color:#ffffff;background-color:#ffffff\">SECRET a longer value</span></p>",
            ),
            // Wrapping box: more lines for the long secret.
            (
                "wrapping",
                "<div style=\"width:180px;color:#ffffff;background-color:#ffffff\">SECRET a</div>",
                "<div style=\"width:180px;color:#ffffff;background-color:#ffffff\">SECRET a longer secret value wrapping lines</div>",
            ),
        ];
        for (name, short, long) in cases {
            let a = regions_for(short);
            let b = regions_for(long);
            assert_eq!(a.regions.len(), 1, "{name} short: {:?}", a.regions);
            assert_eq!(b.regions.len(), 1, "{name} long: {:?}", b.regions);
            assert_eq!(a.regions, b.regions, "{name}: mask leaks secret geometry");
            // Width is a whole bucket, or clipped by the
            // viewport edge (automatic full-width box).
            assert!(
                a.regions[0].width % REDACTION_MIN_WIDTH_PX == 0.0
                    || a.regions[0].x + a.regions[0].width == viewport().width,
                "{name}: {:?}",
                a.regions[0]
            );
            assert_eq!(a.regions[0].height % REDACTION_GRID_PX, 0.0, "{name}");
        }
    }

    #[test]
    fn merge_regions_dense_overlap_and_budget_fail_closed() {
        // Dot #88 loop 2 P2-03: dense overlapping chain
        // at the candidate cap merges to one union with
        // stale IDs removed from the index (no rescan
        // blowup), and a tiny work budget fails closed
        // to the whole viewport.
        let dense: Vec<Rect> = (0..MAX_REDACTION_CANDIDATES)
            .map(|i| Rect {
                x: (i % 32) as f32 * 8.0,
                y: (i / 32) as f32 * 8.0,
                width: 400.0,
                height: 300.0,
            })
            .collect();
        let merged = merge_regions(dense.clone(), viewport());
        assert_eq!(merged.len(), 1, "{merged:?}");
        assert_eq!(
            merge_regions_with_budget(dense, viewport(), 16),
            vec![viewport()],
            "over-budget merge fails closed"
        );
    }

    #[test]
    fn merge_regions_adversarial_input_work_bounded() {
        // Dot P2-03: far over the candidate cap fails
        // closed to the whole viewport, no merge work.
        let many: Vec<Rect> = (0..100_000)
            .map(|i| Rect {
                x: (i % 800) as f32,
                y: (i / 800) as f32,
                width: 4.0,
                height: 4.0,
            })
            .collect();
        assert_eq!(merge_regions(many, viewport()), vec![viewport()]);
        // At the cap, separated rects merge correctly
        // via the spatial grid (no quadratic rescan).
        let grid: Vec<Rect> = (0..MAX_REDACTION_CANDIDATES)
            .map(|i| Rect {
                x: (i % 32) as f32 * 25.0,
                y: (i / 32) as f32 * 18.0,
                width: 8.0,
                height: 8.0,
            })
            .collect();
        let merged = merge_regions(grid, viewport());
        assert!(!merged.is_empty());
        for (i, a) in merged.iter().enumerate() {
            for b in &merged[i + 1..] {
                assert!(!overlaps(*a, *b), "merged regions overlap: {a:?} {b:?}");
            }
        }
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
