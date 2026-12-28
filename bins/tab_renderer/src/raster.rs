//! Headed-frame rasterizer for `tab_renderer`.
//!
//! The frame the shell presents in the wgpu viewport is painted
//! through the same display-list + CPU backend as deterministic
//! capture (`layout::display_list` + `compositor::raster`, pinned
//! bundled DejaVu Sans, no system fonts): text glyphs, control
//! fills/borders, and root/body background propagation to the
//! whole canvas. Before 2026-12-25 this path painted only box
//! backgrounds and interactive borders, so on a real display
//! every page showed coloured bands with no text at all and a
//! white band below a short body (laptop real-display test,
//! main `0fc15b1b`). The plain (unredacted) display list is the
//! human-facing headed frame; agent-facing capture keeps the
//! redacted variant in `capture_frame_png`. Text still passes
//! the display list's visual-honesty taint gate.
//!
//! If the display list exceeds the raster caps (oversize
//! viewport, op/text caps) the legacy box painter below is the
//! explicit fallback so a frame is still presented; it is never
//! the normal path. No SHM, no network, no display — Tier 1
//! testable.

use compositor::raster::{CpuRasterBackend, RasterBackend, RasterTarget};
use ipc_proto::types::Rect;
use layout::paint_order::{build_paint_list, LayoutTree};

/// Slate/blue 2px outline for interactive controls and top-layer dialogs.
pub const INTERACTIVE_BORDER: [u8; 4] = [37, 99, 235, 255];

/// White RGBA clear colour.
const CLEAR: [u8; 4] = [255, 255, 255, 255];

/// Rasterize `tree` into an RGBA buffer at viewport resolution.
/// Returns `(width, height, rgba)` with 4 bytes per pixel, row-major.
pub fn rasterize_layout(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> (u32, u32, Vec<u8>) {
    let width = viewport.width.max(1.0) as u32;
    let height = viewport.height.max(1.0) as u32;
    let list = layout::display_list::build_display_list(tree, viewport, scroll_offset);
    if let Ok(mut backend) = CpuRasterBackend::new() {
        if let Ok(frame) = backend.rasterize(
            &list,
            RasterTarget {
                width,
                height,
                scale: 1.0,
            },
        ) {
            return (frame.width, frame.height, frame.pixels);
        }
    }
    rasterize_boxes_fallback(tree, viewport, scroll_offset)
}

/// Legacy box-only painter (background fills + interactive
/// borders, no text). Fallback only, when the display list is
/// over the raster caps; see the module docs.
fn rasterize_boxes_fallback(
    tree: &LayoutTree,
    viewport: Rect,
    scroll_offset: (f32, f32),
) -> (u32, u32, Vec<u8>) {
    let width = viewport.width.max(1.0) as u32;
    let height = viewport.height.max(1.0) as u32;
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&CLEAR);
    }

    // Back-to-front: index 0 is the bottom of the paint stack.
    // Two passes: all background fills first, then all borders. A box's
    // own descendants (e.g. a button's text leaf, which inherits the
    // button's background) paint after the box itself, so a border drawn
    // in the fill pass would be covered at the corners; the border pass
    // keeps interactive outlines visible.
    let paint_list = build_paint_list(tree, viewport, scroll_offset);
    for item in &paint_list {
        if !item.is_visible_paint {
            continue;
        }
        let rect = item.clipped_viewport_rect;
        if rect.width <= 0.0 || rect.height <= 0.0 {
            continue;
        }
        let b = tree.get(item.box_id);
        let (x0, y0, x1, y1) = clamp_rect(rect, width, height);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        // Fill with the effective background colour, alpha-blended by the
        // effective opacity (product of ancestor opacities, already applied
        // to `effective_bg_color`'s own alpha by the style resolver).
        let bg = b.style.effective_bg_color;
        let alpha = (bg.a * b.style.effective_opacity).clamp(0.0, 1.0);
        if alpha > 0.0 {
            for y in y0..y1 {
                for x in x0..x1 {
                    let px = &mut rgba[((y as usize) * (width as usize) + (x as usize)) * 4..][..4];
                    if alpha >= 1.0 {
                        px[0] = bg.r;
                        px[1] = bg.g;
                        px[2] = bg.b;
                        px[3] = 255;
                    } else {
                        for (i, src) in [bg.r, bg.g, bg.b].iter().enumerate() {
                            let dst = px[i] as f32;
                            px[i] = (*src as f32 * alpha + dst * (1.0 - alpha)).round() as u8;
                        }
                        px[3] = 255;
                    }
                }
            }
        }
    }
    for item in &paint_list {
        if !item.is_visible_paint {
            continue;
        }
        // Border on the unclipped rect (PR5): a partially
        // clipped control shows its real border where it
        // survives the clip, not a fake border along the
        // clip edge. Pixels outside the clip are skipped.
        let rect = item.viewport_rect;
        if item.clipped_viewport_rect.width <= 0.0 || item.clipped_viewport_rect.height <= 0.0 {
            continue;
        }
        let b = tree.get(item.box_id);
        if !(b.interactive || b.in_top_layer) {
            continue;
        }
        let (x0, y0, x1, y1) = clamp_rect(rect, width, height);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        // Crisp 2px border for interactive controls and top-layer dialogs.
        draw_border(&mut rgba, width, x0, y0, x1, y1, item.clip_rect);
    }

    (width, height, rgba)
}

/// Clamp a viewport-space float rect to integer buffer bounds.
fn clamp_rect(rect: Rect, width: u32, height: u32) -> (i32, i32, i32, i32) {
    let x0 = (rect.x.floor() as i32).clamp(0, width as i32);
    let y0 = (rect.y.floor() as i32).clamp(0, height as i32);
    let x1 = ((rect.x + rect.width).ceil() as i32).clamp(0, width as i32);
    let y1 = ((rect.y + rect.height).ceil() as i32).clamp(0, height as i32);
    (x0, y0, x1, y1)
}

/// Draw a 2px outline on the perimeter of `[x0, x1) x [y0, y1)`.
fn draw_border(
    rgba: &mut [u8],
    width: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    clip: Option<Rect>,
) {
    let set = |rgba: &mut [u8], x: i32, y: i32| {
        if let Some(clip) = clip {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            if px < clip.x || py < clip.y || px >= clip.x + clip.width || py >= clip.y + clip.height
            {
                return;
            }
        }
        let px = &mut rgba[((y as usize) * (width as usize) + (x as usize)) * 4..][..4];
        px.copy_from_slice(&INTERACTIVE_BORDER);
    };
    for x in x0..x1 {
        for y in [y0, y0 + 1, y1 - 2, y1 - 1] {
            if y >= y0 && y < y1 {
                set(rgba, x, y);
            }
        }
    }
    for y in y0..y1 {
        for x in [x0, x0 + 1, x1 - 2, x1 - 1] {
            if x >= x0 && x < x1 {
                set(rgba, x, y);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::types::SemanticRole;
    use layout::semantic_extractor::SemanticExtractor;

    fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
        [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
    }

    #[test]
    fn raster_draws_non_blank_pixels_for_visible_box() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            r#"<button style="width:100px; height:40px; background-color: #dc2626">Go</button>"#,
        );
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 200.0,
        };
        let tree = SemanticExtractor::layout_document(&doc, viewport);
        let button = tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::Button))
            .expect("button box");
        let bounds = button.border_box;
        assert_eq!((bounds.width, bounds.height), (100.0, 40.0));

        let (w, h, rgba) = rasterize_layout(&tree, viewport, (0.0, 0.0));
        assert_eq!((w, h), (320, 200));

        // Centre of the button: the red fill (border is only the 2px edge).
        let cx = (bounds.x + bounds.width * 0.5) as u32;
        let cy = (bounds.y + bounds.height * 0.5) as u32;
        let centre = pixel(&rgba, w, cx, cy);
        assert!(
            centre[0] > 150 && centre[1] < 100 && centre[2] < 100,
            "button centre must be red fill, got {centre:?}"
        );

        // Top edge midpoint of the button: the UA 1px
        // control border (grey), not the red fill and not
        // white. (The corner itself is rounded away.)
        let corner = pixel(&rgba, w, cx, bounds.y as u32);
        assert_eq!(
            corner,
            [118, 118, 118, 255],
            "button top edge must carry the UA control border, got {corner:?}"
        );

        // Outside the button (right of it, same row): untouched white.
        let outside_x = (bounds.x + bounds.width + 10.0) as u32;
        let outside = pixel(&rgba, w, outside_x, cy);
        assert_eq!(
            outside, CLEAR,
            "pixels outside the button must stay white, got {outside:?}"
        );
        // Far corner of the frame: untouched white.
        assert_eq!(
            pixel(&rgba, w, w - 1, h - 1),
            CLEAR,
            "far frame corner must stay white"
        );
    }

    /// Regression for the 2026-12-25 laptop real-display test:
    /// the headed frame painted the body background band and
    /// the button box but no text anywhere, and the body
    /// background stopped at the content band. The exact
    /// fixture shape must paint white glyph pixels for the
    /// body text, dark glyph pixels for the button label on
    /// its light control fill, and propagate the body
    /// background to the far viewport corner.
    #[test]
    fn raster_paints_text_and_propagates_body_background() {
        let doc = dom_css::Document::parse_simple_html(
            "http://127.0.0.1:8765/",
            r#"<html><head><title>AB laptop proof</title></head>
<body style="background:#123456;color:#ffffff;font-size:44px">
A Browser laptop real display proof<br>
<button id="b" style="font-size:40px">CLICK ME</button>
</body></html>"#,
        );
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: 920.0,
            height: 760.0,
        };
        let tree = SemanticExtractor::layout_document(&doc, viewport);
        let (w, h, rgba) = rasterize_layout(&tree, viewport, (0.0, 0.0));
        assert_eq!((w, h), (920, 760));

        // Body background propagates to the whole canvas: the
        // far corner is #123456, not white.
        assert_eq!(
            pixel(&rgba, w, w - 1, h - 1),
            [0x12, 0x34, 0x56, 255],
            "body background must propagate to the viewport corner"
        );

        // White glyph pixels in the top text band (44px text
        // starting at the body margin): the old box painter
        // produced exactly zero.
        let near_white = |px: [u8; 4]| px[0] > 200 && px[1] > 200 && px[2] > 200;
        let mut glyph_pixels = 0usize;
        for y in 0..90 {
            for x in 0..w {
                if near_white(pixel(&rgba, w, x, y)) {
                    glyph_pixels += 1;
                }
            }
        }
        assert!(
            glyph_pixels > 200,
            "body text must paint white glyph pixels, got {glyph_pixels}"
        );

        // Button label: dark glyph pixels inside the button
        // box on its light control fill.
        let button = tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::Button))
            .expect("button box");
        let bounds = button.border_box;
        let mut label_pixels = 0usize;
        let mut fill_pixels = 0usize;
        for y in (bounds.y as u32 + 2)..((bounds.y + bounds.height) as u32).saturating_sub(2) {
            for x in (bounds.x as u32 + 2)..((bounds.x + bounds.width) as u32).saturating_sub(2) {
                let px = pixel(&rgba, w, x, y);
                if px[0] < 80 && px[1] < 80 && px[2] < 80 {
                    label_pixels += 1;
                }
                if px[0] > 200 && px[1] > 200 && px[2] > 200 {
                    fill_pixels += 1;
                }
            }
        }
        assert!(
            fill_pixels > 200,
            "button must paint its light control fill, got {fill_pixels} light px"
        );
        assert!(
            label_pixels > 50,
            "button label must paint dark glyph pixels, got {label_pixels}"
        );
    }
}
