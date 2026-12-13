//! Display-list builder (PR #73): `LayoutTree` + paint order
//! → compositor [`DisplayList`] for deterministic headless
//! capture. This is the same paint order the headed/SOM
//! paths use, so a capture shows what the snapshot claims.
//!
//! Taint rule: text is emitted only for boxes that pass the
//! same visual-honesty checks as the semantic snapshot
//! (`check_visual_honesty` with the default
//! `TaintFilterConfig`). Hidden, camouflaged, micro-font,
//! near-transparent, or `aria-hidden` text therefore cannot
//! leak into a capture beyond what the snapshot already
//! exposes. Background fills still paint (shape without
//! text), and occluded text is covered by later paint ops
//! in paint order.
//!
//! Agent frames additionally redact the tainted regions
//! themselves (ADR-0072): [`build_display_list_with_redaction`]
//! appends an opaque fill over every region
//! `redaction::compute_taint_regions_from_paint_list`
//! reports, as the last ops, after every clip is closed —
//! page paint, including top-layer, cannot overpaint it.
//! The plain [`build_display_list`] stays unredacted for
//! host-side fixture/golden comparison only; it must not
//! produce agent-facing frames.

use compositor::raster::{DisplayList, DisplayOp, RectF, Rgba8, TextAlign, MAX_CLIP_DEPTH};
use ipc_proto::types::{Rect, SemanticRole};

use crate::paint_order::{build_paint_list, ClipEntry, LayoutTree};
use crate::style_parser::{Rgba, TextAlignValue};
use crate::taint_filter::{check_visual_honesty, TaintFilterConfig};

fn to_rgba8(color: Rgba, opacity: f32) -> Rgba8 {
    Rgba8 {
        r: color.r,
        g: color.g,
        b: color.b,
        a: (color.a.clamp(0.0, 1.0) * opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
    }
}

fn rect_f(rect: Rect) -> RectF {
    RectF {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

const CONTROL_BORDER: Rgba8 = Rgba8 {
    r: 118,
    g: 118,
    b: 118,
    a: 255,
};
const CONTROL_FILL: Rgba8 = Rgba8 {
    r: 240,
    g: 240,
    b: 240,
    a: 255,
};
const INPUT_FILL: Rgba8 = Rgba8 {
    r: 255,
    g: 255,
    b: 255,
    a: 255,
};
const CHECKED_FILL: Rgba8 = Rgba8 {
    r: 37,
    g: 99,
    b: 235,
    a: 255,
};
const LINK_COLOR: Rgba = Rgba {
    r: 0x38,
    g: 0x48,
    b: 0x8f,
    a: 1.0,
};
const PLACEHOLDER_COLOR: Rgba = Rgba {
    r: 117,
    g: 117,
    b: 117,
    a: 1.0,
};

/// Collapse a clip stack deeper than the raster cap by
/// intersecting the outermost entries into one square
/// clip (PR5). Rect-exact; only the rounded corners of
/// the merged outer clippers are lost, and only past
/// `MAX_CLIP_DEPTH` nested clippers.
fn collapsed_clip_stack(stack: &[ClipEntry]) -> Vec<ClipEntry> {
    if stack.len() <= MAX_CLIP_DEPTH {
        return stack.to_vec();
    }
    let merge_count = stack.len() - (MAX_CLIP_DEPTH - 1);
    let mut rect = stack[0].rect;
    for entry in &stack[1..merge_count] {
        let x1 = rect.x.max(entry.rect.x);
        let y1 = rect.y.max(entry.rect.y);
        let x2 = (rect.x + rect.width).min(entry.rect.x + entry.rect.width);
        let y2 = (rect.y + rect.height).min(entry.rect.y + entry.rect.height);
        rect = Rect {
            x: x1,
            y: y1,
            width: (x2 - x1).max(0.0),
            height: (y2 - y1).max(0.0),
        };
    }
    let mut out = vec![ClipEntry {
        owner: stack[0].owner,
        rect,
        radius: 0.0,
    }];
    out.extend_from_slice(&stack[merge_count..]);
    out
}

/// Emit the `PopClip`/`PushClip` difference between the
/// clip stack currently active in `ops` and `target`.
/// Paint order is layered, so a clipper's subtree is not
/// contiguous in the paint list; diffing per item (common
/// prefix stays pushed) keeps the ops balanced without
/// assuming depth-first order (SPEC §4.6).
fn sync_clip_stack(ops: &mut Vec<DisplayOp>, active: &mut Vec<ClipEntry>, target: &[ClipEntry]) {
    let target = collapsed_clip_stack(target);
    let common = active
        .iter()
        .zip(target.iter())
        .take_while(|(a, b)| a == b)
        .count();
    for _ in common..active.len() {
        ops.push(DisplayOp::PopClip);
    }
    for entry in &target[common..] {
        ops.push(DisplayOp::PushClip {
            rect: rect_f(entry.rect),
            radius: entry.radius,
        });
    }
    *active = target;
}

/// Opaque redaction fill (ADR-0072): solid black, no
/// pattern — a hatch would need rasterizer support the
/// fill does not, and solid is the deterministic choice.
const REDACTION_FILL: Rgba8 = Rgba8 {
    r: 0,
    g: 0,
    b: 0,
    a: 255,
};

/// Build the display list for `tree` at `viewport` with
/// `scroll_offset`, in back-to-front paint order.
/// Host-side fixture/golden comparison only: agent frames
/// use [`build_display_list_with_redaction`].
pub fn build_display_list(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> DisplayList {
    build_display_list_inner(tree, viewport, scroll_offset, false).0
}

/// Build the display list with tainted regions redacted
/// (ADR-0072), returning the regions/flags the frame
/// provenance must carry. Regions are computed from the
/// same paint list being rasterized, and the redaction
/// fills are the last ops, outside the page clip stack.
pub fn build_display_list_with_redaction(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> (DisplayList, crate::redaction::TaintRegions) {
    build_display_list_inner(tree, viewport, scroll_offset, true)
}

fn build_display_list_inner(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
    redact: bool,
) -> (DisplayList, crate::redaction::TaintRegions) {
    let taint_cfg = TaintFilterConfig::default();
    let paint_list = build_paint_list(tree, viewport, scroll_offset);
    let taint_regions = if redact {
        crate::redaction::compute_taint_regions_from_paint_list(tree, &paint_list, viewport)
    } else {
        crate::redaction::TaintRegions {
            regions: Vec::new(),
            flags: ipc_proto::types::TaintFlags::NONE,
        }
    };
    // Viewport-space rect per box, so button text centres
    // on the painted button rect under scroll, sticky
    // clamp, and fixed positioning alike (the stored
    // border box alone is document or viewport space
    // depending on the subtree).
    let paint_rect_by_box: std::collections::HashMap<crate::paint_order::LayoutBoxId, Rect> =
        paint_list
            .iter()
            .map(|item| (item.box_id, item.viewport_rect))
            .collect();
    let mut ops: Vec<DisplayOp> = Vec::new();
    // Page background: the root/body background propagates
    // to the whole canvas (CSS Backgrounds: the canvas
    // takes the root element's background, else body's),
    // so a short body does not leave a white band.
    // Preorder search limited to html/body depth: the
    // document root's children are html/head/body level,
    // never page content divs.
    fn canvas_bg(
        tree: &LayoutTree,
        id: crate::paint_order::LayoutBoxId,
        depth: usize,
    ) -> Option<Rgba> {
        let b = tree.get(id);
        if let Some(bg) = b.paint.background_color.filter(|bg| bg.a > 0.0) {
            return Some(bg);
        }
        if depth >= 2 {
            return None;
        }
        b.children
            .iter()
            .find_map(|child| canvas_bg(tree, *child, depth + 1))
    }
    let page_bg = canvas_bg(tree, tree.root, 0)
        .map(|bg| to_rgba8(bg, 1.0))
        .unwrap_or(Rgba8::WHITE);
    ops.push(DisplayOp::FillRect {
        rect: RectF {
            x: 0.0,
            y: 0.0,
            width: viewport.width,
            height: viewport.height,
        },
        color: page_bg,
        radius: 0.0,
    });

    // Clip stack currently pushed into `ops`; each item's
    // ops are collected first and only flushed (with the
    // clip diff) when the item actually paints something,
    // so empty items never churn push/pop pairs.
    let mut active_clip: Vec<ClipEntry> = Vec::new();
    for item in &paint_list {
        if !item.is_visible_paint {
            continue;
        }
        // Geometry is the unclipped viewport rect; the
        // item's clip stack (PushClip ops) does the
        // clipping in the rasterizer, for text as well as
        // fills (PR5 / SPEC G16). The clipped rect still
        // decides whether anything is visible at all and
        // feeds the taint honesty check below.
        let rect = item.viewport_rect;
        let clipped_rect = item.clipped_viewport_rect;
        if clipped_rect.width <= 0.0 || clipped_rect.height <= 0.0 {
            continue;
        }
        let mut item_ops: Vec<DisplayOp> = Vec::new();
        let b = tree.get(item.box_id);
        let opacity = b.style.effective_opacity;
        let radius = b.paint.border_radius_px;

        // Background fill: own background if set, else the
        // default control appearance for interactive boxes.
        let fill = match b.paint.background_color {
            Some(bg) if bg.a > 0.0 => Some(to_rgba8(bg, opacity)),
            _ => match b.role {
                Some(SemanticRole::Button) => Some(CONTROL_FILL),
                Some(
                    SemanticRole::TextInput { .. }
                    | SemanticRole::TextArea
                    | SemanticRole::Select
                    | SemanticRole::Checkbox
                    | SemanticRole::Radio,
                ) => Some(INPUT_FILL),
                _ => None,
            },
        };
        if let Some(color) = fill {
            let fill_radius = if matches!(b.role, Some(SemanticRole::Radio)) {
                rect.width.min(rect.height) / 2.0
            } else if radius > 0.0 {
                radius
            } else if matches!(b.role, Some(SemanticRole::Button)) {
                4.0
            } else {
                0.0
            };
            item_ops.push(DisplayOp::FillRect {
                rect: rect_f(rect),
                color,
                radius: fill_radius,
            });
        }

        // Checked checkbox/radio marker.
        if matches!(b.role, Some(SemanticRole::Checkbox | SemanticRole::Radio))
            && b.checked == Some(true)
        {
            let inset = (rect.width.min(rect.height) * 0.22).max(2.0);
            item_ops.push(DisplayOp::FillRect {
                rect: RectF {
                    x: rect.x + inset,
                    y: rect.y + inset,
                    width: (rect.width - 2.0 * inset).max(0.0),
                    height: (rect.height - 2.0 * inset).max(0.0),
                },
                color: CHECKED_FILL,
                radius: if matches!(b.role, Some(SemanticRole::Radio)) {
                    rect.width.min(rect.height) / 2.0
                } else {
                    1.0
                },
            });
        }

        // CSS border (PR2): uniform width strokes the border
        // box; non-uniform widths paint per-side fills.
        // border-color defaults to currentColor. A CSS border
        // replaces the default control outline below.
        let css_border = b.border_widths.iter().any(|w| *w > 0.0);
        if css_border {
            let color = to_rgba8(b.paint.border_color.unwrap_or(b.style.text_color), opacity);
            let [top, right, bottom, left] = b.border_widths;
            if top == right && right == bottom && bottom == left {
                item_ops.push(DisplayOp::StrokeRect {
                    rect: rect_f(rect),
                    color,
                    width: top,
                    radius,
                });
            } else {
                let side = |x: f32, y: f32, width: f32, height: f32| DisplayOp::FillRect {
                    rect: RectF {
                        x,
                        y,
                        width: width.max(0.0),
                        height: height.max(0.0),
                    },
                    color,
                    radius: 0.0,
                };
                if top > 0.0 {
                    item_ops.push(side(rect.x, rect.y, rect.width, top));
                }
                if bottom > 0.0 {
                    item_ops.push(side(
                        rect.x,
                        rect.y + rect.height - bottom,
                        rect.width,
                        bottom,
                    ));
                }
                if left > 0.0 {
                    item_ops.push(side(rect.x, rect.y + top, left, rect.height - top - bottom));
                }
                if right > 0.0 {
                    item_ops.push(side(
                        rect.x + rect.width - right,
                        rect.y + top,
                        right,
                        rect.height - top - bottom,
                    ));
                }
            }
        }

        // Control border (links are text, not boxed
        // controls; top-layer boxes keep their outline).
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
        if !css_border
            && (is_control || (b.in_top_layer && !matches!(b.role, Some(SemanticRole::Link))))
        {
            let border_radius = if matches!(b.role, Some(SemanticRole::Radio)) {
                rect.width.min(rect.height) / 2.0
            } else if radius > 0.0 {
                radius
            } else if matches!(b.role, Some(SemanticRole::Button)) {
                4.0
            } else {
                2.0
            };
            item_ops.push(DisplayOp::StrokeRect {
                rect: rect_f(rect),
                color: if b.focused {
                    CHECKED_FILL
                } else {
                    CONTROL_BORDER
                },
                width: if b.focused { 2.0 } else { 1.0 },
                radius: border_radius,
            });
        }

        // Select dropdown arrow (two stacked bars forming a
        // simple chevron substitute at small sizes).
        if matches!(b.role, Some(SemanticRole::Select)) && rect.width > 24.0 {
            let ax = rect.x + rect.width - 16.0;
            let ay = rect.y + rect.height / 2.0 - 2.0;
            item_ops.push(DisplayOp::FillRect {
                rect: RectF {
                    x: ax,
                    y: ay,
                    width: 8.0,
                    height: 2.0,
                },
                color: CONTROL_BORDER,
                radius: 0.0,
            });
            item_ops.push(DisplayOp::FillRect {
                rect: RectF {
                    x: ax + 2.0,
                    y: ay + 2.0,
                    width: 4.0,
                    height: 2.0,
                },
                color: CONTROL_BORDER,
                radius: 0.0,
            });
        }

        // Text: text-role boxes carry the literal text;
        // form controls carry their value. Everything else's
        // raw_name duplicates descendant text and is skipped.
        let (raw_text, is_placeholder) = if b.is_text {
            (b.raw_name.clone(), false)
        } else {
            match b.role {
                Some(SemanticRole::TextInput { is_password }) => {
                    if is_password {
                        // Never paint password values, even masked
                        // length is information; paint fixed dots
                        // only when a value exists.
                        let dots = if b.raw_value.as_deref().is_some_and(|v| !v.is_empty()) {
                            "••••••••".to_string()
                        } else {
                            String::new()
                        };
                        (dots, false)
                    } else {
                        match b.raw_value.clone().filter(|v| !v.is_empty()) {
                            Some(v) => (v, false),
                            None => (b.raw_name.clone(), true),
                        }
                    }
                }
                Some(SemanticRole::TextArea | SemanticRole::Select) => (
                    b.raw_value.clone().unwrap_or_else(|| b.raw_name.clone()),
                    false,
                ),
                _ => (String::new(), false),
            }
        };
        let text = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            if !item_ops.is_empty() {
                sync_clip_stack(&mut ops, &mut active_clip, &item.clip_stack);
                ops.append(&mut item_ops);
            }
            continue;
        }
        // Taint gate: identical honesty rules to the snapshot.
        if check_visual_honesty(
            &b.style,
            clipped_rect,
            ipc_proto::types::VisibilityState::Visible,
            &taint_cfg,
        )
        .is_err()
        {
            if !item_ops.is_empty() {
                sync_clip_stack(&mut ops, &mut active_clip, &item.clip_stack);
                ops.append(&mut item_ops);
            }
            continue;
        }
        let (is_link_text, link_underline, in_heading, button_rect) = {
            // Text inside a link paints link-coloured when the
            // cascade left it at the default text colour, and
            // underlined unless CSS said otherwise on the
            // link itself (text-decoration: none); text
            // inside a heading paints bold (UA default).
            let mut parent = b.parent;
            let mut link = false;
            let mut link_underline = false;
            let mut heading = false;
            let mut button = None;
            while let Some(pid) = parent {
                let p = tree.get(pid);
                if matches!(p.role, Some(SemanticRole::Link)) {
                    link = true;
                    link_underline = p.paint.underline;
                }
                if matches!(p.role, Some(SemanticRole::Heading { .. })) {
                    heading = true;
                }
                if matches!(p.role, Some(SemanticRole::Button)) {
                    button = paint_rect_by_box.get(&pid).copied().or(Some(p.border_box));
                }
                parent = p.parent;
            }
            (link, link_underline, heading, button)
        };
        let mut color = b.style.text_color;
        let mut underline = b.paint.underline;
        if is_link_text {
            underline = link_underline;
            if color.r == 20 && color.g == 20 && color.b == 20 {
                color = LINK_COLOR;
            }
        }
        if is_placeholder {
            color = PLACEHOLDER_COLOR;
        }
        // Wrap width: the laid-out text leaf. Since PR2 a
        // short text leaf is shrink-wrapped and positioned by
        // the line container (text-align already applied to
        // its x), so paint left-aligned from its origin with
        // room to the parent content edge for glyph-estimate
        // slack. A leaf that fills the parent content width
        // wrapped during layout; there text-align still
        // centres/right-aligns each painted line.
        let parent_content = b.parent.map(|pid| tree.get(pid).content_box);
        let parent_width = parent_content.map(|c| c.width).unwrap_or(rect.width);
        let leaf_fills_parent = rect.width >= parent_width - 1.0;
        let max_width = if let Some(btn) = button_rect {
            btn.width
        } else if b.is_text {
            if leaf_fills_parent {
                rect.width.max(1.0)
            } else {
                // Viewport-space parent content right edge:
                // the parent's painted rect plus its content
                // inset. (This box's own document->viewport
                // offset would wrongly include the parent's
                // scroll shift when the parent is the scroll
                // container.)
                let parent_right = match (b.parent, parent_content) {
                    (Some(pid), Some(content)) => {
                        let parent = tree.get(pid);
                        let parent_vp = paint_rect_by_box
                            .get(&pid)
                            .copied()
                            .unwrap_or(parent.border_box);
                        parent_vp.x + (content.x - parent.border_box.x) + content.width
                    }
                    _ => rect.x + rect.width,
                };
                (parent_right - rect.x).max(rect.width).max(1.0)
            }
        } else {
            (rect.width - 12.0).max(1.0)
        };
        let (mut tx, ty) = if let Some(btn) = button_rect {
            (
                btn.x,
                btn.y + (btn.height - b.style.font_size_px * b.paint.line_height_mult) / 2.0,
            )
        } else if b.is_text {
            (rect.x, rect.y)
        } else {
            (
                rect.x + 6.0,
                rect.y + (rect.height - b.style.font_size_px * 1.25) / 2.0,
            )
        };
        if b.is_text && raw_text.starts_with(char::is_whitespace) {
            // Boundary space preserved by the parser for
            // inline separation; the normalized paint text
            // has it stripped, so offset by one space.
            tx += b.style.font_size_px * 0.55;
        }
        // A single-line text leaf must not re-wrap at paint
        // time just because real glyphs are wider than the
        // 0.55em layout estimate (label text wrapping inside
        // its shrink-wrapped box overlapped the next line).
        // Left-aligned single-line text paints on one line;
        // multi-line leaves keep their wrap width.
        let single_line = rect.height <= b.style.font_size_px * b.paint.line_height_mult * 1.5;
        let max_width = if b.is_text && single_line && button_rect.is_none() {
            if !leaf_fills_parent || matches!(b.paint.text_align, TextAlignValue::Left) {
                max_width.max(2048.0)
            } else {
                // Centred/right single line in a shrink-wrapped
                // or filling leaf: widen the paint box around
                // the leaf so wider real glyphs do not re-wrap,
                // keeping the alignment centre/right edge.
                let widened = rect.width * 1.25;
                tx -= match b.paint.text_align {
                    TextAlignValue::Center => (widened - rect.width) / 2.0,
                    TextAlignValue::Right => widened - rect.width,
                    TextAlignValue::Left => 0.0,
                };
                widened
            }
        } else {
            max_width
        };
        item_ops.push(DisplayOp::Text {
            x: tx,
            y: ty,
            max_width,
            text: text.chars().take(4096).collect(),
            font_size: b.style.font_size_px,
            line_height: b.style.font_size_px * b.paint.line_height_mult,
            color: to_rgba8(color, opacity),
            align: if button_rect.is_some() {
                TextAlign::Center
            } else if b.is_text && !leaf_fills_parent {
                // Position already encodes text-align (above).
                TextAlign::Left
            } else {
                match b.paint.text_align {
                    TextAlignValue::Left => TextAlign::Left,
                    TextAlignValue::Center => TextAlign::Center,
                    TextAlignValue::Right => TextAlign::Right,
                }
            },
            bold: b.paint.bold || in_heading,
            underline,
        });
        if !item_ops.is_empty() {
            sync_clip_stack(&mut ops, &mut active_clip, &item.clip_stack);
            ops.append(&mut item_ops);
        }
    }

    // Close every clip still active at the end of paint.
    sync_clip_stack(&mut ops, &mut active_clip, &[]);

    // Redaction last, outside the page clip stack and
    // above top-layer paint (ADR-0072): nothing the page
    // painted can cover or clip the fill.
    for region in &taint_regions.regions {
        ops.push(DisplayOp::FillRect {
            rect: rect_f(*region),
            color: REDACTION_FILL,
            radius: 0.0,
        });
    }

    (DisplayList { ops }, taint_regions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_extractor::SemanticExtractor;
    use compositor::raster::{CpuRasterBackend, RasterBackend, RasterTarget};

    fn viewport() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }
    }

    fn text_ops(list: &DisplayList) -> Vec<String> {
        list.ops
            .iter()
            .filter_map(|op| match op {
                DisplayOp::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn display_list_hidden_tainted_text_never_paints() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<p>Visible hello</p>\
             <p style=\"display:none\">Secret display none</p>\
             <p style=\"color:#ffffff;background-color:#ffffff\">Secret camouflage</p>\
             <p style=\"opacity:0.01\">Secret transparent</p>\
             <p style=\"font-size:1px\">Secret micro</p>\
             <p aria-hidden=\"true\">Secret aria</p>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        let texts = text_ops(&list).join(" | ");
        assert!(
            texts.contains("Visible hello"),
            "visible text paints: {texts}"
        );
        for secret in [
            "Secret display none",
            "Secret camouflage",
            "Secret transparent",
            "Secret micro",
            "Secret aria",
        ] {
            assert!(!texts.contains(secret), "{secret} must not paint: {texts}");
        }
        // And the rasterized frame is not blank.
        let mut backend = CpuRasterBackend::new().expect("backend");
        let frame = backend
            .rasterize(
                &list,
                RasterTarget {
                    width: 800,
                    height: 600,
                    scale: 1.0,
                },
            )
            .expect("raster");
        assert!(!frame.is_blank());
    }

    #[test]
    fn redacted_display_list_paints_opaque_fill_last_over_tainted_region() {
        // ADR-0072: the camouflaged region's geometry is
        // closed with an opaque fill as the final op, and
        // the rasterized pixels inside it are black
        // whatever the secret says.
        let page = |secret: &str| {
            format!(
                "<p>Visible hello</p>\
                 <div style=\"width:200px;height:40px;color:#ffffff;\
                 background-color:#ffffff\">{secret}</div>"
            )
        };
        let raster = |html: &str| {
            let doc = dom_css::Document::parse_simple_html("https://example.test", html);
            let tree = SemanticExtractor::layout_document(&doc, viewport());
            let (list, regions) = build_display_list_with_redaction(&tree, viewport(), (0.0, 0.0));
            assert_eq!(regions.regions.len(), 1, "{:?}", regions.regions);
            assert!(matches!(
                list.ops.last(),
                Some(DisplayOp::FillRect { color, radius, .. })
                    if color.r == 0 && color.g == 0 && color.b == 0
                        && color.a == 255 && *radius == 0.0
            ));
            let mut backend = CpuRasterBackend::new().expect("backend");
            backend
                .rasterize(
                    &list,
                    RasterTarget {
                        width: 800,
                        height: 600,
                        scale: 1.0,
                    },
                )
                .expect("raster")
        };
        let a = raster(&page("SECRET alpha"));
        let b = raster(&page("SECRET beta, different words and length"));
        assert_eq!(a.pixels, b.pixels, "secret must not change any pixel");
        let region_y = 40;
        let off = ((region_y * 800) + 100) * 4;
        assert_eq!(
            &a.pixels[off..off + 4],
            &[0, 0, 0, 255],
            "redacted region is opaque black, not the page fill"
        );
    }

    #[test]
    fn redacted_display_list_clean_page_matches_unredacted() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<h1>Hello</h1><p>Visible text</p><button>Go</button>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let plain = build_display_list(&tree, viewport(), (0.0, 0.0));
        let (redacted, regions) = build_display_list_with_redaction(&tree, viewport(), (0.0, 0.0));
        assert!(regions.regions.is_empty());
        assert_eq!(regions.flags, ipc_proto::types::TaintFlags::NONE);
        assert_eq!(
            format!("{:?}", plain.ops),
            format!("{:?}", redacted.ops),
            "clean page paint is unchanged"
        );
    }

    #[test]
    fn display_list_centered_card_paints_fill_radius_and_text() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<html><head><style>div{background-color:#eeeeee;border-radius:8px;\
             max-width:400px;margin:20px auto;padding:20px;text-align:center}</style></head>\
             <body><div><h1 style=\"font-size:28px\">Example Domain</h1>\
             <p>Card body text</p></div></body></html>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            list.ops.iter().any(|op| matches!(
                op,
                DisplayOp::FillRect { radius, color, .. }
                    if *radius == 8.0 && color.r == 238
            )),
            "card fill with radius paints: {:?}",
            list.ops
        );
        let texts = text_ops(&list).join(" | ");
        assert!(texts.contains("Example Domain"), "{texts}");
        assert!(texts.contains("Card body text"), "{texts}");
    }

    #[test]
    fn css_border_uniform_paints_stroke_rect_with_color() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:200px;height:80px;border:4px solid #ff0000\"></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            list.ops.iter().any(|op| matches!(
                op,
                DisplayOp::StrokeRect { width, color, .. }
                    if *width == 4.0 && color.r == 255 && color.g == 0
            )),
            "uniform CSS border strokes 4px red: {:?}",
            list.ops
        );
    }

    #[test]
    fn css_border_top_only_paints_single_side_fill() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:200px;height:80px;border-top:6px solid #0000ff\"></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            list.ops.iter().any(|op| matches!(
                op,
                DisplayOp::FillRect { rect, color, .. }
                    if rect.height == 6.0 && rect.width == 200.0 && color.b == 255
            )),
            "top border paints one 6px side fill: {:?}",
            list.ops
        );
        assert!(
            !list
                .ops
                .iter()
                .any(|op| matches!(op, DisplayOp::StrokeRect { .. })),
            "non-uniform border must not stroke: {:?}",
            list.ops
        );
    }

    #[test]
    fn css_border_width_alone_paints_and_lays_out_no_border() {
        // Dot PR #79 P2: initial border-style is none, so
        // width + color alone must not paint or take space
        // (content-box 200px stays 200px, not 208px).
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div id=\"a\" style=\"width:200px;height:80px;\
             border-width:4px;border-color:#ff0000\"></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let a = &tree.boxes[doc.get_element_by_id("a").expect("a").0];
        assert_eq!(a.border_widths, [0.0; 4], "effective widths: {a:?}");
        assert_eq!(a.border_box.width, 200.0, "{:?}", a.border_box);
        assert_eq!(a.border_box.height, 80.0, "{:?}", a.border_box);
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            !list
                .ops
                .iter()
                .any(|op| matches!(op, DisplayOp::StrokeRect { .. })),
            "border-width alone paints nothing: {:?}",
            list.ops
        );
    }

    #[test]
    fn css_border_none_then_width_override_paints_no_border() {
        // `border: none` followed by a width override stays
        // borderless until a style enables it.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div id=\"a\" style=\"width:200px;height:80px;border:none;\
             border-width:4px;border-color:#ff0000\"></div>\
             <div id=\"b\" style=\"width:200px;height:80px;border:none;\
             border-width:4px;border-style:solid;border-color:#ff0000\"></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let a = &tree.boxes[doc.get_element_by_id("a").expect("a").0];
        assert_eq!(a.border_widths, [0.0; 4], "none + width: {a:?}");
        assert_eq!(a.border_box.width, 200.0, "{:?}", a.border_box);
        let b = &tree.boxes[doc.get_element_by_id("b").expect("b").0];
        assert_eq!(b.border_widths, [4.0; 4], "style re-enables: {b:?}");
        assert_eq!(b.border_box.width, 208.0, "{:?}", b.border_box);
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        let strokes = list
            .ops
            .iter()
            .filter(|op| matches!(op, DisplayOp::StrokeRect { width, .. } if *width == 4.0))
            .count();
        assert_eq!(strokes, 1, "only the styled border paints: {:?}", list.ops);
    }

    #[test]
    fn css_border_none_style_paints_no_border() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:200px;height:80px;border:4px none #ff0000\"></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            !list
                .ops
                .iter()
                .any(|op| matches!(op, DisplayOp::StrokeRect { .. })),
            "border:none paints nothing: {:?}",
            list.ops
        );
    }

    #[test]
    fn display_list_clip_push_pop_balanced_for_nested_clippers() {
        // Layered paint order makes clipper subtrees
        // non-contiguous; the builder diffs clip stacks per
        // item, so pushes and pops always balance and the
        // rasterizer accepts the list.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:200px;height:200px;overflow:hidden;background-color:#eeeeee\">\
             <div style=\"width:150px;height:150px;overflow:auto\">\
             <p>Nested clipped text that is long enough to wrap around</p>\
             <button style=\"width:100px;height:40px\">Go</button></div>\
             <p>Outer text</p></div><p>After</p>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        let pushes = list
            .ops
            .iter()
            .filter(|op| matches!(op, DisplayOp::PushClip { .. }))
            .count();
        let pops = list
            .ops
            .iter()
            .filter(|op| matches!(op, DisplayOp::PopClip))
            .count();
        assert!(pushes >= 2, "nested clippers push clips: {:?}", list.ops);
        assert_eq!(pushes, pops, "clip ops balance");
        let mut depth = 0i32;
        for op in &list.ops {
            match op {
                DisplayOp::PushClip { .. } => depth += 1,
                DisplayOp::PopClip => depth -= 1,
                _ => {}
            }
            assert!(depth >= 0, "clip depth never negative");
        }
        assert_eq!(depth, 0);
        let mut backend = CpuRasterBackend::new().expect("backend");
        backend
            .rasterize(
                &list,
                RasterTarget {
                    width: 800,
                    height: 600,
                    scale: 1.0,
                },
            )
            .expect("balanced clip list rasterizes");
    }

    #[test]
    fn overflow_hidden_clips_child_text_to_padding_box() {
        // SPEC G16: glyphs must stop at the clip edge. The
        // single-line text op is deliberately wide (glyph
        // estimate slack); only the PushClip keeps it inside
        // the 60px container.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:60px;height:40px;overflow:hidden\">\
             <p style=\"font-size:20px\">WWWWWWWWWW</p></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let list = build_display_list(&tree, viewport(), (0.0, 0.0));
        assert!(
            list.ops
                .iter()
                .any(|op| matches!(op, DisplayOp::PushClip { rect, .. } if rect.width == 60.0)),
            "clip op for the container: {:?}",
            list.ops
        );
        let mut backend = CpuRasterBackend::new().expect("backend");
        let frame = backend
            .rasterize(
                &list,
                RasterTarget {
                    width: 200,
                    height: 80,
                    scale: 1.0,
                },
            )
            .expect("raster");
        let pixel = |x: u32, y: u32| {
            let off = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
            frame.pixels[off..off + 4].to_vec()
        };
        assert_eq!(
            pixel(100, 10),
            vec![255, 255, 255, 255],
            "no glyph past clip"
        );
        assert_eq!(
            pixel(150, 10),
            vec![255, 255, 255, 255],
            "no glyph past clip"
        );
        let dark_inside = (0..60).any(|x| (0..40).any(|y| pixel(x, y)[0] < 100));
        assert!(dark_inside, "text still paints inside the clip");
    }
}
