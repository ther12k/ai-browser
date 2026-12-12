//! Minimal inline-CSS parser for `style="..."` attributes.
//!
//! Parses the subset of CSS needed to drive both taffy geometry and
//! `ComputedVisualStyle`: display / flex-direction / width / height / padding /
//! margin / gap / position / z-index, plus opacity / visibility / font-size /
//! color / background-color / overflow / aria-hidden. Anything unrecognised is
//! ignored (defaults apply) rather than failing the whole document.
//!
//! `overflow: hidden` maps to `clips_children` on the layout box, **not** to
//! `ComputedVisualStyle::clipped_to_zero`: an overflow-hidden container is
//! still genuinely readable, it just clips its descendants. `clipped_to_zero`
//! stays false; zero-area boxes are already dropped by the bounds check in
//! `check_visual_honesty`.

use crate::taint_filter::Rgba;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LengthSpec {
    Px(f32),
    /// Fraction in [0.0, 1.0], e.g. `50%` -> `Percent(0.5)`.
    Percent(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DimensionSpec {
    Length(f32),
    Percent(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayValue {
    None,
    Block,
    Flex,
    InlineBlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexDirectionValue {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionValue {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

/// One side's spacing value; `[top, right, bottom, left]`.
pub type Spacing = [LengthSpec; 4];

#[derive(Debug, Clone)]
pub struct ParsedStyle {
    pub display: DisplayValue,
    pub flex_direction: FlexDirectionValue,
    pub width: Option<DimensionSpec>,
    pub height: Option<DimensionSpec>,
    pub padding: Spacing,
    pub margin: Spacing,
    pub gap: Option<LengthSpec>,
    pub position: PositionValue,
    pub z_index: Option<i32>,
    pub opacity: Option<f32>,
    pub visibility_hidden: bool,
    pub font_size_px: Option<f32>,
    pub color: Option<Rgba>,
    pub background_color: Option<Rgba>,
    pub overflow_hidden: bool,
    pub aria_hidden: bool,
}

impl Default for ParsedStyle {
    fn default() -> Self {
        Self {
            display: DisplayValue::Block,
            flex_direction: FlexDirectionValue::Row,
            width: None,
            height: None,
            padding: [LengthSpec::Px(0.0); 4],
            margin: [LengthSpec::Px(0.0); 4],
            gap: None,
            position: PositionValue::Static,
            z_index: None,
            opacity: None,
            visibility_hidden: false,
            font_size_px: None,
            color: None,
            background_color: None,
            overflow_hidden: false,
            aria_hidden: false,
        }
    }
}

/// A parsed style with inherited properties resolved against its ancestors.
#[derive(Debug, Clone)]
pub struct ResolvedStyle {
    pub parsed: ParsedStyle,
    /// Product of this node's opacity and every ancestor's opacity.
    pub effective_opacity: f32,
    /// This node's background if opaque, else the nearest opaque ancestor's,
    /// else white.
    pub effective_bg_color: Rgba,
    pub font_size_px: f32,
    pub text_color: Rgba,
}

pub const DEFAULT_TEXT_COLOR: Rgba = Rgba { r: 20, g: 20, b: 20, a: 1.0 };
pub const DEFAULT_BG_COLOR: Rgba = Rgba { r: 255, g: 255, b: 255, a: 1.0 };
pub const DEFAULT_FONT_SIZE_PX: f32 = 16.0;

/// Apply one `property: value` CSS declaration to a `ParsedStyle`.
/// Shared by inline `style="..."` parsing and the stylesheet cascade, so
/// both paths interpret every property identically. Unknown properties
/// are ignored (defaults apply) rather than failing the whole document.
fn apply_declaration(style: &mut ParsedStyle, prop: &str, value: &str) {
    let prop = prop.trim().to_ascii_lowercase();
    let value = value.trim().to_ascii_lowercase();
    match prop.as_str() {
        "display" => {
            style.display = match value.as_str() {
                "none" => DisplayValue::None,
                "flex" => DisplayValue::Flex,
                "inline-block" => DisplayValue::InlineBlock,
                _ => DisplayValue::Block,
            };
        }
        "flex-direction" => {
            style.flex_direction = match value.as_str() {
                "column" => FlexDirectionValue::Column,
                "row-reverse" => FlexDirectionValue::RowReverse,
                "column-reverse" => FlexDirectionValue::ColumnReverse,
                _ => FlexDirectionValue::Row,
            };
        }
        "width" => style.width = parse_dimension(&value),
        "height" => style.height = parse_dimension(&value),
        "padding" => {
            if let Some(sp) = parse_spacing(&value) {
                style.padding = sp;
            }
        }
        "margin" => {
            if let Some(sp) = parse_spacing(&value) {
                style.margin = sp;
            }
        }
        "gap" => style.gap = parse_length(&value),
        "position" => {
            style.position = match value.as_str() {
                "relative" => PositionValue::Relative,
                "absolute" => PositionValue::Absolute,
                "fixed" => PositionValue::Fixed,
                "sticky" => PositionValue::Sticky,
                _ => PositionValue::Static,
            };
        }
        "z-index" => {
            if let Ok(z) = value.parse::<i32>() {
                style.z_index = Some(z);
            }
        }
        "opacity" => {
            if let Ok(o) = value.parse::<f32>() {
                style.opacity = Some(o.clamp(0.0, 1.0));
            }
        }
        "visibility" => {
            style.visibility_hidden = value == "hidden";
        }
        "font-size" => {
            if let Some(px) = parse_px(&value) {
                style.font_size_px = Some(px);
            }
        }
        "color" => style.color = parse_color(&value),
        "background-color" => style.background_color = parse_color(&value),
        "background" => style.background_color = parse_color(&value),
        "overflow" => {
            style.overflow_hidden =
                value == "hidden" || value == "clip" || value == "scroll";
        }
        "overflow-x" | "overflow-y" => {
            if value == "hidden" || value == "clip" || value == "scroll" {
                style.overflow_hidden = true;
            }
        }
        _ => {}
    }
}

/// Apply a `prop: value; ...` declaration block to a `ParsedStyle`.
fn apply_declarations(style: &mut ParsedStyle, raw: &str) {
    for decl in raw.split(';') {
        let Some((prop, value)) = decl.split_once(':') else {
            continue;
        };
        apply_declaration(style, prop, value);
    }
}

/// Parse the `style` attribute (plus `aria-hidden` / `hidden`-related attrs)
/// of one element into a `ParsedStyle`.
pub fn parse_style(attrs: &HashMap<String, String>) -> ParsedStyle {
    let mut style = ParsedStyle::default();
    style.aria_hidden = attrs
        .get("aria-hidden")
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if let Some(raw) = attrs.get("style") {
        apply_declarations(&mut style, raw);
    }
    style
}

/// One simple CSS selector: a tag name, a `.class`, or an `#id`.
/// Specificity follows the usual weights: tag 1, `.class` 10, `#id` 100.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CssSelector {
    Tag(String),
    Class(String),
    Id(String),
}

impl CssSelector {
    pub fn specificity(&self) -> u32 {
        match self {
            CssSelector::Tag(_) => 1,
            CssSelector::Class(_) => 10,
            CssSelector::Id(_) => 100,
        }
    }

    /// Does this selector match an element with the given tag (lowercase),
    /// whitespace-separated class tokens, and `id` attribute?
    pub fn matches(&self, tag: &str, classes: &[&str], id: Option<&str>) -> bool {
        match self {
            CssSelector::Tag(t) => t == tag,
            CssSelector::Class(c) => classes.iter().any(|cls| cls == c),
            CssSelector::Id(i) => id == Some(i.as_str()),
        }
    }
}

/// One parsed `selector { declarations }` rule. `order` is the rule's
/// position in document order across all stylesheets, so ties in
/// specificity resolve to the later rule, as in a real cascade.
#[derive(Debug, Clone)]
pub struct CssRule {
    pub selector: CssSelector,
    pub specificity: u32,
    pub order: usize,
    pub declarations: Vec<(String, String)>,
}

/// A parsed `<style>` stylesheet (or several, concatenated in document
/// order). Only simple selectors are recognised; complex selectors
/// (descendant / child / sibling combinators, pseudo-classes, attribute
/// selectors, compound selectors) and `@`-rules are ignored gracefully
/// instead of panicking or failing the whole document.
#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

fn strip_css_comments(css: &str) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            // Unterminated comment: drop everything that follows.
            match css[i + 2..].find("*/") {
                Some(rel) => i += 2 + rel + 2,
                None => break,
            }
        } else {
            // Copy one UTF-8 char at a time so multi-byte text survives.
            let ch_len = css[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            out.push_str(&css[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

fn is_simple_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Parse one simple selector, or `None` for anything unsupported
/// (complex selectors, `@`-rules, empty selectors).
fn parse_simple_selector(raw: &str) -> Option<CssSelector> {
    let sel = raw.trim();
    if let Some(name) = sel.strip_prefix('.') {
        if is_simple_name(name) {
            return Some(CssSelector::Class(name.to_string()));
        }
        return None;
    }
    if let Some(name) = sel.strip_prefix('#') {
        if is_simple_name(name) {
            return Some(CssSelector::Id(name.to_string()));
        }
        return None;
    }
    if !sel.is_empty()
        && sel.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && is_simple_name(sel)
    {
        return Some(CssSelector::Tag(sel.to_ascii_lowercase()));
    }
    None
}

fn parse_declarations(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter_map(|decl| {
            let (prop, value) = decl.split_once(':')?;
            let prop = prop.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if prop.is_empty() || value.is_empty() {
                None
            } else {
                Some((prop, value))
            }
        })
        .collect()
}

/// Find the first `;` or `{` in `text` that is not inside a single- or
/// double-quoted string, returning its byte index and which one it is.
/// A backslash escapes the next character inside a string.
fn first_unquoted_terminator(text: &str) -> Option<(usize, u8)> {
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (idx, byte) in text.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, byte) {
            (Some(_), b'\\') => escaped = true,
            (Some(q), b) if b == q => quote = None,
            (None, b'"') | (None, b'\'') => quote = Some(byte),
            (None, b';') => return Some((idx, b';')),
            (None, b'{') => return Some((idx, b'{')),
            _ => {}
        }
    }
    None
}

impl Stylesheet {
    /// Parse one `<style>` body into rules.
    pub fn parse(css: &str) -> Self {
        Self::parse_all(std::slice::from_ref(&css.to_string()))
    }

    /// Parse several `<style>` bodies in document order; later sheets
    /// get later `order` values, so their rules win specificity ties.
    pub fn parse_all(sheets: &[String]) -> Self {
        let mut rules = Vec::new();
        let mut order = 0usize;
        for sheet in sheets {
            let cleaned = strip_css_comments(sheet);
            let mut rest = cleaned.as_str();
            loop {
                // Consume unsupported statement-form at-rules
                // (`@charset "utf-8";`, `@import "...";`) separately:
                // without this, the text up to the next `{` is treated as
                // one selector, so a valid rule following the at-rule is
                // discarded with it. A `@`-rule whose prelude ends at `{`
                // first is block-form (e.g. `@media { ... }`) and is left
                // for the brace-matching skip below.
                let trimmed = rest.trim_start();
                if trimmed.starts_with('@') {
                    if let Some((term_idx, b';')) = first_unquoted_terminator(trimmed) {
                        rest = &trimmed[term_idx + 1..];
                        continue;
                    }
                }
                let Some(open) = rest.find('{') else {
                    break;
                };
                let selector_text = &rest[..open];
                // Find the matching close brace, counting nested braces
                // so an `@`-rule block (e.g. `@media { ... }`) is
                // skipped whole instead of leaking its inner rules.
                let mut depth = 0usize;
                let mut close = None;
                for (idx, ch) in rest[open..].char_indices() {
                    match ch {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(open + idx);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let Some(close) = close else {
                    // Unterminated block: nothing more can be parsed.
                    break;
                };
                let declarations_text = &rest[open + 1..close];
                rest = &rest[close + 1..];
                if selector_text.trim().starts_with('@') {
                    continue;
                }
                let declarations = parse_declarations(declarations_text);
                if declarations.is_empty() {
                    continue;
                }
                for raw_sel in selector_text.split(',') {
                    if let Some(selector) = parse_simple_selector(raw_sel) {
                        let specificity = selector.specificity();
                        rules.push(CssRule {
                            selector,
                            specificity,
                            order,
                            declarations: declarations.clone(),
                        });
                        order += 1;
                    }
                }
            }
        }
        Self { rules }
    }
}

/// Parse a document's collected `<style>` bodies into one stylesheet.
pub fn parse_stylesheets(sheets: &[String]) -> Stylesheet {
    Stylesheet::parse_all(sheets)
}

/// Merge stylesheet rules with an element's inline `style="..."` into one
/// `ParsedStyle`: matched rules apply in ascending `(specificity,
/// source_order)` order, then inline declarations apply last (highest
/// precedence). `tag` is the element's lowercase tag name.
pub fn cascaded_style(
    tag: &str,
    attrs: &HashMap<String, String>,
    stylesheet: &Stylesheet,
) -> ParsedStyle {
    let mut style = ParsedStyle::default();
    style.aria_hidden = attrs
        .get("aria-hidden")
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let classes: Vec<&str> = attrs
        .get("class")
        .map(|c| c.split_ascii_whitespace().collect())
        .unwrap_or_default();
    let id = attrs.get("id").map(|s| s.as_str());

    let mut matched: Vec<(u32, usize, &(String, String))> = Vec::new();
    for rule in &stylesheet.rules {
        if rule.selector.matches(tag, &classes, id) {
            for decl in &rule.declarations {
                matched.push((rule.specificity, rule.order, decl));
            }
        }
    }
    matched.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    for (_, _, (prop, value)) in matched {
        apply_declaration(&mut style, prop, value);
    }

    if let Some(raw) = attrs.get("style") {
        apply_declarations(&mut style, raw);
    }
    style
}

/// Resolve inherited properties against the nearest resolved ancestor.
pub fn resolve_style(parsed: ParsedStyle, parent: Option<&ResolvedStyle>) -> ResolvedStyle {
    let parent_opacity = parent.map(|p| p.effective_opacity).unwrap_or(1.0);
    let effective_opacity = parent_opacity * parsed.opacity.unwrap_or(1.0);
    let font_size_px = parsed
        .font_size_px
        .or_else(|| parent.map(|p| p.font_size_px))
        .unwrap_or(DEFAULT_FONT_SIZE_PX);
    let text_color = parsed
        .color
        .or_else(|| parent.map(|p| p.text_color))
        .unwrap_or(DEFAULT_TEXT_COLOR);
    let effective_bg_color = match parsed.background_color {
        Some(c) if c.a > 0.0 => c,
        _ => parent
            .map(|p| p.effective_bg_color)
            .unwrap_or(DEFAULT_BG_COLOR),
    };
    ResolvedStyle {
        parsed,
        effective_opacity,
        effective_bg_color,
        font_size_px,
        text_color,
    }
}

/// Rough text metrics for a taffy leaf: average glyph advance ~0.55em, line
/// height ~1.25em. Only used so text leaves have a non-zero intrinsic size;
/// real font shaping is out of scope for this solver.
pub fn text_size_estimate(text: &str, font_size_px: f32) -> (f32, f32) {
    let chars = text.chars().count() as f32;
    (chars * font_size_px * 0.55, font_size_px * 1.25)
}

fn parse_px(value: &str) -> Option<f32> {
    let v = value.trim();
    let num = v.strip_suffix("px").unwrap_or(v);
    num.parse::<f32>().ok().filter(|n| *n >= 0.0)
}

pub fn parse_length(value: &str) -> Option<LengthSpec> {
    let v = value.trim();
    if let Some(pct) = v.strip_suffix('%') {
        let n: f32 = pct.parse().ok()?;
        Some(LengthSpec::Percent((n / 100.0).clamp(0.0, 10.0)))
    } else {
        parse_px(v).map(LengthSpec::Px)
    }
}

pub fn parse_dimension(value: &str) -> Option<DimensionSpec> {
    let v = value.trim();
    if v == "auto" || v.is_empty() {
        return None;
    }
    match parse_length(v) {
        Some(LengthSpec::Px(n)) => Some(DimensionSpec::Length(n)),
        Some(LengthSpec::Percent(p)) => Some(DimensionSpec::Percent(p)),
        None => None,
    }
}

/// CSS 1-4 value shorthand: `a` | `a b` | `a b c` | `a b c d`.
fn parse_spacing(value: &str) -> Option<Spacing> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let vals: Option<Vec<LengthSpec>> = parts.iter().map(|p| parse_length(p)).collect();
    let vals = vals?;
    Some(match vals.len() {
        1 => [vals[0]; 4],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => return None,
    })
}

pub fn parse_color(value: &str) -> Option<Rgba> {
    let v = value.trim();
    if let Some(hex) = v.strip_prefix('#') {
        let h = hex;
        let (r, g, b, a) = match h.len() {
            3 => {
                let d = |i: usize| u8::from_str_radix(&h[i..i + 1].repeat(2), 16).ok();
                (d(0)?, d(1)?, d(2)?, 1.0)
            }
            6 => {
                let d = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
                (d(0)?, d(2)?, d(4)?, 1.0)
            }
            8 => {
                let d = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
                (d(0)?, d(2)?, d(4)?, d(6)? as f32 / 255.0)
            }
            _ => return None,
        };
        return Some(Rgba { r, g, b, a });
    }
    if let Some(inner) = v
        .strip_prefix("rgba(")
        .or_else(|| v.strip_prefix("rgb("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() >= 3 {
            let n = |s: &str| s.trim().parse::<f32>().ok();
            let a = if parts.len() >= 4 {
                n(parts[3]).unwrap_or(1.0)
            } else {
                1.0
            };
            return Some(Rgba {
                r: n(parts[0])? as u8,
                g: n(parts[1])? as u8,
                b: n(parts[2])? as u8,
                a: a.clamp(0.0, 1.0),
            });
        }
        return None;
    }
    Some(match v {
        "white" => Rgba { r: 255, g: 255, b: 255, a: 1.0 },
        "black" => Rgba { r: 0, g: 0, b: 0, a: 1.0 },
        "gray" | "grey" => Rgba { r: 128, g: 128, b: 128, a: 1.0 },
        "red" => Rgba { r: 255, g: 0, b: 0, a: 1.0 },
        "green" => Rgba { r: 0, g: 128, b: 0, a: 1.0 },
        "blue" => Rgba { r: 0, g: 0, b: 255, a: 1.0 },
        "yellow" => Rgba { r: 255, g: 255, b: 0, a: 1.0 },
        "transparent" => Rgba { r: 0, g: 0, b: 0, a: 0.0 },
        _ => return None,
    })
}

/// Map a parsed style onto a taffy style. Callers override `size` for the
/// document root, text leaves, and sized interactive leaves.
pub fn to_taffy_style(parsed: &ParsedStyle) -> taffy::Style {
    use taffy::{
        Dimension, Display, FlexDirection, LengthPercentage, LengthPercentageAuto, Overflow,
        Position, Rect, Size,
    };
    let mut s = taffy::Style::DEFAULT;
    s.display = match parsed.display {
        DisplayValue::None => Display::None,
        DisplayValue::Flex => Display::Flex,
        _ => Display::Block,
    };
    s.flex_direction = match parsed.flex_direction {
        FlexDirectionValue::Row => FlexDirection::Row,
        FlexDirectionValue::RowReverse => FlexDirection::RowReverse,
        FlexDirectionValue::Column => FlexDirection::Column,
        FlexDirectionValue::ColumnReverse => FlexDirection::ColumnReverse,
    };
    s.position = match parsed.position {
        PositionValue::Static | PositionValue::Sticky => Position::Relative,
        PositionValue::Relative => Position::Relative,
        PositionValue::Absolute | PositionValue::Fixed => Position::Absolute,
    };
    let dim = |d: Option<DimensionSpec>| match d {
        Some(DimensionSpec::Length(n)) => Dimension::Length(n),
        Some(DimensionSpec::Percent(p)) => Dimension::Percent(p),
        None => Dimension::Auto,
    };
    s.size = Size { width: dim(parsed.width), height: dim(parsed.height) };
    let lp = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentage::Length(n),
        LengthSpec::Percent(p) => LengthPercentage::Percent(p),
    };
    let lpa = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentageAuto::Length(n),
        LengthSpec::Percent(p) => LengthPercentageAuto::Percent(p),
    };
    let [pt, pr, pb, pl] = parsed.padding;
    s.padding = Rect { top: lp(pt), right: lp(pr), bottom: lp(pb), left: lp(pl) };
    let [mt, mr, mb, ml] = parsed.margin;
    s.margin = Rect { top: lpa(mt), right: lpa(mr), bottom: lpa(mb), left: lpa(ml) };
    if let Some(g) = parsed.gap {
        s.gap = Size { width: lp(g), height: lp(g) };
    }
    if parsed.overflow_hidden {
        s.overflow = taffy::geometry::Point { x: Overflow::Hidden, y: Overflow::Hidden };
    }
    s
}
