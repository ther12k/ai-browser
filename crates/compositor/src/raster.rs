//! Deterministic headless rasterizer (PR #73).
//!
//! A narrow backend trait over our own validated display
//! list: layout produces [`DisplayList`] ops, a backend
//! turns them into an RGBA frame, and [`encode_png`] writes
//! metadata-free PNG bytes. The default backend is pure-Rust
//! CPU (`fontdue` text with a pinned bundled DejaVu Sans,
//! rect/rounded-rect fill and stroke); no winit, no GPU, no
//! system fonts, no timestamps or randomness, so the same
//! display list produces byte-identical PNGs across runs and
//! CI runners. Skia stays deferred (ADR-0065); a future
//! backend implements the same trait without touching
//! layout or IPC.
//!
//! The display list is our format, never a backend-native
//! serialisation crossing IPC. Caps bound hostile input:
//! op count, per-op and total text, target dimensions and
//! scale are all validated before allocation.

use sha2::{Digest, Sha256};

/// Pinned hermetic font (DejaVu Sans, permissive license;
/// see THIRD_PARTY_NOTICES). Production is not locked to one
/// typeface forever — this is the deterministic CI/capture
/// profile font for PR #73. Known limits: no emoji, italic,
/// mono, or complex shaping (RTL/Indic/ligatures).
pub const PINNED_FONT_BYTES: &[u8] = include_bytes!("../assets/DejaVuSans.ttf");
/// SHA-256 of [`PINNED_FONT_BYTES`], asserted in tests so a
/// font swap is a deliberate, reviewed change.
pub const PINNED_FONT_SHA256: &str =
    "ae7b7855e115a5966d8b1b3f80f254ccc117ec86f9965e202ee2940453837280";

pub const MAX_DISPLAY_OPS: usize = 100_000;
pub const MAX_TEXT_BYTES_PER_OP: usize = 8_192;
pub const MAX_TEXT_BYTES_TOTAL: usize = 1024 * 1024;
pub const MAX_RASTER_DIMENSION: u32 = 4_096;
pub const MAX_RASTER_PIXELS: u64 = 16 * 1024 * 1024;
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_FONT_BYTES: usize = 8 * 1024 * 1024;
/// Deepest `PushClip` nesting a display list may carry
/// (PR5). The display-list builder collapses deeper
/// ancestor clip stacks by intersecting the outermost
/// entries, so a list past this cap is hostile or buggy
/// and is rejected, never rasterized partially.
pub const MAX_CLIP_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    pub const WHITE: Rgba8 = Rgba8 {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };
    pub const BLACK: Rgba8 = Rgba8 {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// One validated paint operation, in CSS pixels (the backend
/// applies the target scale).
#[derive(Debug, Clone, PartialEq)]
pub enum DisplayOp {
    FillRect {
        rect: RectF,
        color: Rgba8,
        radius: f32,
    },
    StrokeRect {
        rect: RectF,
        color: Rgba8,
        width: f32,
        radius: f32,
    },
    Text {
        x: f32,
        y: f32,
        max_width: f32,
        text: String,
        font_size: f32,
        line_height: f32,
        color: Rgba8,
        align: TextAlign,
        bold: bool,
        underline: bool,
    },
    /// Push an overflow clip (PR5): subsequent ops paint
    /// only inside `rect` (rounded by `radius`), intersected
    /// with every enclosing clip, until the matching
    /// `PopClip`. This is what clips text — fills were
    /// pre-clipped by rect intersection in layout, glyphs
    /// were not (SPEC G16).
    PushClip {
        rect: RectF,
        radius: f32,
    },
    PopClip,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    pub ops: Vec<DisplayOp>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RasterTarget {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// Straight-alpha RGBA8, sRGB, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaFrame {
    pub fn sha256_hex(&self) -> String {
        sha256_hex(&self.pixels)
    }

    pub fn is_blank(&self) -> bool {
        self.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [255, 255, 255, 255])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RasterError {
    #[error("raster target {0}x{1} at scale {2} is outside the allowed bounds")]
    TargetOutOfBounds(u32, u32, String),
    #[error("display list has {0} ops, over the {MAX_DISPLAY_OPS} cap")]
    TooManyOps(usize),
    #[error("display list text exceeds the size caps")]
    TextTooLarge,
    #[error("font bytes are invalid or over the size cap")]
    InvalidFont,
    #[error("png encode failed: {0}")]
    PngEncode(String),
    #[error("png output exceeds the {MAX_PNG_BYTES} byte cap")]
    PngTooLarge,
    #[error("display list clip stack is unbalanced or has a non-finite clip rect")]
    UnbalancedClip,
    #[error("display list clip depth exceeds the {MAX_CLIP_DEPTH} cap")]
    ClipDepthExceeded,
}

/// A rasterizer backend: display list in, RGBA frame out.
/// Implementations must be deterministic for a given list +
/// target (pinned viewport/scale/font, no system state).
pub trait RasterBackend {
    fn rasterize(
        &mut self,
        list: &DisplayList,
        target: RasterTarget,
    ) -> Result<RgbaFrame, RasterError>;
}

fn validate(list: &DisplayList, target: RasterTarget) -> Result<(u32, u32), RasterError> {
    if target.width == 0
        || target.height == 0
        || target.width > MAX_RASTER_DIMENSION
        || target.height > MAX_RASTER_DIMENSION
        || !target.scale.is_finite()
        || !(0.25..=4.0).contains(&target.scale)
    {
        return Err(RasterError::TargetOutOfBounds(
            target.width,
            target.height,
            format!("{}", target.scale),
        ));
    }
    let out_w = (target.width as f32 * target.scale).round() as u32;
    let out_h = (target.height as f32 * target.scale).round() as u32;
    if out_w == 0
        || out_h == 0
        || out_w > MAX_RASTER_DIMENSION
        || out_h > MAX_RASTER_DIMENSION
        || (out_w as u64) * (out_h as u64) > MAX_RASTER_PIXELS
    {
        return Err(RasterError::TargetOutOfBounds(
            target.width,
            target.height,
            format!("{}", target.scale),
        ));
    }
    if list.ops.len() > MAX_DISPLAY_OPS {
        return Err(RasterError::TooManyOps(list.ops.len()));
    }
    let mut text_total = 0usize;
    let mut clip_depth = 0usize;
    for op in &list.ops {
        match op {
            DisplayOp::PushClip { rect, radius } => {
                if !rect.x.is_finite()
                    || !rect.y.is_finite()
                    || !rect.width.is_finite()
                    || !rect.height.is_finite()
                    || rect.width < 0.0
                    || rect.height < 0.0
                    || !radius.is_finite()
                    || *radius < 0.0
                {
                    return Err(RasterError::UnbalancedClip);
                }
                clip_depth += 1;
                if clip_depth > MAX_CLIP_DEPTH {
                    return Err(RasterError::ClipDepthExceeded);
                }
            }
            DisplayOp::PopClip => {
                clip_depth = clip_depth
                    .checked_sub(1)
                    .ok_or(RasterError::UnbalancedClip)?;
            }
            _ => {}
        }
        if let DisplayOp::Text { text, .. } = op {
            if text.len() > MAX_TEXT_BYTES_PER_OP {
                return Err(RasterError::TextTooLarge);
            }
            text_total += text.len();
            if text_total > MAX_TEXT_BYTES_TOTAL {
                return Err(RasterError::TextTooLarge);
            }
        }
    }
    if clip_depth != 0 {
        return Err(RasterError::UnbalancedClip);
    }
    Ok((out_w, out_h))
}

/// Advance sum plus pair kerning between adjacent chars
/// (ADR-0078). `fontdue` reads the font's `kern` table;
/// for the pinned DejaVu Sans the GPOS `kern` feature
/// (PairPos class adjustments, lookups 14/15) carries the
/// identical values, so this matches Chromium/HarfBuzz
/// kerning without a hand-written GPOS parser. Ligature
/// substitution (GSUB) is still not applied: `ffi` paints
/// as three glyphs, the remaining width delta vs Chromium.
fn kerned_text_width(font: &fontdue::Font, text: &str, px: f32) -> f32 {
    let mut width = 0.0f32;
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if let Some(left) = prev {
            width += font.horizontal_kern(left, ch, px).unwrap_or(0.0);
        }
        width += font.metrics(ch, px).advance_width;
        prev = Some(ch);
    }
    width
}

/// Measure `text` at `px` with the pinned font: real glyph
/// advances plus pair kerning, the same number the raster
/// backend wraps and paints with. Layout uses this for
/// text-leaf intrinsic sizes so layout boxes, hit-testing,
/// and paint agree (ADR-0078) instead of the old 0.55em
/// average-char estimate. The pinned font parses once;
/// a parse failure (impossible for the hash-pinned asset)
/// falls back to that estimate rather than panicking in
/// the layout hot path.
pub fn measure_text_width(text: &str, px: f32) -> f32 {
    static PINNED_FONT: std::sync::OnceLock<Option<fontdue::Font>> = std::sync::OnceLock::new();
    let font = PINNED_FONT.get_or_init(|| {
        fontdue::Font::from_bytes(PINNED_FONT_BYTES, fontdue::FontSettings::default()).ok()
    });
    match font {
        Some(font) => kerned_text_width(font, text, px),
        None => text.chars().count() as f32 * px * 0.55,
    }
}

/// Pure-Rust CPU backend: rect/rounded-rect fill+stroke and
/// `fontdue` text with the pinned font.
pub struct CpuRasterBackend {
    font: fontdue::Font,
}

impl CpuRasterBackend {
    pub fn new() -> Result<Self, RasterError> {
        Self::with_font_bytes(PINNED_FONT_BYTES)
    }

    pub fn with_font_bytes(bytes: &[u8]) -> Result<Self, RasterError> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(RasterError::InvalidFont);
        }
        let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
            .map_err(|_| RasterError::InvalidFont)?;
        Ok(Self { font })
    }

    fn text_width(&self, text: &str, px: f32) -> f32 {
        kerned_text_width(&self.font, text, px)
    }

    fn wrap(&self, text: &str, px: f32, max_width: f32) -> Vec<String> {
        wrap_lines_with_measure(text, max_width, |t| self.text_width(t, px))
    }
}

/// The one line-breaking implementation (Gemini slice,
/// #102): greedy word wrap at `max_width`, paragraphs
/// split on `\n`, over-wide words broken by character,
/// every candidate measured whole (kern pairs across the
/// joining space included). Raster paint and layout line
/// counting both call this, so a layout box reserves
/// exactly the lines paint will draw — previously layout
/// summed word+space widths separately, never broke long
/// words, and ignored paragraphs, so hit-test geometry
/// could desynchronise from painted output.
fn wrap_lines_with_measure(
    text: &str,
    max_width: f32,
    measure: impl Fn(&str) -> f32,
) -> Vec<String> {
    fn break_long_word(
        word: &str,
        max_width: f32,
        measure: &impl Fn(&str) -> f32,
        lines: &mut Vec<String>,
    ) -> String {
        let mut chunk = String::new();
        for ch in word.chars() {
            let next = format!("{chunk}{ch}");
            if measure(&next) > max_width && !chunk.is_empty() {
                lines.push(chunk);
                chunk = ch.to_string();
            } else {
                chunk = next;
            }
        }
        chunk
    }
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if measure(&candidate) <= max_width {
                line = candidate;
            } else if line.is_empty() {
                line = break_long_word(word, max_width, &measure, &mut lines);
            } else {
                lines.push(line);
                line = if measure(word) > max_width {
                    break_long_word(word, max_width, &measure, &mut lines)
                } else {
                    word.to_string()
                };
            }
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Wrap `text` at `px`/`max_width` with the pinned font:
/// the exact lines the raster backend paints. Layout uses
/// `wrap_text_lines(..).len()` for text-leaf height.
pub fn wrap_text_lines(text: &str, px: f32, max_width: f32) -> Vec<String> {
    wrap_lines_with_measure(text, max_width, |t| measure_text_width(t, px))
}

impl RasterBackend for CpuRasterBackend {
    fn rasterize(
        &mut self,
        list: &DisplayList,
        target: RasterTarget,
    ) -> Result<RgbaFrame, RasterError> {
        let (out_w, out_h) = validate(list, target)?;
        let scale = target.scale;
        let mut frame = RgbaFrame {
            width: out_w,
            height: out_h,
            pixels: vec![255u8; (out_w as usize) * (out_h as usize) * 4],
        };
        // Active overflow clips in device px (PR5),
        // validated balanced and depth-capped above.
        let mut clip_stack: Vec<(RectF, f32)> = Vec::new();
        for op in &list.ops {
            match op {
                DisplayOp::PushClip { rect, radius } => {
                    clip_stack.push((scale_rect(*rect, scale), radius * scale));
                }
                DisplayOp::PopClip => {
                    clip_stack.pop();
                }
                DisplayOp::FillRect {
                    rect,
                    color,
                    radius,
                } => {
                    fill_rounded_rect(
                        &mut frame,
                        scale_rect(*rect, scale),
                        *color,
                        radius * scale,
                        &clip_stack,
                    );
                }
                DisplayOp::StrokeRect {
                    rect,
                    color,
                    width,
                    radius,
                } => {
                    stroke_rounded_rect(
                        &mut frame,
                        scale_rect(*rect, scale),
                        *color,
                        width * scale,
                        radius * scale,
                        &clip_stack,
                    );
                }
                DisplayOp::Text {
                    x,
                    y,
                    max_width,
                    text,
                    font_size,
                    line_height,
                    color,
                    align,
                    bold,
                    underline,
                } => {
                    let px = (font_size * scale).max(1.0);
                    let max_w = (max_width * scale).max(1.0);
                    let lines = self.wrap(text, px, max_w);
                    let ascent = self
                        .font
                        .horizontal_line_metrics(px)
                        .map(|m| m.ascent)
                        .unwrap_or(px * 0.8);
                    for (i, line) in lines.iter().enumerate() {
                        if line.is_empty() {
                            continue;
                        }
                        let line_w = self.text_width(line, px);
                        let start_x = match align {
                            TextAlign::Left => x * scale,
                            TextAlign::Center => x * scale + ((max_w - line_w) / 2.0).max(0.0),
                            TextAlign::Right => x * scale + (max_w - line_w).max(0.0),
                        };
                        let baseline = y * scale + ascent + (i as f32) * line_height * scale;
                        draw_text_line(
                            &mut frame,
                            &self.font,
                            line,
                            start_x,
                            baseline,
                            px,
                            *color,
                            *bold,
                            &clip_stack,
                        );
                        if *underline {
                            let uy = baseline + (px * 0.12).max(1.0);
                            fill_rounded_rect(
                                &mut frame,
                                RectF {
                                    x: start_x,
                                    y: uy,
                                    width: line_w,
                                    height: (scale).max(1.0),
                                },
                                *color,
                                0.0,
                                &clip_stack,
                            );
                        }
                    }
                }
            }
        }
        Ok(frame)
    }
}

fn scale_rect(rect: RectF, scale: f32) -> RectF {
    RectF {
        x: rect.x * scale,
        y: rect.y * scale,
        width: rect.width * scale,
        height: rect.height * scale,
    }
}

fn blend_pixel(
    frame: &mut RgbaFrame,
    x: i32,
    y: i32,
    color: Rgba8,
    coverage: f32,
    clip_stack: &[(RectF, f32)],
) {
    if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
        return;
    }
    // Overflow clip (PR5): the pixel centre must lie inside
    // every active clip, rounded corners included.
    if !clip_stack.is_empty() {
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        if clip_stack
            .iter()
            .any(|(rect, radius)| !inside_rounded(*rect, *radius, px, py))
        {
            return;
        }
    }
    let alpha = (color.a as f32 / 255.0) * coverage.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    let off = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
    for (i, src) in [color.r, color.g, color.b].iter().enumerate() {
        let dst = frame.pixels[off + i] as f32;
        frame.pixels[off + i] = (*src as f32 * alpha + dst * (1.0 - alpha)).round() as u8;
    }
    frame.pixels[off + 3] = 255;
}

/// Point-in-rounded-rect test at pixel centres (deterministic,
/// no anti-aliasing beyond glyph coverage).
fn inside_rounded(rect: RectF, radius: f32, px: f32, py: f32) -> bool {
    if px < rect.x || py < rect.y || px >= rect.x + rect.width || py >= rect.y + rect.height {
        return false;
    }
    let r = radius.min(rect.width / 2.0).min(rect.height / 2.0).max(0.0);
    if r <= 0.0 {
        return true;
    }
    let cx = if px < rect.x + r {
        rect.x + r
    } else if px >= rect.x + rect.width - r {
        rect.x + rect.width - r
    } else {
        return true;
    };
    let cy = if py < rect.y + r {
        rect.y + r
    } else if py >= rect.y + rect.height - r {
        rect.y + rect.height - r
    } else {
        return true;
    };
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy <= r * r
}

/// Loop bounds for a rect op: the rect intersected with
/// the frame and every active clip's axis-aligned bounds,
/// so a hostile huge rect (or huge clip) cannot make the
/// rasterizer iterate off-frame pixels. Pixel results are
/// identical: `blend_pixel` already discarded those.
fn bounded_loop(
    frame: &RgbaFrame,
    rect: RectF,
    clip_stack: &[(RectF, f32)],
) -> (i32, i32, i32, i32) {
    let mut x0 = rect.x.floor();
    let mut y0 = rect.y.floor();
    let mut x1 = (rect.x + rect.width).ceil();
    let mut y1 = (rect.y + rect.height).ceil();
    for (clip, _) in clip_stack {
        x0 = x0.max(clip.x.floor());
        y0 = y0.max(clip.y.floor());
        x1 = x1.min((clip.x + clip.width).ceil());
        y1 = y1.min((clip.y + clip.height).ceil());
    }
    (
        (x0 as i32).clamp(0, frame.width as i32),
        (y0 as i32).clamp(0, frame.height as i32),
        (x1 as i32).clamp(0, frame.width as i32),
        (y1 as i32).clamp(0, frame.height as i32),
    )
}

fn fill_rounded_rect(
    frame: &mut RgbaFrame,
    rect: RectF,
    color: Rgba8,
    radius: f32,
    clip_stack: &[(RectF, f32)],
) {
    if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 {
        return;
    }
    let (x0, y0, x1, y1) = bounded_loop(frame, rect, clip_stack);
    for y in y0..y1 {
        for x in x0..x1 {
            if inside_rounded(rect, radius, x as f32 + 0.5, y as f32 + 0.5) {
                blend_pixel(frame, x, y, color, 1.0, clip_stack);
            }
        }
    }
}

fn stroke_rounded_rect(
    frame: &mut RgbaFrame,
    rect: RectF,
    color: Rgba8,
    width: f32,
    radius: f32,
    clip_stack: &[(RectF, f32)],
) {
    if rect.width <= 0.0 || rect.height <= 0.0 || color.a == 0 || width <= 0.0 {
        return;
    }
    let inner = RectF {
        x: rect.x + width,
        y: rect.y + width,
        width: (rect.width - 2.0 * width).max(0.0),
        height: (rect.height - 2.0 * width).max(0.0),
    };
    let inner_radius = (radius - width).max(0.0);
    let (x0, y0, x1, y1) = bounded_loop(frame, rect, clip_stack);
    for y in y0..y1 {
        for x in x0..x1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            if inside_rounded(rect, radius, px, py) && !inside_rounded(inner, inner_radius, px, py)
            {
                blend_pixel(frame, x, y, color, 1.0, clip_stack);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // internal raster primitive; params are one text run
fn draw_text_line(
    frame: &mut RgbaFrame,
    font: &fontdue::Font,
    line: &str,
    start_x: f32,
    baseline: f32,
    px: f32,
    color: Rgba8,
    bold: bool,
    clip_stack: &[(RectF, f32)],
) {
    let mut pen_x = start_x;
    let mut prev: Option<char> = None;
    for ch in line.chars() {
        // Pair kerning moves the pen before this glyph, the
        // same adjustment `kerned_text_width` measures
        // (ADR-0078), so painted width equals measured width.
        if let Some(left) = prev {
            pen_x += font.horizontal_kern(left, ch, px).unwrap_or(0.0);
        }
        prev = Some(ch);
        let (metrics, coverage) = font.rasterize(ch, px);
        let glyph_x = pen_x.round() as i32 + metrics.xmin;
        // fontdue ymin is the offset of the bitmap bottom
        // from the baseline.
        let glyph_y = baseline.round() as i32 - metrics.ymin - metrics.height as i32;
        for row in 0..metrics.height {
            for col in 0..metrics.width {
                let cov = coverage[row * metrics.width + col] as f32 / 255.0;
                if cov > 0.0 {
                    blend_pixel(
                        frame,
                        glyph_x + col as i32,
                        glyph_y + row as i32,
                        color,
                        cov,
                        clip_stack,
                    );
                    if bold {
                        // Deterministic faux-bold: second pass
                        // one device pixel right.
                        blend_pixel(
                            frame,
                            glyph_x + col as i32 + 1,
                            glyph_y + row as i32,
                            color,
                            cov,
                            clip_stack,
                        );
                    }
                }
            }
        }
        pen_x += metrics.advance_width;
    }
}

/// Encode a frame as metadata-free PNG: only IHDR/IDAT/IEND
/// chunks (the `png` encoder adds no tIME/tEXt by default and
/// we set none), pinned compression + filter so bytes are
/// identical across runs for identical pixels.
pub fn encode_png(frame: &RgbaFrame) -> Result<Vec<u8>, RasterError> {
    if frame.pixels.len() != (frame.width as usize) * (frame.height as usize) * 4 {
        return Err(RasterError::PngEncode("pixel buffer size mismatch".into()));
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Best);
        encoder.set_filter(png::FilterType::Paeth);
        let mut writer = encoder
            .write_header()
            .map_err(|err| RasterError::PngEncode(err.to_string()))?;
        writer
            .write_image_data(&frame.pixels)
            .map_err(|err| RasterError::PngEncode(err.to_string()))?;
        writer
            .finish()
            .map_err(|err| RasterError::PngEncode(err.to_string()))?;
    }
    if out.len() > MAX_PNG_BYTES {
        return Err(RasterError::PngTooLarge);
    }
    Ok(out)
}

/// Chunk type names in a PNG byte stream, in order. Used to
/// prove captures carry no metadata chunks.
pub fn png_chunk_types(bytes: &[u8]) -> Vec<String> {
    let mut chunks = Vec::new();
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return chunks;
    }
    let mut pos = 8usize;
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = String::from_utf8_lossy(&bytes[pos + 4..pos + 8]).into_owned();
        chunks.push(kind);
        pos += 8 + len + 4;
    }
    chunks
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_list() -> DisplayList {
        DisplayList {
            ops: vec![
                DisplayOp::FillRect {
                    rect: RectF {
                        x: 10.0,
                        y: 10.0,
                        width: 200.0,
                        height: 100.0,
                    },
                    color: Rgba8 {
                        r: 238,
                        g: 238,
                        b: 238,
                        a: 255,
                    },
                    radius: 8.0,
                },
                DisplayOp::Text {
                    x: 20.0,
                    y: 20.0,
                    max_width: 180.0,
                    text: "Example Domain".to_string(),
                    font_size: 20.0,
                    line_height: 25.0,
                    color: Rgba8::BLACK,
                    align: TextAlign::Left,
                    bold: true,
                    underline: false,
                },
            ],
        }
    }

    #[test]
    fn raster_pinned_font_hash_matches_asset() {
        assert_eq!(sha256_hex(PINNED_FONT_BYTES), PINNED_FONT_SHA256);
    }

    #[test]
    fn raster_same_list_twice_byte_identical_png() {
        let target = RasterTarget {
            width: 320,
            height: 200,
            scale: 1.0,
        };
        let mut a = CpuRasterBackend::new().expect("backend");
        let mut b = CpuRasterBackend::new().expect("backend");
        let png_a =
            encode_png(&a.rasterize(&sample_list(), target).expect("raster a")).expect("png a");
        let png_b =
            encode_png(&b.rasterize(&sample_list(), target).expect("raster b")).expect("png b");
        assert_eq!(png_a, png_b, "PNG bytes must be deterministic");
        assert!(!a
            .rasterize(&sample_list(), target)
            .expect("raster")
            .is_blank());
    }

    #[test]
    fn png_encoder_emits_no_metadata_chunks() {
        let target = RasterTarget {
            width: 64,
            height: 64,
            scale: 1.0,
        };
        let mut backend = CpuRasterBackend::new().expect("backend");
        let frame = backend.rasterize(&sample_list(), target).expect("raster");
        let png = encode_png(&frame).expect("png");
        let chunks = png_chunk_types(&png);
        assert_eq!(chunks.first().map(String::as_str), Some("IHDR"));
        assert_eq!(chunks.last().map(String::as_str), Some("IEND"));
        for forbidden in ["tIME", "tEXt", "zTXt", "iTXt"] {
            assert!(
                !chunks.iter().any(|c| c == forbidden),
                "metadata chunk {forbidden} must not appear: {chunks:?}"
            );
        }
    }

    #[test]
    fn raster_oversized_target_rejected_without_allocation() {
        let mut backend = CpuRasterBackend::new().expect("backend");
        for target in [
            RasterTarget {
                width: 100_000,
                height: 100_000,
                scale: 1.0,
            },
            RasterTarget {
                width: 0,
                height: 100,
                scale: 1.0,
            },
            RasterTarget {
                width: 100,
                height: 100,
                scale: 100.0,
            },
            RasterTarget {
                width: 4096,
                height: 4096,
                scale: 4.0,
            },
        ] {
            assert!(
                backend.rasterize(&sample_list(), target).is_err(),
                "target {target:?} must be rejected"
            );
        }
    }

    #[test]
    fn raster_text_wraps_within_max_width() {
        let list = DisplayList {
            ops: vec![DisplayOp::Text {
                x: 0.0,
                y: 0.0,
                max_width: 120.0,
                text: "one two three four five six seven eight".to_string(),
                font_size: 16.0,
                line_height: 20.0,
                color: Rgba8::BLACK,
                align: TextAlign::Left,
                bold: false,
                underline: false,
            }],
        };
        let mut backend = CpuRasterBackend::new().expect("backend");
        let frame = backend
            .rasterize(
                &list,
                RasterTarget {
                    width: 200,
                    height: 200,
                    scale: 1.0,
                },
            )
            .expect("raster");
        // Wrapped text paints below the first line.
        let dark_below = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .any(|(i, px)| (i as u32 / frame.width) > 25 && px[0] < 100);
        assert!(dark_below, "wrapped lines must paint below line one");
    }

    #[test]
    fn wrap_long_word_after_short_word_breaks_by_char() {
        // Dot P2: an over-wide word following another word
        // must break by char on its fresh line, exactly like
        // a leading over-wide word.
        let backend = CpuRasterBackend::new().expect("backend");
        let long = "https://example.test/some/very/long/identifier/path";
        let lines = backend.wrap(&format!("see {long}"), 16.0, 120.0);
        assert!(lines.len() > 2, "long word must split: {lines:?}");
        for line in &lines {
            assert!(
                backend.text_width(line, 16.0) <= 120.0,
                "line exceeds max width: {line:?}"
            );
        }
        assert_eq!(lines[0], "see");
    }

    #[test]
    fn wrap_text_lines_matches_backend_wrap_including_long_words_and_paragraphs() {
        // #102 unified wrapping: the public layout-facing
        // breaker is the raster backend's breaker.
        let backend = CpuRasterBackend::new().expect("backend");
        for (text, px, w) in [
            ("AVATAR Wave To Yo ffi office fluff wraps here", 16.0, 180.0),
            (
                "see https://example.test/some/very/long/identifier/path end",
                16.0,
                120.0,
            ),
            (
                "first paragraph wraps a little\nsecond AVATAR Wave paragraph",
                14.0,
                160.0,
            ),
            ("", 16.0, 120.0),
        ] {
            assert_eq!(
                wrap_text_lines(text, px, w),
                backend.wrap(text, px, w),
                "shared wrap for {text:?}"
            );
            for line in wrap_text_lines(text, px, w) {
                assert!(
                    measure_text_width(&line, px) <= w || line.chars().count() == 1,
                    "line {line:?} exceeds {w}"
                );
            }
        }
    }

    #[test]
    fn text_width_applies_pair_kerning() {
        // ADR-0078: AV is a kern pair in DejaVu Sans
        // (-131 units of 2048 upem = -1.023px at 16px);
        // the kerned width must be the advance sum minus
        // that adjustment, matching Chromium/HarfBuzz.
        let backend = CpuRasterBackend::new().expect("backend");
        let advance_sum: f32 = "AV"
            .chars()
            .map(|ch| backend.font.metrics(ch, 16.0).advance_width)
            .sum();
        let kerned = backend.text_width("AV", 16.0);
        assert!(
            (advance_sum - kerned - 131.0 * 16.0 / 2048.0).abs() < 0.01,
            "AV kern adjustment: advance {advance_sum}, kerned {kerned}"
        );
        // A pair with no kern entry keeps the advance sum.
        let plain_sum: f32 = "mm"
            .chars()
            .map(|ch| backend.font.metrics(ch, 16.0).advance_width)
            .sum();
        assert!((backend.text_width("mm", 16.0) - plain_sum).abs() < 0.01);
        // The shared layout measure is the same number.
        assert!(
            (measure_text_width("AVATAR Wave", 16.0) - backend.text_width("AVATAR Wave", 16.0))
                .abs()
                < 0.001
        );
    }

    #[test]
    fn text_width_kerning_closes_chromium_gap_on_kern_fixture() {
        // Spike fixture (parley-spike.md): Chromium with
        // the same DejaVu at 16px measures 356px; the
        // unkerned advance sum was 368.01px (delta 12.01).
        // Pair kerning alone must land within the 2px
        // oracle threshold; the residual is ligatures.
        let width =
            measure_text_width("AVATAR Wave To Yo ffi office fluff \u{2014} 1,234.56", 16.0);
        assert!(
            (width - 356.0).abs() <= 2.0,
            "kerned width {width} vs Chromium 356"
        );
    }

    fn pixel(frame: &RgbaFrame, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
        frame.pixels[off..off + 4].try_into().expect("pixel")
    }

    #[test]
    fn raster_push_clip_clips_fill_and_text_to_rect() {
        // SPEC G16: text inside an overflow clip must not
        // paint outside it, exactly like fills.
        let list = DisplayList {
            ops: vec![
                DisplayOp::PushClip {
                    rect: RectF {
                        x: 0.0,
                        y: 0.0,
                        width: 60.0,
                        height: 40.0,
                    },
                    radius: 0.0,
                },
                DisplayOp::FillRect {
                    rect: RectF {
                        x: 0.0,
                        y: 0.0,
                        width: 200.0,
                        height: 40.0,
                    },
                    color: Rgba8 {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                    radius: 0.0,
                },
                DisplayOp::Text {
                    x: 0.0,
                    y: 0.0,
                    max_width: 400.0,
                    text: "WWWWWWWWWW".to_string(),
                    font_size: 20.0,
                    line_height: 25.0,
                    color: Rgba8::BLACK,
                    align: TextAlign::Left,
                    bold: false,
                    underline: false,
                },
                DisplayOp::PopClip,
            ],
        };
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
        assert_eq!(pixel(&frame, 30, 35)[0], 255, "fill paints inside clip");
        assert_eq!(
            pixel(&frame, 100, 20),
            [255, 255, 255, 255],
            "nothing paints outside the clip rect"
        );
        assert_eq!(
            pixel(&frame, 150, 10),
            [255, 255, 255, 255],
            "glyphs are clipped too, not just fills"
        );
    }

    #[test]
    fn raster_unbalanced_clip_is_rejected_not_panicked() {
        let mut backend = CpuRasterBackend::new().expect("backend");
        let target = RasterTarget {
            width: 64,
            height: 64,
            scale: 1.0,
        };
        for ops in [
            vec![DisplayOp::PopClip],
            vec![DisplayOp::PushClip {
                rect: RectF {
                    x: 0.0,
                    y: 0.0,
                    width: 10.0,
                    height: 10.0,
                },
                radius: 0.0,
            }],
            vec![
                DisplayOp::PushClip {
                    rect: RectF {
                        x: f32::NAN,
                        y: 0.0,
                        width: 10.0,
                        height: 10.0,
                    },
                    radius: 0.0,
                },
                DisplayOp::PopClip,
            ],
        ] {
            assert_eq!(
                backend.rasterize(&DisplayList { ops }, target),
                Err(RasterError::UnbalancedClip)
            );
        }
    }

    #[test]
    fn raster_clip_depth_over_cap_is_rejected() {
        let mut ops = Vec::new();
        for _ in 0..=MAX_CLIP_DEPTH {
            ops.push(DisplayOp::PushClip {
                rect: RectF {
                    x: 0.0,
                    y: 0.0,
                    width: 10.0,
                    height: 10.0,
                },
                radius: 0.0,
            });
        }
        for _ in 0..=MAX_CLIP_DEPTH {
            ops.push(DisplayOp::PopClip);
        }
        let mut backend = CpuRasterBackend::new().expect("backend");
        assert_eq!(
            backend.rasterize(
                &DisplayList { ops },
                RasterTarget {
                    width: 64,
                    height: 64,
                    scale: 1.0
                }
            ),
            Err(RasterError::ClipDepthExceeded)
        );
    }

    #[test]
    fn raster_rounded_clip_cuts_corners() {
        let list = DisplayList {
            ops: vec![
                DisplayOp::PushClip {
                    rect: RectF {
                        x: 0.0,
                        y: 0.0,
                        width: 80.0,
                        height: 80.0,
                    },
                    radius: 40.0,
                },
                DisplayOp::FillRect {
                    rect: RectF {
                        x: 0.0,
                        y: 0.0,
                        width: 80.0,
                        height: 80.0,
                    },
                    color: Rgba8 {
                        r: 255,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                    radius: 0.0,
                },
                DisplayOp::PopClip,
            ],
        };
        let mut backend = CpuRasterBackend::new().expect("backend");
        let frame = backend
            .rasterize(
                &list,
                RasterTarget {
                    width: 80,
                    height: 80,
                    scale: 1.0,
                },
            )
            .expect("raster");
        assert_eq!(pixel(&frame, 1, 1), [255, 255, 255, 255], "corner cut");
        assert_eq!(pixel(&frame, 40, 40)[0], 255, "centre paints");
    }
}
