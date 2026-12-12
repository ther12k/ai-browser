use ipc_proto::types::{Rect, TaintedText, VisibilityState};

/// Resolved paint properties produced by `dom_css` and `layout` for a single box.
#[derive(Debug, Clone, Copy)]
pub struct ComputedVisualStyle {
    pub display_none: bool,
    pub visibility_hidden: bool,
    pub effective_opacity: f32, // Product of ancestor opacities (0.0..=1.0)
    pub font_size_px: f32,
    pub text_color: Rgba,
    pub effective_bg_color: Rgba, // Composited against nearest opaque ancestor
    pub clipped_to_zero: bool,    // True if overflow:hidden or clip-path collapses paint rect
    pub aria_hidden: bool,
}

/// Defined in `dom_css` since PR #71 (CSS ownership);
/// re-exported here so `layout::taint_filter::Rgba`
/// paths (including the redteam suite) are unchanged.
pub use dom_css::Rgba;

#[derive(Debug, Clone, Copy)]
pub struct TaintFilterConfig {
    pub min_opacity: f32,
    pub min_font_size_px: f32,
    pub min_box_dimension_px: f32,
    pub min_contrast_ratio: f32,
    pub max_text_bytes_per_node: usize,
}

impl Default for TaintFilterConfig {
    fn default() -> Self {
        Self {
            min_opacity: 0.15,
            min_font_size_px: 4.0,
            min_box_dimension_px: 2.0,
            // Blocks white-on-white / near-camouflaged prompt injections while
            // preserving intentionally subtle placeholder or secondary UI text.
            min_contrast_ratio: 1.35,
            max_text_bytes_per_node: 512,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterRejection {
    CssHidden,
    LowOpacity,
    MicroFont,
    ZeroAreaOrClipped,
    CamouflagedContrast,
    OccludedOrOffscreen,
}

/// Evaluates whether a layout node is genuinely readable by a human user.
pub fn check_visual_honesty(
    style: &ComputedVisualStyle,
    bounds: Rect,
    visibility: VisibilityState,
    cfg: &TaintFilterConfig,
) -> Result<(), FilterRejection> {
    if style.display_none || style.visibility_hidden || style.aria_hidden {
        return Err(FilterRejection::CssHidden);
    }
    if style.effective_opacity < cfg.min_opacity || style.text_color.a < cfg.min_opacity {
        return Err(FilterRejection::LowOpacity);
    }
    if style.clipped_to_zero
        || bounds.width < cfg.min_box_dimension_px
        || bounds.height < cfg.min_box_dimension_px
    {
        return Err(FilterRejection::ZeroAreaOrClipped);
    }
    if matches!(visibility, VisibilityState::FullyOccluded) {
        return Err(FilterRejection::OccludedOrOffscreen);
    }
    if style.font_size_px > 0.0 && style.font_size_px < cfg.min_font_size_px {
        return Err(FilterRejection::MicroFont);
    }

    let fg = alpha_blend(style.text_color, style.effective_bg_color);
    let contrast = wcag_contrast_ratio(fg, style.effective_bg_color);
    if contrast < cfg.min_contrast_ratio {
        return Err(FilterRejection::CamouflagedContrast);
    }

    Ok(())
}

/// Sanitizes visible DOM text before wrapping it as `TaintedText` for IPC.
pub fn extract_safe_tainted_text(
    raw: &str,
    style: &ComputedVisualStyle,
    bounds: Rect,
    visibility: VisibilityState,
    cfg: &TaintFilterConfig,
) -> Option<TaintedText> {
    check_visual_honesty(style, bounds, visibility, cfg).ok()?;

    // Normalize whitespace and strip Unicode Tag characters (U+E0000..=U+E007F)
    // frequently used to smuggle invisible ASCII instructions into LLMs.
    let mut normalized = String::with_capacity(raw.len().min(cfg.max_text_bytes_per_node));
    let mut prev_space = false;

    for ch in raw.chars() {
        if ('\u{E0000}'..='\u{E007F}').contains(&ch)
            || matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{FEFF}')
            || (ch.is_control() && ch != '\n')
        {
            continue;
        }
        let is_ws = ch.is_whitespace();
        if is_ws {
            if !prev_space && !normalized.is_empty() {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            if normalized.len() + ch.len_utf8() > cfg.max_text_bytes_per_node {
                normalized.push_str("...");
                break;
            }
            normalized.push(ch);
            prev_space = false;
        }
    }

    let trimmed = normalized.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(TaintedText::from_untrusted(trimmed))
    }
}

fn alpha_blend(fg: Rgba, bg: Rgba) -> Rgba {
    let a = fg.a.clamp(0.0, 1.0);
    Rgba {
        r: ((fg.r as f32 * a) + (bg.r as f32 * (1.0 - a))).round() as u8,
        g: ((fg.g as f32 * a) + (bg.g as f32 * (1.0 - a))).round() as u8,
        b: ((fg.b as f32 * a) + (bg.b as f32 * (1.0 - a))).round() as u8,
        a: 1.0,
    }
}

fn relative_luminance(c: Rgba) -> f32 {
    let channel = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
}

fn wcag_contrast_ratio(c1: Rgba, c2: Rgba) -> f32 {
    let l1 = relative_luminance(c1);
    let l2 = relative_luminance(c2);
    let (lighter, darker) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
    (lighter + 0.05) / (darker + 0.05)
}
