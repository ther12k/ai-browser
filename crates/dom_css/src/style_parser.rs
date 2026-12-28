//! CSS ownership lives in `dom_css` (PR #71): inline-style and
//! `<style>` stylesheet parsing, the cascade, and resolved
//! style values. `layout` re-exports this module and keeps
//! only the taffy adapter (`layout::style_parser::to_taffy_style`).
//!
//! Stylesheet and inline-style parsing via Servo `cssparser`
//! (PR #72): tokenization, qualified rules, at-rules, and
//! declaration lists are spec-compliant CSS Syntax L3 with
//! error recovery; declaration *values* stay raw strings that
//! the existing `parse_length`/`parse_color`/... validators
//! interpret, so value behaviour did not change in the swap.
//! The cascade itself stays ours (no Stylo).
//!
//! Parses the subset of CSS needed to drive both taffy geometry and
//! `ComputedVisualStyle`: display (with UA per-tag defaults) /
//! flexbox longhands + shorthands / box model (box-sizing, border
//! widths) / width / height / min-max both axes / padding / margin
//! (signed) / gap axes / position / inset / z-index / isolation,
//! plus opacity / visibility (inherited) / font-size / color /
//! background-color / overflow /
//! aria-hidden. Anything unrecognised is a diagnostic, never
//! silently approximated, and never fails the whole document.
//!
//! `overflow` is per-axis (`overflow: [x, y]` on the layout box, PR5),
//! **not** `ComputedVisualStyle::clipped_to_zero`: an overflow-hidden
//! container is still genuinely readable, it just clips its descendants.
//! `clipped_to_zero` stays false; zero-area boxes are already dropped by
//! the bounds check in `check_visual_honesty`.

use std::collections::HashMap;

pub use crate::selector::CssSelector;

use crate::diagnostics::{CssDiagnostics, DiagKind};
use ipc_proto::types::DomEpoch;

/// Hostile-input caps (PR #72, ADR-0064). A sheet past the
/// per-sheet cap is rejected whole (parsing a prefix could
/// silently change the cascade); past the aggregate cap,
/// further sheets are rejected. Rule/declaration caps stop
/// emission and record `Truncated` instead of allocating
/// without bound.
pub const MAX_STYLESHEET_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_STYLESHEETS_AGGREGATE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CSS_RULES: usize = 10_000;
pub const MAX_DECLARATIONS_PER_RULE: usize = 512;
/// Maximum `@media` nesting depth; deeper blocks are skipped
/// whole with a `Truncated` diagnostic (no stack overflow).
pub const MAX_MEDIA_DEPTH: usize = 8;
/// Maximum nesting depth when reconstructing a declaration
/// value from tokens (`f(g(h(...)))`, parenthesised blocks).
/// Past it the declaration is rejected cleanly (Dot PR #72
/// re-review P2) instead of recursing without bound on
/// hostile CSS; sibling declarations still apply.
pub const MAX_VALUE_NESTING_DEPTH: usize = 32;

/// An RGBA color as parsed from CSS (`color` /
/// `background-color`). Owned by `dom_css` since PR #71;
/// `layout::taint_filter` re-exports it, so the taint
/// filter's `ComputedVisualStyle` keeps the same type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LengthSpec {
    Px(f32),
    /// Fraction in [0.0, 1.0], e.g. `50%` -> `Percent(0.5)`.
    Percent(f32),
    /// `auto` (margins only; horizontal auto margins centre
    /// a block with a definite width).
    Auto,
    /// `em`, resolved against font size in `resolve_style`
    /// (own font size, or the parent's for `font-size` itself).
    Em(f32),
    /// `rem`, resolved against the 16px root default.
    Rem(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DimensionSpec {
    Length(f32),
    Percent(f32),
    Em(f32),
    Rem(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayValue {
    None,
    Block,
    Inline,
    InlineBlock,
    Flex,
    InlineFlex,
}

impl DisplayValue {
    /// Inline-level boxes participate in an inline formatting
    /// context (grouped into anonymous line containers by
    /// `layout`); block-level boxes stack vertically.
    pub fn is_inline_level(self) -> bool {
        matches!(
            self,
            DisplayValue::Inline | DisplayValue::InlineBlock | DisplayValue::InlineFlex
        )
    }
}

/// CSS `box-sizing`; the initial value is `content-box`
/// (taffy's own default is border-box, so `layout` always
/// sets it explicitly — PR2 / ADR-0066).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxSizingValue {
    ContentBox,
    BorderBox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexWrapValue {
    NoWrap,
    Wrap,
    WrapReverse,
}

/// Alignment keyword shared by `justify-content`,
/// `align-items`, `align-self`, and `align-content`. Which
/// keywords are valid depends on the property (enforced in
/// `parse_align`); `normal`/`auto` map to `None` in
/// `ParsedStyle`, never to a variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignValue {
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexBasisValue {
    Auto,
    Content,
    Dimension(DimensionSpec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexDirectionValue {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

/// CSS `visibility`. Inherited, but an explicit `visible`
/// on a descendant overrides a `hidden` ancestor (real CSS
/// semantics). `collapse` behaves as `hidden` outside table
/// internals, which we do not lay out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibilityValue {
    Visible,
    Hidden,
    Collapse,
}

/// CSS `pointer-events` for HTML boxes (PR4). Inherited,
/// but an explicit `auto` on a descendant re-enables hit
/// testing under a `none` ancestor (real CSS semantics).
/// SVG-only values (`visiblePainted`, ...) are invalid
/// here: we lay out no SVG geometry to hit-test against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEventsValue {
    Auto,
    None,
}

/// CSS `overflow` for one axis (PR5). `Hidden`/`Clip` clip
/// descendants to the padding box without a scroll mechanism
/// the agent can drive; `Scroll`/`Auto` clip and form a
/// scroll container whose offset the renderer owns. The
/// computed-value adjustment (a `visible` axis beside a
/// non-`visible`/`clip` axis becomes `auto`, a `clip` axis
/// becomes `hidden`) runs in `resolve_style`, so consumers
/// always see the effective pair, never the authored mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowValue {
    Visible,
    Hidden,
    Clip,
    Scroll,
    Auto,
}

impl OverflowValue {
    /// Descendants are clipped to the padding box on this axis.
    pub fn clips(self) -> bool {
        !matches!(self, OverflowValue::Visible)
    }

    /// This axis forms a scroll container (`ScrollContainer`
    /// action / human wheel can move its offset).
    pub fn is_scrollable(self) -> bool {
        matches!(self, OverflowValue::Scroll | OverflowValue::Auto)
    }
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
    pub max_width: Option<DimensionSpec>,
    pub min_width: Option<DimensionSpec>,
    pub min_height: Option<DimensionSpec>,
    pub max_height: Option<DimensionSpec>,
    pub box_sizing: BoxSizingValue,
    pub padding: Spacing,
    pub margin: Spacing,
    /// Authored border widths `[top, right, bottom, left]`
    /// (initial `medium`). The width only takes effect on
    /// sides whose border style is enabled; see
    /// [`ParsedStyle::effective_border_width`].
    pub border_width: Spacing,
    /// Per-side border-style state: `true` when the winning
    /// `border-style`/`border` declaration set a style other
    /// than `none`/`hidden`. The initial style is `none`, so
    /// `border-width` alone paints and lays out as zero
    /// (CSS Backgrounds §4.3). Kept through the cascade so a
    /// later width override cannot resurrect a `none` border.
    pub border_style_enabled: [bool; 4],
    pub border_color: Option<Rgba>,
    pub flex_wrap: FlexWrapValue,
    /// `None` = `normal` (taffy default for the context).
    pub justify_content: Option<AlignValue>,
    pub align_items: Option<AlignValue>,
    /// `None` = `auto` (inherit the container's align-items).
    pub align_self: Option<AlignValue>,
    pub align_content: Option<AlignValue>,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: FlexBasisValue,
    pub row_gap: Option<LengthSpec>,
    pub column_gap: Option<LengthSpec>,
    pub position: PositionValue,
    /// Inset offsets `[top, right, bottom, left]`;
    /// `None` = `auto` (the CSS initial value). Signed
    /// lengths and percentages are valid; percentages stay
    /// unresolved here and resolve against the containing
    /// block in layout (PR3).
    pub inset: [Option<LengthSpec>; 4],
    pub z_index: Option<i32>,
    /// `isolation: isolate` forces a stacking context.
    pub isolation_isolate: bool,
    pub opacity: Option<f32>,
    /// Authored `visibility`; `None` = not declared, so
    /// `resolve_style` inherits the parent's value. Keeping
    /// "not declared" distinct from `visible` is what lets
    /// an explicit `visible` child override a `hidden`
    /// parent while undeclared descendants (including text
    /// nodes) stay hidden.
    pub visibility: Option<VisibilityValue>,
    /// Authored `pointer-events`; `None` = not declared, so
    /// `resolve_style` inherits the parent's value. Keeping
    /// "not declared" distinct from `auto` is what lets an
    /// explicit `auto` child block again under a `none`
    /// parent while undeclared descendants stay transparent
    /// to hit-testing.
    pub pointer_events: Option<PointerEventsValue>,
    pub font_size_px: Option<f32>,
    /// Relative `font-size` (`em`/`rem`/`%`), resolved against
    /// the parent/root in `resolve_style`.
    pub font_size_spec: Option<LengthSpec>,
    /// `border-radius` (single value); consumed by paint.
    pub border_radius: Option<LengthSpec>,
    pub color: Option<Rgba>,
    pub background_color: Option<Rgba>,
    /// `background_color` came from the UA form-control
    /// seed, not an author declaration: paint defaults
    /// that outrank the seed (readonly fill) still apply,
    /// while any author background wins over both.
    pub background_from_ua_seed: bool,
    /// Computed `overflow` per axis `[x, y]` (PR5);
    /// authored values pass through the computed-value
    /// adjustment in `resolve_style`.
    pub overflow: [OverflowValue; 2],
    pub aria_hidden: bool,
    /// Inherited text properties (PR #73 paint): `None` means
    /// inherit from the parent in `resolve_style`.
    pub text_align: Option<TextAlignValue>,
    pub font_weight_bold: Option<bool>,
    pub text_underline: Option<bool>,
    /// line-height multiplier (unitless or %/px resolved
    /// against font-size at paint time via ratio store).
    pub line_height: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlignValue {
    Left,
    Center,
    Right,
}

impl Default for ParsedStyle {
    fn default() -> Self {
        Self {
            display: DisplayValue::Block,
            flex_direction: FlexDirectionValue::Row,
            width: None,
            height: None,
            max_width: None,
            min_width: None,
            min_height: None,
            max_height: None,
            box_sizing: BoxSizingValue::ContentBox,
            padding: [LengthSpec::Px(0.0); 4],
            margin: [LengthSpec::Px(0.0); 4],
            border_width: [LengthSpec::Px(3.0); 4],
            border_style_enabled: [false; 4],
            border_color: None,
            flex_wrap: FlexWrapValue::NoWrap,
            justify_content: None,
            align_items: None,
            align_self: None,
            align_content: None,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: FlexBasisValue::Auto,
            row_gap: None,
            column_gap: None,
            position: PositionValue::Static,
            inset: [None; 4],
            z_index: None,
            isolation_isolate: false,
            opacity: None,
            visibility: None,
            pointer_events: None,
            font_size_px: None,
            font_size_spec: None,
            border_radius: None,
            color: None,
            background_color: None,
            background_from_ua_seed: false,
            overflow: [OverflowValue::Visible; 2],
            aria_hidden: false,
            text_align: None,
            font_weight_bold: None,
            text_underline: None,
            line_height: None,
        }
    }
}

impl ParsedStyle {
    /// Border widths that actually lay out and paint: the
    /// authored width on style-enabled sides, zero where the
    /// border style is `none`/`hidden` (including the
    /// initial state, so `border-width` alone is inert).
    pub fn effective_border_width(&self) -> Spacing {
        let mut effective = self.border_width;
        for (width, enabled) in effective.iter_mut().zip(self.border_style_enabled) {
            if !enabled {
                *width = LengthSpec::Px(0.0);
            }
        }
        effective
    }
}

/// A parsed style with inherited properties resolved against its ancestors.
#[derive(Debug, Clone)]
pub struct ResolvedStyle {
    pub parsed: ParsedStyle,
    /// Effective visibility after inheritance: authored
    /// `hidden`/`collapse`, or inherited from the parent
    /// when undeclared; an authored `visible` wins over a
    /// hidden parent. This (not the authored value) is
    /// what the taint filter and paint consume.
    pub visibility_hidden: bool,
    /// Effective `pointer-events: none` after inheritance:
    /// authored `none`, or inherited from the parent when
    /// undeclared; an authored `auto` wins over a `none`
    /// parent. Hit-testing (PR4) consumes this, never the
    /// authored value alone.
    pub pointer_events_none: bool,
    /// Product of this node's opacity and every ancestor's opacity.
    pub effective_opacity: f32,
    /// This node's background if opaque, else the nearest opaque ancestor's,
    /// else white.
    pub effective_bg_color: Rgba,
    pub font_size_px: f32,
    pub text_color: Rgba,
}

pub const DEFAULT_TEXT_COLOR: Rgba = Rgba {
    r: 20,
    g: 20,
    b: 20,
    a: 1.0,
};
pub const DEFAULT_BG_COLOR: Rgba = Rgba {
    r: 255,
    g: 255,
    b: 255,
    a: 1.0,
};
pub const DEFAULT_FONT_SIZE_PX: f32 = 16.0;

fn apply_spacing_side(spacing: &mut Spacing, side: usize, value: &str, allow_auto: bool) {
    let parsed = if allow_auto && value == "auto" {
        Some(LengthSpec::Auto)
    } else {
        parse_length(value)
    };
    if let Some(len) = parsed {
        spacing[side] = len;
    }
}

/// Margin side: `auto` or a signed length (negative margins
/// are valid CSS; padding/width/border reject negatives).
fn apply_margin_side(spacing: &mut Spacing, side: usize, value: &str) {
    let parsed = if value == "auto" {
        Some(LengthSpec::Auto)
    } else {
        parse_length_signed(value)
    };
    if let Some(len) = parsed {
        spacing[side] = len;
    }
}

fn apply_border_side(spacing: &mut Spacing, side: usize, value: &str) {
    if let Some(len) = parse_border_width_token(value) {
        spacing[side] = len;
    }
}

fn apply_border_shorthand_side(style: &mut ParsedStyle, side: usize, value: &str) {
    if let Some((width, enabled, color)) = parse_border_shorthand(value) {
        style.border_width[side] = width;
        style.border_style_enabled[side] = enabled;
        if color.is_some() {
            style.border_color = color;
        }
    }
}

fn font_size_keyword_px(value: &str) -> Option<f32> {
    Some(match value {
        "xx-small" => 9.0,
        "x-small" => 10.0,
        "small" => 13.0,
        "medium" => 16.0,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" => 32.0,
        _ => return None,
    })
}

/// Parse an `opacity` <alpha-value>: a number (`0.5`) or a
/// percentage (`50%`, issue #75), clamped to `0.0..=1.0`.
/// Non-finite spellings Rust's float parser accepts (`NaN`,
/// `inf`) are not valid CSS and are rejected, so a NaN can
/// never reach `effective_opacity` and slip past the
/// low-opacity taint check. Shared by validation
/// (`declaration_status`) and application so the two cannot
/// drift apart again.
fn parse_opacity(value: &str) -> Option<f32> {
    let parsed = match value.strip_suffix('%') {
        Some(number) => number.parse::<f32>().ok()? / 100.0,
        None => value.parse::<f32>().ok()?,
    };
    parsed.is_finite().then(|| parsed.clamp(0.0, 1.0))
}

/// Which alignment keywords a property accepts. `space-*`
/// distribution is only valid for content distribution
/// (`justify-content`/`align-content`); `baseline` only for
/// item alignment (`align-items`/`align-self`, plus
/// `align-content` per Box Alignment).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AlignKind {
    JustifyContent,
    AlignItems,
    AlignSelf,
    AlignContent,
}

/// Parse an alignment value. Outer `None` = invalid for this
/// property (cascade winner survives); inner `None` =
/// `normal`/`auto`, a valid reset to the initial value.
fn parse_align(kind: AlignKind, value: &str) -> Option<Option<AlignValue>> {
    let parsed = match value {
        "normal" => return Some(None),
        "auto" if kind == AlignKind::AlignSelf => return Some(None),
        "stretch" => AlignValue::Stretch,
        "flex-start" => AlignValue::FlexStart,
        "flex-end" => AlignValue::FlexEnd,
        "start" | "self-start" => AlignValue::Start,
        "end" | "self-end" => AlignValue::End,
        "center" => AlignValue::Center,
        "baseline"
            if matches!(
                kind,
                AlignKind::AlignItems | AlignKind::AlignSelf | AlignKind::AlignContent
            ) =>
        {
            AlignValue::Baseline
        }
        "space-between" if matches!(kind, AlignKind::JustifyContent | AlignKind::AlignContent) => {
            AlignValue::SpaceBetween
        }
        "space-around" if matches!(kind, AlignKind::JustifyContent | AlignKind::AlignContent) => {
            AlignValue::SpaceAround
        }
        "space-evenly" if matches!(kind, AlignKind::JustifyContent | AlignKind::AlignContent) => {
            AlignValue::SpaceEvenly
        }
        _ => return None,
    };
    Some(Some(parsed))
}

/// A non-negative finite CSS number (`flex-grow`/`flex-shrink`).
fn parse_flex_factor(value: &str) -> Option<f32> {
    let n: f32 = value.parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

fn parse_flex_basis(value: &str) -> Option<FlexBasisValue> {
    match value {
        "auto" => Some(FlexBasisValue::Auto),
        "content" => Some(FlexBasisValue::Content),
        _ => {
            // Reject non-finite dimensions at the flex
            // boundary (Dot P2, PR #174): the shared
            // length parser clamps `inf%` to a finite
            // winner and lets `infpx` through, so check
            // the numeric token before delegating.
            let numeric = value
                .strip_suffix('%')
                .or_else(|| value.strip_suffix("rem"))
                .or_else(|| value.strip_suffix("em"))
                .or_else(|| value.strip_suffix("px"))
                .unwrap_or(value);
            if !numeric.parse::<f32>().is_ok_and(|n| n.is_finite()) {
                return None;
            }
            parse_dimension(value).map(FlexBasisValue::Dimension)
        }
    }
}

/// `flex` shorthand, supported subset: `none | auto |
/// initial | [<grow> [<shrink>]] || <basis>` where basis
/// is auto/content/length/percentage (no calc/min/max).
/// A lone grow
/// factor implies `flex-basis: 0%` (CSS Flexbox §7.1.1).
fn parse_flex_shorthand(value: &str) -> Option<(f32, f32, FlexBasisValue)> {
    match value {
        "none" => return Some((0.0, 0.0, FlexBasisValue::Auto)),
        "auto" => return Some((1.0, 1.0, FlexBasisValue::Auto)),
        "initial" => return Some((0.0, 1.0, FlexBasisValue::Auto)),
        _ => {}
    }
    let parts: Vec<&str> = value.split_whitespace().collect();
    let zero_percent = FlexBasisValue::Dimension(DimensionSpec::Percent(0.0));
    match parts.as_slice() {
        [grow] => match parse_flex_factor(grow) {
            Some(g) => Some((g, 1.0, zero_percent)),
            // `flex: 100px` / `flex: content` = `1 1 <basis>`.
            None => parse_flex_basis(grow).map(|b| (1.0, 1.0, b)),
        },
        [first, second] => {
            if let Some(g) = parse_flex_factor(first) {
                if let Some(shrink) = parse_flex_factor(second) {
                    Some((g, shrink, zero_percent))
                } else {
                    parse_flex_basis(second).map(|b| (g, 1.0, b))
                }
            } else {
                // Basis-first: `flex: 120px 2` = grow 2, shrink 1.
                Some((parse_flex_factor(second)?, 1.0, parse_flex_basis(first)?))
            }
        }
        [first, second, third] => {
            if let Some(g) = parse_flex_factor(first) {
                Some((g, parse_flex_factor(second)?, parse_flex_basis(third)?))
            } else {
                // Basis-first: `flex: 120px 2 0` = grow 2, shrink 0.
                Some((
                    parse_flex_factor(second)?,
                    parse_flex_factor(third)?,
                    parse_flex_basis(first)?,
                ))
            }
        }
        _ => None,
    }
}

/// Border width token: `thin|medium|thick|<length>`.
/// Percentages are not valid border widths.
fn parse_border_width_token(value: &str) -> Option<LengthSpec> {
    match value {
        "thin" => Some(LengthSpec::Px(1.0)),
        "medium" => Some(LengthSpec::Px(3.0)),
        "thick" => Some(LengthSpec::Px(5.0)),
        _ => match parse_length(value) {
            Some(len @ (LengthSpec::Px(_) | LengthSpec::Em(_) | LengthSpec::Rem(_))) => Some(len),
            _ => None,
        },
    }
}

/// `border-width` 1–4 value shorthand (no `auto`, no `%`).
fn parse_border_widths(value: &str) -> Option<Spacing> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let vals: Option<Vec<LengthSpec>> = parts.iter().map(|p| parse_border_width_token(p)).collect();
    let vals = vals?;
    Some(match vals.len() {
        1 => [vals[0]; 4],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => return None,
    })
}

/// Split a shorthand value on whitespace, keeping
/// parenthesised groups (`rgb(255, 0, 0)`) as one token.
fn split_css_tokens(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (i, c) in value.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && depth == 0 => {
                if let Some(st) = start.take() {
                    out.push(&value[st..i]);
                }
                continue;
            }
            _ => {}
        }
        if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push(&value[st..]);
    }
    out
}

const BORDER_STYLES: &[&str] = &[
    "none", "hidden", "solid", "dashed", "dotted", "double", "groove", "ridge", "inset", "outset",
];

/// Whether a border-style keyword enables the border
/// (`none`/`hidden` keep the effective width at zero).
fn border_style_enabled(style: &str) -> bool {
    !matches!(style, "none" | "hidden")
}

/// `border-style` 1–4 value shorthand, expanded to per-side
/// enabled flags `[top, right, bottom, left]`.
fn parse_border_styles(value: &str) -> Option<[bool; 4]> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.is_empty() || parts.len() > 4 || !parts.iter().all(|p| BORDER_STYLES.contains(p)) {
        return None;
    }
    let vals: Vec<bool> = parts.iter().map(|p| border_style_enabled(p)).collect();
    Some(match vals.len() {
        1 => [vals[0]; 4],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        _ => [vals[0], vals[1], vals[2], vals[3]],
    })
}

/// `border` / `border-top` shorthand: width, style, and
/// color tokens in any order, each at most once. Omitted
/// components reset to their initial values (width `medium`,
/// style `none`, color `currentColor`). Returns the authored
/// `(width, style_enabled, color)`; the effective width is
/// zero unless the style is enabled. Non-solid styles paint
/// solid (ADR-0066).
fn parse_border_shorthand(value: &str) -> Option<(LengthSpec, bool, Option<Rgba>)> {
    let mut width: Option<LengthSpec> = None;
    let mut style: Option<&str> = None;
    let mut color: Option<Rgba> = None;
    let mut saw_color = false;
    for token in split_css_tokens(value) {
        if BORDER_STYLES.contains(&token) {
            if style.is_some() {
                return None;
            }
            style = Some(token);
        } else if let Some(w) = parse_border_width_token(token) {
            if width.is_some() {
                return None;
            }
            width = Some(w);
        } else if token == "currentcolor" {
            if saw_color {
                return None;
            }
            saw_color = true;
            color = None;
        } else {
            let c = parse_color(token)?;
            if saw_color {
                return None;
            }
            saw_color = true;
            color = Some(c);
        }
    }
    if width.is_none() && style.is_none() && !saw_color {
        return None;
    }
    let enabled = style.is_some_and(border_style_enabled);
    Some((width.unwrap_or(LengthSpec::Px(3.0)), enabled, color))
}

/// `gap: <row> [<column>]`; `normal` resets both axes.
fn parse_gap(value: &str) -> Option<(Option<LengthSpec>, Option<LengthSpec>)> {
    if value == "normal" {
        return Some((None, None));
    }
    let parts: Vec<&str> = value.split_whitespace().collect();
    match parts.as_slice() {
        [row] => parse_length(row).map(|r| (Some(r), Some(r))),
        [row, column] => Some((Some(parse_length(row)?), Some(parse_length(column)?))),
        _ => None,
    }
}

/// `flex-flow: <direction> || <wrap>` in any order; omitted
/// components reset to `row`/`nowrap`.
fn parse_flex_flow(value: &str) -> Option<(FlexDirectionValue, FlexWrapValue)> {
    let mut direction: Option<FlexDirectionValue> = None;
    let mut wrap: Option<FlexWrapValue> = None;
    for token in value.split_whitespace() {
        match token {
            "row" | "row-reverse" | "column" | "column-reverse" => {
                if direction.is_some() {
                    return None;
                }
                direction = Some(match token {
                    "row" => FlexDirectionValue::Row,
                    "row-reverse" => FlexDirectionValue::RowReverse,
                    "column" => FlexDirectionValue::Column,
                    _ => FlexDirectionValue::ColumnReverse,
                });
            }
            "nowrap" | "wrap" | "wrap-reverse" => {
                if wrap.is_some() {
                    return None;
                }
                wrap = Some(match token {
                    "nowrap" => FlexWrapValue::NoWrap,
                    "wrap" => FlexWrapValue::Wrap,
                    _ => FlexWrapValue::WrapReverse,
                });
            }
            _ => return None,
        }
    }
    if direction.is_none() && wrap.is_none() {
        return None;
    }
    Some((
        direction.unwrap_or(FlexDirectionValue::Row),
        wrap.unwrap_or(FlexWrapValue::NoWrap),
    ))
}

/// Apply one `property: value` CSS declaration to a `ParsedStyle`.
/// Shared by inline `style="..."` parsing and the stylesheet cascade, so
/// both paths interpret every property identically. Unknown properties
/// are ignored (defaults apply) rather than failing the whole document.
fn apply_declaration(style: &mut ParsedStyle, prop: &str, value: &str) {
    let prop = prop.trim().to_ascii_lowercase();
    let value = value.trim().to_ascii_lowercase();
    // An invalid value must never erase a valid
    // lower-priority declaration (Dot PR #72 P2): CSS drops
    // the invalid declaration, the cascade keeps the earlier
    // winner. Valid resets (`max-width: none`, `width: auto`)
    // are Supported and still apply below.
    if !matches!(
        declaration_status(&prop, &value),
        DeclarationStatus::Supported
    ) {
        // Invalid values keep the cascade winner; unsupported
        // properties (e.g. `display: grid`) are diagnostics,
        // never silently approximated as something else.
        return;
    }
    match prop.as_str() {
        "display" => {
            style.display = match value.as_str() {
                "none" => DisplayValue::None,
                "inline" => DisplayValue::Inline,
                "inline-block" => DisplayValue::InlineBlock,
                "flex" => DisplayValue::Flex,
                "inline-flex" => DisplayValue::InlineFlex,
                _ => DisplayValue::Block,
            };
        }
        "box-sizing" => {
            style.box_sizing = match value.as_str() {
                "border-box" => BoxSizingValue::BorderBox,
                _ => BoxSizingValue::ContentBox,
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
        "max-width" => {
            style.max_width = if value == "none" {
                None
            } else {
                parse_dimension(&value)
            }
        }
        "min-width" => style.min_width = parse_dimension(&value),
        "min-height" => style.min_height = parse_dimension(&value),
        "max-height" => {
            style.max_height = if value == "none" {
                None
            } else {
                parse_dimension(&value)
            }
        }
        "padding" => {
            if let Some(sp) = parse_spacing(&value, false) {
                style.padding = sp;
            }
        }
        "margin" => {
            if let Some(sp) = parse_spacing_signed(&value) {
                style.margin = sp;
            }
        }
        "margin-top" => apply_margin_side(&mut style.margin, 0, &value),
        "margin-right" => apply_margin_side(&mut style.margin, 1, &value),
        "margin-bottom" => apply_margin_side(&mut style.margin, 2, &value),
        "margin-left" => apply_margin_side(&mut style.margin, 3, &value),
        "padding-top" => apply_spacing_side(&mut style.padding, 0, &value, false),
        "padding-right" => apply_spacing_side(&mut style.padding, 1, &value, false),
        "padding-bottom" => apply_spacing_side(&mut style.padding, 2, &value, false),
        "padding-left" => apply_spacing_side(&mut style.padding, 3, &value, false),
        "border-radius" => {
            // Single-value form only for now (first token).
            if let Some(first) = value.split_whitespace().next() {
                style.border_radius = parse_length(first);
            }
        }
        "gap" => {
            if let Some((row, column)) = parse_gap(&value) {
                style.row_gap = row;
                style.column_gap = column;
            }
        }
        "row-gap" => {
            style.row_gap = if value == "normal" {
                None
            } else {
                parse_length(&value)
            };
        }
        "column-gap" => {
            style.column_gap = if value == "normal" {
                None
            } else {
                parse_length(&value)
            };
        }
        "flex-wrap" => {
            style.flex_wrap = match value.as_str() {
                "wrap" => FlexWrapValue::Wrap,
                "wrap-reverse" => FlexWrapValue::WrapReverse,
                _ => FlexWrapValue::NoWrap,
            };
        }
        "flex-flow" => {
            if let Some((direction, wrap)) = parse_flex_flow(&value) {
                style.flex_direction = direction;
                style.flex_wrap = wrap;
            }
        }
        "justify-content" => {
            if let Some(v) = parse_align(AlignKind::JustifyContent, &value) {
                style.justify_content = v;
            }
        }
        "align-items" => {
            if let Some(v) = parse_align(AlignKind::AlignItems, &value) {
                style.align_items = v;
            }
        }
        "align-self" => {
            if let Some(v) = parse_align(AlignKind::AlignSelf, &value) {
                style.align_self = v;
            }
        }
        "align-content" => {
            if let Some(v) = parse_align(AlignKind::AlignContent, &value) {
                style.align_content = v;
            }
        }
        "flex-grow" => {
            if let Some(n) = parse_flex_factor(&value) {
                style.flex_grow = n;
            }
        }
        "flex-shrink" => {
            if let Some(n) = parse_flex_factor(&value) {
                style.flex_shrink = n;
            }
        }
        "flex-basis" => {
            if let Some(b) = parse_flex_basis(&value) {
                style.flex_basis = b;
            }
        }
        "flex" => {
            if let Some((grow, shrink, basis)) = parse_flex_shorthand(&value) {
                style.flex_grow = grow;
                style.flex_shrink = shrink;
                style.flex_basis = basis;
            }
        }
        "border-width" => {
            if let Some(sp) = parse_border_widths(&value) {
                style.border_width = sp;
            }
        }
        "border-top-width" => apply_border_side(&mut style.border_width, 0, &value),
        "border-right-width" => apply_border_side(&mut style.border_width, 1, &value),
        "border-bottom-width" => apply_border_side(&mut style.border_width, 2, &value),
        "border-left-width" => apply_border_side(&mut style.border_width, 3, &value),
        "border-color" => {
            // Single stored color: a 1-4 value list keeps the
            // first (top) color for every side (ADR-0066).
            if let Some(first) = split_css_tokens(&value).first() {
                style.border_color = parse_color(first);
            }
        }
        "border-top-color" | "border-right-color" | "border-bottom-color" | "border-left-color" => {
            style.border_color = parse_color(&value);
        }
        "border-style" => {
            if let Some(enabled) = parse_border_styles(&value) {
                style.border_style_enabled = enabled;
            }
        }
        "border-top-style" => style.border_style_enabled[0] = border_style_enabled(&value),
        "border-right-style" => style.border_style_enabled[1] = border_style_enabled(&value),
        "border-bottom-style" => style.border_style_enabled[2] = border_style_enabled(&value),
        "border-left-style" => style.border_style_enabled[3] = border_style_enabled(&value),
        "border" => {
            if let Some((width, enabled, color)) = parse_border_shorthand(&value) {
                style.border_width = [width; 4];
                style.border_style_enabled = [enabled; 4];
                style.border_color = color;
            }
        }
        "border-top" => apply_border_shorthand_side(style, 0, &value),
        "border-right" => apply_border_shorthand_side(style, 1, &value),
        "border-bottom" => apply_border_shorthand_side(style, 2, &value),
        "border-left" => apply_border_shorthand_side(style, 3, &value),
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
            // `auto` is the valid initial value: it resets an
            // earlier numeric winner (issue #73), like
            // `max-width: none` / `width: auto` above. Invalid
            // values never reach here (dropped by the
            // declaration_status guard), so the fallback holds.
            if value == "auto" {
                style.z_index = None;
            } else if let Ok(z) = value.parse::<i32>() {
                style.z_index = Some(z);
            }
        }
        "opacity" => {
            if let Some(o) = parse_opacity(&value) {
                style.opacity = Some(o);
            }
        }
        "top" => {
            if let Some(v) = parse_inset_value(&value) {
                style.inset[0] = v;
            }
        }
        "right" => {
            if let Some(v) = parse_inset_value(&value) {
                style.inset[1] = v;
            }
        }
        "bottom" => {
            if let Some(v) = parse_inset_value(&value) {
                style.inset[2] = v;
            }
        }
        "left" => {
            if let Some(v) = parse_inset_value(&value) {
                style.inset[3] = v;
            }
        }
        "inset" => {
            if let Some(inset) = parse_inset_shorthand(&value) {
                style.inset = inset;
            }
        }
        "isolation" => {
            style.isolation_isolate = value == "isolate";
        }
        "visibility" => {
            style.visibility = Some(match value.as_str() {
                "hidden" => VisibilityValue::Hidden,
                "collapse" => VisibilityValue::Collapse,
                _ => VisibilityValue::Visible,
            });
        }
        "pointer-events" => {
            style.pointer_events = Some(match value.as_str() {
                "none" => PointerEventsValue::None,
                _ => PointerEventsValue::Auto,
            });
        }
        "font-size" => {
            if let Some(spec) = parse_length(&value) {
                match spec {
                    LengthSpec::Px(px) => {
                        style.font_size_px = Some(px);
                        style.font_size_spec = None;
                    }
                    other => {
                        style.font_size_spec = Some(other);
                        style.font_size_px = None;
                    }
                }
            } else if let Some(px) = font_size_keyword_px(&value) {
                style.font_size_px = Some(px);
                style.font_size_spec = None;
            }
        }
        // Invalid colour declarations are dropped, keeping
        // the cascade winner so far (including the UA
        // form-control seed) instead of clobbering it with
        // `None` and falling back to inheritance.
        "color" => {
            if let Some(color) = parse_color(&value) {
                style.color = Some(color);
            }
        }
        "background-color" | "background" => {
            if let Some(color) = parse_color(&value) {
                style.background_color = Some(color);
                style.background_from_ua_seed = false;
            }
        }
        "text-align" => {
            style.text_align = match value.as_str() {
                "center" => Some(TextAlignValue::Center),
                "right" | "end" => Some(TextAlignValue::Right),
                "left" | "start" | "justify" => Some(TextAlignValue::Left),
                _ => style.text_align,
            };
        }
        "font-weight" => {
            style.font_weight_bold = match value.as_str() {
                "bold" | "bolder" => Some(true),
                "normal" | "lighter" => Some(false),
                _ => value
                    .parse::<u32>()
                    .ok()
                    .map(|w| w >= 600)
                    .or(style.font_weight_bold),
            };
        }
        "text-decoration" | "text-decoration-line" => {
            if value.contains("underline") {
                style.text_underline = Some(true);
            } else if value == "none" {
                style.text_underline = Some(false);
            }
        }
        "line-height" => {
            style.line_height = parse_line_height(&value).or(style.line_height);
        }
        // Single pinned capture font: font-family is a
        // recognized no-op (see FINDINGS), not an error.
        "font-family" => {}
        "overflow" => {
            // Invalid values keep the cascade winner, like
            // every other property here.
            if let Some(pair) = parse_overflow_shorthand(&value) {
                style.overflow = pair;
            }
        }
        "overflow-x" => {
            if let Some(v) = parse_overflow_value(&value) {
                style.overflow[0] = v;
            }
        }
        "overflow-y" => {
            if let Some(v) = parse_overflow_value(&value) {
                style.overflow[1] = v;
            }
        }
        _ => {}
    }
}

/// One `property: value` declaration, with `!important`
/// already split off the value by the cssparser declaration
/// parser. Values are raw token text (comments stripped,
/// escapes decoded by the tokenizer); `apply_declaration`
/// validates them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CssDeclaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

/// Parse a declaration list (`prop: value; ...`, the body of
/// a rule block or an inline `style="..."` attribute) through
/// cssparser, so inline styles and stylesheet rules share one
/// declaration parser. Invalid declarations are skipped
/// (CSS Syntax L3 error recovery); siblings still apply.
pub fn parse_declaration_list(raw: &str) -> Vec<CssDeclaration> {
    let mut diag = CssDiagnostics::default();
    parse_declaration_list_with_diagnostics(raw, &mut diag)
}

/// [`parse_declaration_list`] recording unsupported/invalid
/// declarations into bounded `diag` instead of dropping them
/// silently.
pub fn parse_declaration_list_with_diagnostics(
    raw: &str,
    diag: &mut CssDiagnostics,
) -> Vec<CssDeclaration> {
    let mut input = cssparser::Parser::new(raw);
    let mut out = Vec::new();
    let mut error_heads = Vec::new();
    {
        let mut parser = DeclarationListParser { diag: Some(diag) };
        for item in cssparser::RuleBodyParser::new(&mut input, &mut parser) {
            match item {
                Ok(decl) => out.push(decl),
                Err((_, slice, _)) => error_heads.push(declaration_head(slice)),
            }
        }
    }
    for head in error_heads {
        diag.record(DiagKind::InvalidDeclaration, &head);
    }
    out
}

/// The property-name head of a failed declaration slice, for
/// diagnostic keys: leading ident characters only, never raw
/// page content beyond that (the diagnostics buffer also
/// caps key length).
fn declaration_head(slice: &str) -> String {
    let head: String = slice
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if head.is_empty() {
        "declaration".to_string()
    } else {
        head.to_ascii_lowercase()
    }
}

/// Whether a declaration is understood, understood-but-invalid,
/// or not supported at all. Drives diagnostics only; the
/// cascade applies what it can either way.
enum DeclarationStatus {
    Supported,
    InvalidValue,
    Unsupported,
}

/// line-height: `normal` -> 1.25, unitless multiplier,
/// percentage, or px (stored as ratio of 16px root is wrong
/// for px; px values are converted by caller context-free
/// approximation: stored as px/16 multiplier is avoided by
/// returning px value tagged > 4 as absolute handled at
/// paint). Keep simple: unitless/%/normal only, px -> ratio
/// against 16px default font-size.
fn parse_line_height(value: &str) -> Option<f32> {
    let v = value.trim();
    if v == "normal" {
        return Some(1.25);
    }
    if let Some(pct) = v.strip_suffix('%') {
        let n: f32 = pct.parse().ok()?;
        return (n.is_finite() && n > 0.0).then_some(n / 100.0);
    }
    if let Some(px) = v.strip_suffix("px") {
        let n: f32 = px.parse().ok()?;
        return (n.is_finite() && n > 0.0).then_some(n / 16.0);
    }
    let n: f32 = v.parse().ok()?;
    (n.is_finite() && n > 0.0 && n <= 10.0).then_some(n)
}

fn declaration_status(property: &str, value: &str) -> DeclarationStatus {
    let value = value.trim().to_ascii_lowercase();
    // Known display types we do not lay out are Unsupported
    // (diagnostic), not Supported-but-approximated as block
    // and not InvalidValue (the value itself is fine CSS).
    if property == "display"
        && matches!(
            value.as_str(),
            "grid"
                | "inline-grid"
                | "contents"
                | "list-item"
                | "table"
                | "inline-table"
                | "table-row"
                | "table-cell"
                | "table-column"
                | "flow-root"
                | "run-in"
        )
    {
        return DeclarationStatus::Unsupported;
    }
    let valid = match property {
        "display" => matches!(
            value.as_str(),
            "none" | "block" | "flex" | "inline" | "inline-block" | "inline-flex"
        ),
        "box-sizing" => matches!(value.as_str(), "content-box" | "border-box"),
        "flex-direction" => matches!(
            value.as_str(),
            "row" | "row-reverse" | "column" | "column-reverse"
        ),
        "width" | "height" | "min-width" | "min-height" => {
            value == "auto" || parse_dimension(&value).is_some()
        }
        "max-width" | "max-height" => value == "none" || parse_dimension(&value).is_some(),
        "padding" => parse_spacing(&value, false).is_some(),
        "margin" => parse_spacing_signed(&value).is_some(),
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            value == "auto" || parse_length_signed(&value).is_some()
        }
        "border-width" => parse_border_widths(&value).is_some(),
        "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width" => {
            parse_border_width_token(&value).is_some()
        }
        "border-color" => {
            let parts: Vec<&str> = split_css_tokens(&value);
            (1..=4).contains(&parts.len()) && parts.iter().all(|p| parse_color(p).is_some())
        }
        "border-top-color" | "border-right-color" | "border-bottom-color" | "border-left-color" => {
            parse_color(&value).is_some()
        }
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
            parse_border_shorthand(&value).is_some()
        }
        "border-style" => parse_border_styles(&value).is_some(),
        "border-top-style" | "border-right-style" | "border-bottom-style" | "border-left-style" => {
            BORDER_STYLES.contains(&value.as_str())
        }
        "flex-wrap" => matches!(value.as_str(), "nowrap" | "wrap" | "wrap-reverse"),
        "flex-flow" => parse_flex_flow(&value).is_some(),
        "justify-content" => parse_align(AlignKind::JustifyContent, &value).is_some(),
        "align-items" => parse_align(AlignKind::AlignItems, &value).is_some(),
        "align-self" => parse_align(AlignKind::AlignSelf, &value).is_some(),
        "align-content" => parse_align(AlignKind::AlignContent, &value).is_some(),
        "flex-grow" | "flex-shrink" => parse_flex_factor(&value).is_some(),
        "flex-basis" => parse_flex_basis(&value).is_some(),
        "flex" => parse_flex_shorthand(&value).is_some(),
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
            parse_length(&value).is_some()
        }
        "border-radius" => value
            .split_whitespace()
            .next()
            .is_some_and(|first| parse_length(first).is_some()),
        "gap" => parse_gap(&value).is_some(),
        "row-gap" | "column-gap" => value == "normal" || parse_length(&value).is_some(),
        "position" => matches!(
            value.as_str(),
            "static" | "relative" | "absolute" | "fixed" | "sticky"
        ),
        "z-index" => value == "auto" || value.parse::<i32>().is_ok(),
        "opacity" => parse_opacity(&value).is_some(),
        "top" | "right" | "bottom" | "left" => parse_inset_value(&value).is_some(),
        "inset" => parse_inset_shorthand(&value).is_some(),
        "isolation" => matches!(value.as_str(), "isolate" | "auto"),
        "visibility" => matches!(value.as_str(), "visible" | "hidden" | "collapse"),
        "pointer-events" => matches!(value.as_str(), "auto" | "none"),
        "font-size" => {
            parse_length(&value).is_some()
                || matches!(
                    value.as_str(),
                    "xx-small"
                        | "x-small"
                        | "small"
                        | "medium"
                        | "large"
                        | "x-large"
                        | "xx-large"
                        | "smaller"
                        | "larger"
                )
        }
        "color" | "background-color" => parse_color(&value).is_some(),
        "background" => parse_color(&value).is_some(),
        "text-align" => matches!(
            value.as_str(),
            "left" | "right" | "center" | "justify" | "start" | "end"
        ),
        "font-weight" => {
            matches!(value.as_str(), "normal" | "bold" | "bolder" | "lighter")
                || value.parse::<u32>().is_ok()
        }
        "text-decoration" | "text-decoration-line" => {
            value == "none"
                || value
                    .split_whitespace()
                    .all(|t| matches!(t, "underline" | "overline" | "line-through"))
        }
        "line-height" => parse_line_height(&value).is_some(),
        "font-family" => !value.is_empty(),
        "overflow" => parse_overflow_shorthand(&value).is_some(),
        "overflow-x" | "overflow-y" => parse_overflow_value(&value).is_some(),
        _ => return DeclarationStatus::Unsupported,
    };
    if valid {
        DeclarationStatus::Supported
    } else {
        DeclarationStatus::InvalidValue
    }
}

fn apply_declarations(style: &mut ParsedStyle, decls: &[CssDeclaration]) {
    for decl in decls {
        apply_declaration(style, &decl.property, &decl.value);
    }
}

/// Parse the `style` attribute (plus `aria-hidden` / `hidden`-related attrs)
/// of one element into a `ParsedStyle`.
pub fn parse_style(attrs: &HashMap<String, String>) -> ParsedStyle {
    let mut style = ParsedStyle {
        aria_hidden: attrs
            .get("aria-hidden")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        ..ParsedStyle::default()
    };

    if let Some(raw) = attrs.get("style") {
        apply_declarations(&mut style, &parse_declaration_list(raw));
    }
    style
}

/// [`parse_style`] recording inline-style diagnostics. The
/// cascade path deliberately does not record per-element
/// inline diagnostics (it re-parses per element and would
/// flood the bounded buffer with duplicates).
pub fn parse_style_with_diagnostics(
    attrs: &HashMap<String, String>,
    diag: &mut CssDiagnostics,
) -> ParsedStyle {
    let mut style = ParsedStyle {
        aria_hidden: attrs
            .get("aria-hidden")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        ..ParsedStyle::default()
    };
    if let Some(raw) = attrs.get("style") {
        apply_declarations(
            &mut style,
            &parse_declaration_list_with_diagnostics(raw, diag),
        );
    }
    style
}

/// One stylesheet rule: a selector in the unified grammar
/// plus its declarations. Specificity is the CSS
/// lexicographic tuple `(ids, classes, tags)` (PR #72).
#[derive(Debug, Clone, PartialEq)]
pub struct CssRule {
    pub selector: CssSelector,
    pub specificity: (u32, u32, u32),
    pub order: usize,
    pub declarations: Vec<CssDeclaration>,
    /// Enclosing `@media` condition, if any; evaluated
    /// against the viewport width in `cascaded_style`.
    pub media: Option<MediaQuery>,
}

/// A parsed `@media` query list: comma-separated alternatives
/// (OR), each a conjunction (`and`) of width conditions.
/// Unknown media types/features make that alternative never
/// match (recorded as `UnsupportedMediaQuery`), never fatal.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaQuery {
    pub alternatives: Vec<MediaAlternative>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaAlternative {
    /// `(is_max, px)`: max-width / min-width conditions.
    pub conditions: Vec<(bool, f32)>,
    pub never: bool,
}

impl MediaQuery {
    pub fn matches(&self, viewport_width: f32) -> bool {
        self.alternatives.iter().any(|alt| {
            !alt.never
                && alt.conditions.iter().all(|(is_max, px)| {
                    if *is_max {
                        viewport_width <= *px
                    } else {
                        viewport_width >= *px
                    }
                })
        })
    }

    /// Conjunction of two queries (nested `@media`).
    fn and(&self, other: &MediaQuery) -> MediaQuery {
        let mut alternatives = Vec::new();
        for a in &self.alternatives {
            for b in &other.alternatives {
                let mut conditions = a.conditions.clone();
                conditions.extend_from_slice(&b.conditions);
                alternatives.push(MediaAlternative {
                    conditions,
                    never: a.never || b.never,
                });
            }
        }
        MediaQuery { alternatives }
    }
}

/// Split one `@media` alternative into its `and`-conjoined
/// terms. The keyword is ASCII case-insensitive (issue #74:
/// `AnD` must work like `and`/`AND`), must stand alone between
/// whitespace (so idents merely containing `and`, e.g.
/// `landscape`, never split), and only counts at paren depth
/// zero. A leading/trailing/doubled `and` is invalid grammar:
/// the alternative is returned unsplit so it stays an unknown
/// term that never matches, as before.
fn split_media_terms(alt_text: &str) -> Vec<&str> {
    let bytes = alt_text.as_bytes();
    let mut terms = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0
                && i + 3 <= bytes.len()
                && bytes[i..i + 3].eq_ignore_ascii_case(b"and")
                && i > 0
                && bytes[i - 1].is_ascii_whitespace()
                && i + 3 < bytes.len()
                && bytes[i + 3].is_ascii_whitespace() =>
            {
                terms.push(&alt_text[start..i]);
                start = i + 3;
                i += 3;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    terms.push(&alt_text[start..]);
    if terms.iter().any(|term| term.trim().is_empty()) {
        return vec![alt_text];
    }
    terms
}

/// Parse an `@media` prelude. Returns the query and the head
/// of the first unknown term, if any (for diagnostics).
fn parse_media_query(prelude: &str) -> (MediaQuery, Option<String>) {
    let mut unknown: Option<String> = None;
    let mut alternatives = Vec::new();
    for alt_text in prelude.split(',') {
        let mut conditions = Vec::new();
        let mut never = false;
        let terms = split_media_terms(alt_text);
        if alt_text.trim().is_empty() {
            never = true;
            unknown.get_or_insert_with(|| "media".to_string());
        }
        for term in terms {
            let term = term.trim().to_ascii_lowercase();
            if term.is_empty() {
                continue;
            }
            match term.as_str() {
                "screen" | "all" => {}
                "print" | "speech" => never = true,
                _ => {
                    let inner = term
                        .strip_prefix('(')
                        .and_then(|t| t.strip_suffix(')'))
                        .map(str::trim);
                    let parsed = inner.and_then(|inner| {
                        let (feature, raw) = inner.split_once(':')?;
                        let is_max = match feature.trim() {
                            "max-width" => true,
                            "min-width" => false,
                            _ => return None,
                        };
                        let px = match parse_length(raw.trim())? {
                            LengthSpec::Px(px) => px,
                            LengthSpec::Em(em) | LengthSpec::Rem(em) => em * DEFAULT_FONT_SIZE_PX,
                            _ => return None,
                        };
                        Some((is_max, px))
                    });
                    match parsed {
                        Some(cond) => conditions.push(cond),
                        None => {
                            never = true;
                            let head: String = term
                                .trim_matches(|c| c == '(' || c == ')')
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                                .collect();
                            unknown.get_or_insert(if head.is_empty() {
                                "media".to_string()
                            } else {
                                head
                            });
                        }
                    }
                }
            }
        }
        alternatives.push(MediaAlternative { conditions, never });
    }
    if alternatives.is_empty() {
        alternatives.push(MediaAlternative {
            conditions: Vec::new(),
            never: true,
        });
    }
    (MediaQuery { alternatives }, unknown)
}

/// A parsed `<style>` stylesheet (or several, concatenated in
/// document order). Only the unified selector grammar is
/// recognised; complex selectors (combinators, pseudo-classes,
/// attribute selectors) are skipped per-selector — valid
/// siblings in the same selector list still apply (a
/// deliberate deviation from CSS L3, which drops the whole
/// list; see ADR-0064). Unsupported at-rules are skipped
/// whole. Nothing here panics or fails the document.
#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

impl Stylesheet {
    /// Parse one `<style>` body into rules.
    pub fn parse(css: &str) -> Self {
        Self::parse_all(std::slice::from_ref(&css.to_string()))
    }

    /// Parse several `<style>` bodies in document order; later
    /// sheets get later `order` values, so their rules win
    /// specificity ties.
    pub fn parse_all(sheets: &[String]) -> Self {
        let mut diag = CssDiagnostics::default();
        Self::parse_all_with_diagnostics(sheets, DomEpoch(0), &mut diag)
    }

    /// [`Stylesheet::parse`] recording into bounded `diag`
    /// (reset first when `epoch` is a new `DomEpoch`).
    pub fn parse_with_diagnostics(css: &str, epoch: DomEpoch, diag: &mut CssDiagnostics) -> Self {
        Self::parse_all_with_diagnostics(std::slice::from_ref(&css.to_string()), epoch, diag)
    }

    /// [`Stylesheet::parse_all`] with bounded diagnostics and
    /// hostile-input caps: a sheet over
    /// [`MAX_STYLESHEET_BYTES`] is rejected whole, sheets past
    /// [`MAX_STYLESHEETS_AGGREGATE_BYTES`] in total are
    /// rejected, and rule emission stops at [`MAX_CSS_RULES`].
    /// Every rejection records `Truncated`; parsing itself
    /// never fails.
    pub fn parse_all_with_diagnostics(
        sheets: &[String],
        epoch: DomEpoch,
        diag: &mut CssDiagnostics,
    ) -> Self {
        diag.reset_for_epoch(epoch);
        let mut parser = SheetParser {
            order: 0,
            rules_emitted: 0,
            media_stack: Vec::new(),
            diag,
        };
        let mut rules = Vec::new();
        let mut aggregate = 0usize;
        for sheet in sheets {
            if sheet.len() > MAX_STYLESHEET_BYTES {
                parser.diag.record(DiagKind::Truncated, "stylesheet");
                continue;
            }
            aggregate = aggregate.saturating_add(sheet.len());
            if aggregate > MAX_STYLESHEETS_AGGREGATE_BYTES {
                parser
                    .diag
                    .record(DiagKind::Truncated, "stylesheets-aggregate");
                continue;
            }
            let mut input = cssparser::Parser::new(sheet);
            let mut error_heads = Vec::new();
            for item in cssparser::StyleSheetParser::new(&mut input, &mut parser) {
                match item {
                    Ok(mut parsed) => rules.append(&mut parsed),
                    Err((_, slice, _)) => {
                        error_heads.push(declaration_head(slice));
                    }
                }
            }
            for head in error_heads {
                parser.diag.record(DiagKind::InvalidSelector, &head);
            }
        }
        Self { rules }
    }
}

/// Parse a document's collected `<style>` bodies into one stylesheet.
pub fn parse_stylesheets(sheets: &[String]) -> Stylesheet {
    Stylesheet::parse_all(sheets)
}

/// [`parse_stylesheets`] with bounded per-epoch diagnostics.
pub fn parse_stylesheets_with_diagnostics(
    sheets: &[String],
    epoch: DomEpoch,
    diag: &mut CssDiagnostics,
) -> Stylesheet {
    Stylesheet::parse_all_with_diagnostics(sheets, epoch, diag)
}

/// Merge stylesheet rules with an element's inline
/// `style="..."` into one `ParsedStyle`. Precedence tiers,
/// lowest to highest: normal stylesheet declarations (by
/// specificity, then source order), normal inline, `!important`
/// stylesheet (by specificity, then source order), `!important`
/// inline. `tag` is the element's lowercase tag name;
/// `viewport_width` (CSS px) evaluates `@media` conditions —
/// an explicit parameter, never a global.
/// UA font size for form controls (ADR-0073): Chromium's
/// control font is ~13.33px, not the inherited page font.
/// Pinned as a constant so intrinsic control sizing
/// (`layout`) and paint agree deterministically; author
/// `font-size` of any specificity wins over this tier.
pub const UA_CONTROL_FONT_SIZE_PX: f32 = 13.333_334;

/// Narrow UA stylesheet tier for the form controls in
/// scope (ADR-0073, extending ADR-0066 explicitly): the
/// lowest cascade tier, below every author declaration.
/// `button`, text-like `input` (not hidden/checkbox/
/// radio — those keep their established geometry), and
/// `textarea` get Chromium-like padding, a 1px solid
/// border, `box-sizing: border-box` (real browsers size
/// form controls border-box), and the UA control font
/// size. Nothing else is in this tier: no UA margins, no
/// heading/body rules, and the `hidden` attribute still
/// wins over author display (taint safety, ADR-0066).
fn apply_ua_form_control_style(
    style: &mut ParsedStyle,
    tag: &str,
    attrs: &HashMap<String, String>,
) {
    let padding: Spacing = match tag {
        "button" => [
            LengthSpec::Px(1.0),
            LengthSpec::Px(6.0),
            LengthSpec::Px(1.0),
            LengthSpec::Px(6.0),
        ],
        "input" => {
            let input_type = attrs
                .get("type")
                .map(|t| t.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "text".to_string());
            if matches!(input_type.as_str(), "hidden" | "checkbox" | "radio") {
                return;
            }
            [
                LengthSpec::Px(1.0),
                LengthSpec::Px(2.0),
                LengthSpec::Px(1.0),
                LengthSpec::Px(2.0),
            ]
        }
        "textarea" => [LengthSpec::Px(2.0); 4],
        _ => return,
    };
    style.padding = padding;
    style.border_width = [LengthSpec::Px(1.0); 4];
    style.border_style_enabled = [true; 4];
    // Same grey the display list painted as the default
    // control outline before this tier existed, so an
    // unstyled control's border pixels do not change.
    style.border_color = Some(Rgba {
        r: 118,
        g: 118,
        b: 118,
        a: 1.0,
    });
    style.box_sizing = BoxSizingValue::BorderBox;
    style.font_size_px = Some(UA_CONTROL_FONT_SIZE_PX);
    // Chromium form controls do not inherit the page text
    // colour or sit on the page background: `button` gets
    // buttonface/buttontext, text fields a white field with
    // dark text. Seeding both here (author declarations
    // below still win) keeps the resolved text colour and
    // effective background equal to the pixels the display
    // list paints (CONTROL_FILL / INPUT_FILL), so the
    // visual-honesty contrast check judges the label
    // against its real fill. Without this, white body text
    // inherited into a button passed contrast against the
    // dark body background, then painted white-on-light
    // inside the button — an invisible label on a real
    // display (2026-12-25 laptop test).
    style.color = Some(DEFAULT_TEXT_COLOR);
    style.background_from_ua_seed = true;
    style.background_color = Some(if tag == "button" {
        Rgba {
            r: 240,
            g: 240,
            b: 240,
            a: 1.0,
        }
    } else if attrs.contains_key("readonly") {
        // The display list paints readonly text fields
        // READONLY_FILL (243,244,246), not white: seed the
        // same colour so contrast is judged against the
        // painted fill, not #ffffff (Neon #242).
        Rgba {
            r: 243,
            g: 244,
            b: 246,
            a: 1.0,
        }
    } else {
        Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 1.0,
        }
    });
    // Same corner radius the display list painted as the
    // default control outline before this tier existed.
    style.border_radius = Some(LengthSpec::Px(if tag == "button" { 4.0 } else { 2.0 }));
}

/// Minimal UA display defaults (PR2): only `display`, no
/// UA margins/font sizes (those would shift every golden
/// baseline; separate decision, ADR-0066). Author rules of
/// any specificity win over this tier. Form controls
/// additionally get the narrow UA tier in
/// `apply_ua_form_control_style` (ADR-0073).
pub fn ua_display_default(tag: &str) -> DisplayValue {
    match tag {
        "head" | "title" | "meta" | "link" | "style" | "script" | "base" | "noscript" => {
            DisplayValue::None
        }
        "a" | "span" | "em" | "strong" | "small" | "label" | "code" | "b" | "i" | "u" | "sub"
        | "sup" | "abbr" | "cite" | "q" | "time" | "mark" => DisplayValue::Inline,
        "button" | "input" | "select" | "textarea" | "img" | "video" | "canvas" => {
            DisplayValue::InlineBlock
        }
        _ => DisplayValue::Block,
    }
}

pub fn cascaded_style(
    tag: &str,
    attrs: &HashMap<String, String>,
    stylesheet: &Stylesheet,
    viewport_width: f32,
) -> ParsedStyle {
    let mut style = ParsedStyle {
        display: ua_display_default(tag),
        aria_hidden: attrs
            .get("aria-hidden")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        ..ParsedStyle::default()
    };
    // UA form-control tier (ADR-0073): seeded before the
    // author cascade below, so any author declaration —
    // stylesheet or inline, any specificity — wins.
    apply_ua_form_control_style(&mut style, tag, attrs);

    let classes: Vec<&str> = attrs
        .get("class")
        .map(|c| c.split_ascii_whitespace().collect())
        .unwrap_or_default();
    let id = attrs.get("id").map(|s| s.as_str());

    // Inline tiers use a dummy specificity and their position
    // in the attribute as order.
    type MatchedDecl<'a> = (u8, (u32, u32, u32), usize, &'a CssDeclaration);
    let mut matched: Vec<MatchedDecl<'_>> = Vec::new();
    for rule in &stylesheet.rules {
        if rule
            .media
            .as_ref()
            .is_some_and(|media| !media.matches(viewport_width))
        {
            continue;
        }
        if rule
            .selector
            .matches_element(tag, &classes, id, attrs.contains_key("href"))
        {
            for decl in &rule.declarations {
                let tier = if decl.important { 2 } else { 0 };
                matched.push((tier, rule.specificity, rule.order, decl));
            }
        }
    }
    let inline = attrs
        .get("style")
        .map(|raw| parse_declaration_list(raw))
        .unwrap_or_default();
    for (idx, decl) in inline.iter().enumerate() {
        let tier = if decl.important { 3 } else { 1 };
        matched.push((tier, (0, 0, 0), idx, decl));
    }
    matched.sort_by_key(|a| (a.0, a.1, a.2));
    for (_, _, _, decl) in matched {
        apply_declaration(&mut style, &decl.property, &decl.value);
    }
    style
}

// --- cssparser integration (PR #72) ---
//
// cssparser owns tokenization and rule/declaration structure;
// we own selectors, values, and the cascade. Declaration
// values are reconstructed from tokens (comments dropped,
// whitespace normalised to single spaces, function/block
// contents recursed into), which is what makes braces inside
// strings, comments inside declarations, and escapes behave
// per CSS Syntax L3 instead of per ad-hoc scanner.

/// Collect a declaration value from tokens until the
/// delimited parser is exhausted, splitting off a trailing
/// `!important`. `Err(())` for a bad string/url token or a
/// malformed `!` tail (the declaration is then skipped).
fn collect_value(input: &mut cssparser::Parser) -> Result<(String, bool), ()> {
    collect_value_depth(input, 0)
}

fn collect_value_depth(input: &mut cssparser::Parser, depth: usize) -> Result<(String, bool), ()> {
    if depth > MAX_VALUE_NESTING_DEPTH {
        return Err(());
    }
    let mut out = String::new();
    loop {
        let token = match input.next_including_whitespace_and_comments() {
            Ok(t) => t.clone(),
            Err(_) => return Ok((out.trim().to_string(), false)),
        };
        match token {
            cssparser::Token::WhiteSpace(_) | cssparser::Token::Comment(_) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            cssparser::Token::Delim('!') => {
                // Only `! important` may follow; anything else
                // invalidates the declaration.
                input.skip_whitespace();
                match input.next_including_whitespace_and_comments() {
                    Ok(cssparser::Token::Ident(name)) if name.eq_ignore_ascii_case("important") => {
                    }
                    _ => return Err(()),
                }
                input.skip_whitespace();
                if input.next_including_whitespace_and_comments().is_ok() {
                    return Err(());
                }
                return Ok((out.trim().to_string(), true));
            }
            cssparser::Token::Function(name) => {
                out.push_str(&name);
                out.push('(');
                let inner = input
                    .parse_nested_block(|inner| {
                        collect_value_depth(inner, depth + 1)
                            .map_err(|_| cssparser::ParseError::<()>::unexpected_token())
                    })
                    .map_err(|_| ())?;
                out.push_str(&inner.0);
                out.push(')');
            }
            cssparser::Token::ParenthesisBlock => {
                out.push('(');
                let inner = input
                    .parse_nested_block(|inner| {
                        collect_value_depth(inner, depth + 1)
                            .map_err(|_| cssparser::ParseError::<()>::unexpected_token())
                    })
                    .map_err(|_| ())?;
                out.push_str(&inner.0);
                out.push(')');
            }
            cssparser::Token::SquareBracketBlock => {
                out.push('[');
                let inner = input
                    .parse_nested_block(|inner| {
                        collect_value_depth(inner, depth + 1)
                            .map_err(|_| cssparser::ParseError::<()>::unexpected_token())
                    })
                    .map_err(|_| ())?;
                out.push_str(&inner.0);
                out.push(']');
            }
            cssparser::Token::CurlyBracketBlock => {
                out.push('{');
                let inner = input
                    .parse_nested_block(|inner| {
                        collect_value_depth(inner, depth + 1)
                            .map_err(|_| cssparser::ParseError::<()>::unexpected_token())
                    })
                    .map_err(|_| ())?;
                out.push_str(&inner.0);
                out.push('}');
            }
            cssparser::Token::BadString(_) | cssparser::Token::BadUrl(_) => {
                return Err(());
            }
            other => {
                use cssparser::ToCss;
                out.push_str(&other.to_css_string());
            }
        }
    }
}

/// Declaration-list parser shared by rule blocks and inline
/// styles. At-rules and nested qualified rules inside a
/// declaration list are rejected (default trait impls), which
/// is the error-recovery behaviour we want.
struct DeclarationListParser<'d> {
    diag: Option<&'d mut CssDiagnostics>,
}

impl<'i> cssparser::DeclarationParser<'i> for DeclarationListParser<'_> {
    type Declaration = CssDeclaration;
    type Error = ();

    fn parse_value(
        &mut self,
        name: cssparser::CowRcStr<'i>,
        input: &mut cssparser::Parser<'i>,
        _start: &cssparser::ParserState,
    ) -> Result<CssDeclaration, cssparser::ParseError<()>> {
        let (value, important) =
            collect_value(input).map_err(|_| cssparser::ParseError::unexpected_token())?;
        if value.is_empty() {
            return Err(cssparser::ParseError::unexpected_token());
        }
        let property = name.to_ascii_lowercase();
        if let Some(diag) = self.diag.as_deref_mut() {
            match declaration_status(&property, &value) {
                DeclarationStatus::Supported => {}
                DeclarationStatus::InvalidValue => {
                    diag.record(DiagKind::InvalidDeclaration, &property);
                }
                DeclarationStatus::Unsupported => {
                    diag.record(DiagKind::UnsupportedProperty, &property);
                }
            }
        }
        Ok(CssDeclaration {
            property,
            value,
            important,
        })
    }
}

impl<'i> cssparser::AtRuleParser<'i> for DeclarationListParser<'_> {
    type Prelude = ();
    type AtRule = CssDeclaration;
    type Error = ();
}

impl<'i> cssparser::QualifiedRuleParser<'i> for DeclarationListParser<'_> {
    type Prelude = ();
    type QualifiedRule = CssDeclaration;
    type Error = ();
}

impl<'i> cssparser::RuleBodyItemParser<'i, CssDeclaration, ()> for DeclarationListParser<'_> {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

/// One selector-list item from a rule prelude: either a parsed
/// selector or the invalid head text (for diagnostics).
enum SelectorItem {
    Valid(CssSelector),
    Invalid(String),
}

/// Build one selector from its prelude tokens. Interior
/// whitespace means a combinator, which the unified grammar
/// does not support yet; comments are ignored. Ident token
/// values arrive escape-decoded from the tokenizer, so
/// `.a\:b` and `.\63 afe` match the literal class names.
fn selector_from_tokens(tokens: &[cssparser::Token]) -> SelectorItem {
    let head = tokens
        .iter()
        .find_map(|t| match t {
            cssparser::Token::Ident(name) => Some(name.to_string()),
            cssparser::Token::IDHash(name) | cssparser::Token::Hash(name) => {
                Some(format!("#{name}"))
            }
            cssparser::Token::Delim('.') => Some(".".to_string()),
            _ => None,
        })
        .unwrap_or_default();
    let invalid = || SelectorItem::Invalid(head.clone());
    // Trim leading/trailing whitespace; interior whitespace is
    // a combinator (unsupported).
    let mut toks: Vec<&cssparser::Token> = tokens
        .iter()
        .filter(|t| !matches!(t, cssparser::Token::Comment(_)))
        .collect();
    while matches!(toks.first(), Some(cssparser::Token::WhiteSpace(_))) {
        toks.remove(0);
    }
    while matches!(toks.last(), Some(cssparser::Token::WhiteSpace(_))) {
        toks.pop();
    }
    if toks
        .iter()
        .any(|t| matches!(t, cssparser::Token::WhiteSpace(_)))
    {
        return invalid();
    }
    let mut i = 0usize;
    let mut tag: Option<String> = None;
    let mut classes: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut link = false;
    let mut visited = false;
    if let Some(cssparser::Token::Ident(name)) = toks.first() {
        tag = Some(name.to_ascii_lowercase());
        i = 1;
    }
    while i < toks.len() {
        match toks[i] {
            cssparser::Token::Delim('.') => match toks.get(i + 1) {
                Some(cssparser::Token::Ident(name)) => {
                    classes.push(name.to_string());
                    i += 2;
                }
                _ => return invalid(),
            },
            cssparser::Token::IDHash(name) | cssparser::Token::Hash(name) => {
                ids.push(name.to_string());
                i += 1;
            }
            cssparser::Token::Colon => match toks.get(i + 1) {
                Some(cssparser::Token::Ident(name)) if name.eq_ignore_ascii_case("link") => {
                    link = true;
                    i += 2;
                }
                Some(cssparser::Token::Ident(name)) if name.eq_ignore_ascii_case("visited") => {
                    visited = true;
                    i += 2;
                }
                _ => return invalid(),
            },
            _ => return invalid(),
        }
    }
    match CssSelector::from_parts(tag, classes, ids, link, visited) {
        Some(sel) => SelectorItem::Valid(sel),
        None => invalid(),
    }
}

/// Collect a qualified-rule prelude (selector list) as token
/// groups split on top-level commas. Function/block tokens in
/// the prelude (e.g. `:not(...)`) have their contents skipped
/// by the tokenizer; the selector then fails to parse and is
/// reported invalid, siblings unaffected.
fn collect_selector_list(input: &mut cssparser::Parser) -> Vec<SelectorItem> {
    let mut groups: Vec<Vec<cssparser::Token>> = vec![Vec::new()];
    loop {
        match input.next_including_whitespace_and_comments() {
            Ok(cssparser::Token::Comma) => groups.push(Vec::new()),
            Ok(token) => groups
                .last_mut()
                .expect("at least one group")
                .push(token.clone()),
            Err(_) => break,
        }
    }
    groups.iter().map(|g| selector_from_tokens(g)).collect()
}

/// Collect an at-rule prelude as normalised text (for
/// `@media` query parsing and diagnostic keys).
fn collect_prelude_text(input: &mut cssparser::Parser) -> String {
    collect_value(input)
        .map(|(text, _)| text)
        .unwrap_or_default()
}

enum AtPrelude {
    /// `@charset`: silently ignored (the net layer owns
    /// charset handling).
    Charset,
    /// `@media <query>`: inner rules carry the condition.
    Media(String),
    /// Any other at-rule: skipped whole.
    Unsupported(String),
}

/// Stylesheet rule parser: qualified rules become `CssRule`s
/// (one per valid selector in the list); `@media` blocks
/// recurse with the condition attached; other at-rules are
/// skipped whole and recorded.
struct SheetParser<'d> {
    order: usize,
    rules_emitted: usize,
    media_stack: Vec<MediaQuery>,
    diag: &'d mut CssDiagnostics,
}

impl<'i> cssparser::QualifiedRuleParser<'i> for SheetParser<'_> {
    type Prelude = Vec<SelectorItem>;
    type QualifiedRule = Vec<CssRule>;
    type Error = ();

    fn parse_prelude(
        &mut self,
        input: &mut cssparser::Parser<'i>,
    ) -> Result<Vec<SelectorItem>, cssparser::ParseError<()>> {
        Ok(collect_selector_list(input))
    }

    fn parse_block(
        &mut self,
        prelude: Vec<SelectorItem>,
        _start: &cssparser::ParserState,
        input: &mut cssparser::Parser<'i>,
    ) -> Result<Vec<CssRule>, cssparser::ParseError<()>> {
        let mut declarations = Vec::new();
        let mut error_heads = Vec::new();
        let mut declarations_truncated = 0u32;
        {
            let mut decl_parser = DeclarationListParser {
                diag: Some(&mut *self.diag),
            };
            for item in cssparser::RuleBodyParser::new(input, &mut decl_parser) {
                match item {
                    Ok(decl) => {
                        if declarations.len() >= MAX_DECLARATIONS_PER_RULE {
                            declarations_truncated += 1;
                        } else {
                            declarations.push(decl);
                        }
                    }
                    Err((_, slice, _)) => {
                        error_heads.push(declaration_head(slice));
                    }
                }
            }
        }
        for head in error_heads {
            self.diag.record(DiagKind::InvalidDeclaration, &head);
        }
        for _ in 0..declarations_truncated {
            self.diag.record(DiagKind::Truncated, "declarations");
        }
        let mut rules = Vec::new();
        for item in prelude {
            // Invalid selectors are skipped and recorded; valid
            // siblings in the list still apply.
            if let SelectorItem::Invalid(head) = &item {
                self.diag.record(DiagKind::InvalidSelector, head);
                continue;
            }
            if let SelectorItem::Valid(selector) = item {
                if self.rules_emitted >= MAX_CSS_RULES {
                    self.diag.record(DiagKind::Truncated, "rules");
                    continue;
                }
                self.rules_emitted += 1;
                let specificity = selector.specificity();
                let media = self
                    .media_stack
                    .iter()
                    .fold(None::<MediaQuery>, |acc, query| {
                        Some(match acc {
                            None => query.clone(),
                            Some(prev) => prev.and(query),
                        })
                    });
                rules.push(CssRule {
                    selector,
                    specificity,
                    order: self.order,
                    declarations: declarations.clone(),
                    media,
                });
                self.order += 1;
            }
        }
        Ok(rules)
    }
}

impl<'i> cssparser::AtRuleParser<'i> for SheetParser<'_> {
    type Prelude = AtPrelude;
    type AtRule = Vec<CssRule>;
    type Error = ();

    fn parse_prelude(
        &mut self,
        name: cssparser::CowRcStr<'i>,
        input: &mut cssparser::Parser<'i>,
    ) -> Result<AtPrelude, cssparser::ParseError<()>> {
        let prelude_text = collect_prelude_text(input);
        if name.eq_ignore_ascii_case("charset") {
            Ok(AtPrelude::Charset)
        } else if name.eq_ignore_ascii_case("media") {
            Ok(AtPrelude::Media(prelude_text))
        } else {
            Ok(AtPrelude::Unsupported(name.to_ascii_lowercase()))
        }
    }

    fn rule_without_block(
        &mut self,
        prelude: AtPrelude,
        _start: &cssparser::ParserState,
    ) -> Result<Vec<CssRule>, ()> {
        // `@charset` silent; other statement at-rules are
        // skipped and recorded (no `@import` fetching: network
        // stays in net + policy).
        match prelude {
            AtPrelude::Charset => {}
            AtPrelude::Media(query_text) => {
                // `@media ...;` without a block: nothing to
                // apply, but an unknown query is still recorded.
                let (_, unknown) = parse_media_query(&query_text);
                if let Some(head) = unknown {
                    self.diag.record(DiagKind::UnsupportedMediaQuery, &head);
                }
            }
            AtPrelude::Unsupported(name) => {
                self.diag.record(DiagKind::UnsupportedAtRule, &name);
            }
        }
        Ok(Vec::new())
    }

    fn parse_block(
        &mut self,
        prelude: AtPrelude,
        _start: &cssparser::ParserState,
        input: &mut cssparser::Parser<'i>,
    ) -> Result<Vec<CssRule>, cssparser::ParseError<()>> {
        match prelude {
            AtPrelude::Charset => Ok(Vec::new()),
            AtPrelude::Media(query_text) => {
                if self.media_stack.len() >= MAX_MEDIA_DEPTH {
                    self.diag.record(DiagKind::Truncated, "media-depth");
                    return Ok(Vec::new());
                }
                let (query, unknown) = parse_media_query(&query_text);
                if let Some(head) = unknown {
                    self.diag.record(DiagKind::UnsupportedMediaQuery, &head);
                }
                self.media_stack.push(query);
                let mut rules = Vec::new();
                let mut error_heads = Vec::new();
                for item in cssparser::StyleSheetParser::new(input, &mut *self) {
                    match item {
                        Ok(mut parsed) => rules.append(&mut parsed),
                        Err((_, slice, _)) => {
                            error_heads.push(declaration_head(slice));
                        }
                    }
                }
                self.media_stack.pop();
                for head in error_heads {
                    self.diag.record(DiagKind::InvalidSelector, &head);
                }
                Ok(rules)
            }
            AtPrelude::Unsupported(name) => {
                // Skipped whole (the delimited parser discards
                // the unconsumed remainder) and recorded.
                self.diag.record(DiagKind::UnsupportedAtRule, &name);
                Ok(Vec::new())
            }
        }
    }
}

/// Resolve inherited properties against the nearest resolved ancestor.
pub fn resolve_style(mut parsed: ParsedStyle, parent: Option<&ResolvedStyle>) -> ResolvedStyle {
    let parent_opacity = parent.map(|p| p.effective_opacity).unwrap_or(1.0);
    let effective_opacity = parent_opacity * parsed.opacity.unwrap_or(1.0);
    let parent_font = parent
        .map(|p| p.font_size_px)
        .unwrap_or(DEFAULT_FONT_SIZE_PX);
    // `font-size` in em/% is relative to the parent, rem to
    // the root default; every other em length below is
    // relative to this element's own resolved font size.
    let font_size_px = match parsed.font_size_spec {
        Some(LengthSpec::Em(em)) => parent_font * em,
        Some(LengthSpec::Percent(frac)) => parent_font * frac,
        Some(LengthSpec::Rem(rem)) => DEFAULT_FONT_SIZE_PX * rem,
        Some(LengthSpec::Px(px)) => px,
        _ => parsed.font_size_px.unwrap_or(parent_font),
    };
    let resolve_len = |len: LengthSpec| match len {
        LengthSpec::Em(em) => LengthSpec::Px(font_size_px * em),
        LengthSpec::Rem(rem) => LengthSpec::Px(DEFAULT_FONT_SIZE_PX * rem),
        other => other,
    };
    let resolve_dim = |dim: Option<DimensionSpec>| {
        dim.map(|dim| match dim {
            DimensionSpec::Em(em) => DimensionSpec::Length(font_size_px * em),
            DimensionSpec::Rem(rem) => DimensionSpec::Length(DEFAULT_FONT_SIZE_PX * rem),
            other => other,
        })
    };
    parsed.inset = parsed.inset.map(|side| side.map(resolve_len));
    parsed.padding = parsed.padding.map(resolve_len);
    parsed.margin = parsed.margin.map(resolve_len);
    parsed.border_width = parsed.border_width.map(resolve_len);
    parsed.row_gap = parsed.row_gap.map(resolve_len);
    parsed.column_gap = parsed.column_gap.map(resolve_len);
    parsed.border_radius = parsed.border_radius.map(resolve_len);
    parsed.width = resolve_dim(parsed.width);
    parsed.height = resolve_dim(parsed.height);
    parsed.max_width = resolve_dim(parsed.max_width);
    parsed.min_width = resolve_dim(parsed.min_width);
    parsed.min_height = resolve_dim(parsed.min_height);
    parsed.max_height = resolve_dim(parsed.max_height);
    if let FlexBasisValue::Dimension(dim) = parsed.flex_basis {
        parsed.flex_basis =
            FlexBasisValue::Dimension(resolve_dim(Some(dim)).expect("dimension stays dimension"));
    }
    // Overflow computed-value adjustment (CSS Overflow §3,
    // PR5): when one axis is neither `visible` nor `clip`,
    // a `visible` other axis computes to `auto` and a `clip`
    // other axis computes to `hidden` — a box cannot spill
    // on one axis while clipping/scrolling on the other.
    // `visible` beside `clip` (and vice versa) is left alone.
    {
        let [x, y] = parsed.overflow;
        let adjust = |axis: OverflowValue, other: OverflowValue| match (axis, other) {
            (OverflowValue::Visible, o)
                if !matches!(o, OverflowValue::Visible | OverflowValue::Clip) =>
            {
                OverflowValue::Auto
            }
            (OverflowValue::Clip, o)
                if !matches!(o, OverflowValue::Visible | OverflowValue::Clip) =>
            {
                OverflowValue::Hidden
            }
            (axis, _) => axis,
        };
        parsed.overflow = [adjust(x, y), adjust(y, x)];
    }
    // Visibility is inherited; only an explicit `visible`
    // re-shows a descendant of a hidden ancestor. Text
    // nodes carry no authored visibility, so text under
    // `visibility: hidden` resolves hidden here instead of
    // leaking as its own visible box (SPEC G14).
    let visibility_hidden = match parsed.visibility {
        Some(VisibilityValue::Visible) => false,
        Some(VisibilityValue::Hidden | VisibilityValue::Collapse) => true,
        None => parent.is_some_and(|p| p.visibility_hidden),
    };
    // Pointer-events is inherited the same way: only an
    // explicit `auto` re-enables a descendant of a `none`
    // ancestor. Text nodes carry no authored value, so text
    // under `pointer-events: none` resolves transparent to
    // hit-testing here instead of blocking as its own box.
    let pointer_events_none = match parsed.pointer_events {
        Some(PointerEventsValue::Auto) => false,
        Some(PointerEventsValue::None) => true,
        None => parent.is_some_and(|p| p.pointer_events_none),
    };
    // aria-hidden hides the whole subtree from assistive
    // tech and from the agent snapshot/capture alike.
    if parent.is_some_and(|p| p.parsed.aria_hidden) {
        parsed.aria_hidden = true;
    }
    if parsed.text_align.is_none() {
        parsed.text_align = parent.and_then(|p| p.parsed.text_align);
    }
    if parsed.font_weight_bold.is_none() {
        parsed.font_weight_bold = parent.and_then(|p| p.parsed.font_weight_bold);
    }
    if parsed.line_height.is_none() {
        parsed.line_height = parent.and_then(|p| p.parsed.line_height);
    }
    if parsed.text_underline.is_none() {
        parsed.text_underline = parent.and_then(|p| p.parsed.text_underline);
    }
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
        visibility_hidden,
        pointer_events_none,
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
        if n < 0.0 {
            return None;
        }
        Some(LengthSpec::Percent((n / 100.0).clamp(0.0, 10.0)))
    } else if let Some(rem) = v.strip_suffix("rem") {
        rem.parse::<f32>()
            .ok()
            .filter(|n| *n >= 0.0)
            .map(LengthSpec::Rem)
    } else if let Some(em) = v.strip_suffix("em") {
        em.parse::<f32>()
            .ok()
            .filter(|n| *n >= 0.0)
            .map(LengthSpec::Em)
    } else {
        parse_px(v).map(LengthSpec::Px)
    }
}

/// Signed length for margins (and, later, insets):
/// negative lengths/percentages are valid there. Finite
/// only, percentage clamped to ±1000% like `parse_length`.
pub fn parse_length_signed(value: &str) -> Option<LengthSpec> {
    let v = value.trim();
    let finite = |n: f32| n.is_finite().then_some(n);
    if let Some(pct) = v.strip_suffix('%') {
        let n = finite(pct.parse().ok()?)?;
        Some(LengthSpec::Percent((n / 100.0).clamp(-10.0, 10.0)))
    } else if let Some(rem) = v.strip_suffix("rem") {
        finite(rem.parse().ok()?).map(LengthSpec::Rem)
    } else if let Some(em) = v.strip_suffix("em") {
        finite(em.parse().ok()?).map(LengthSpec::Em)
    } else {
        let num = v.strip_suffix("px").unwrap_or(v);
        finite(num.parse().ok()?).map(LengthSpec::Px)
    }
}

fn parse_overflow_value(value: &str) -> Option<OverflowValue> {
    Some(match value {
        "visible" => OverflowValue::Visible,
        "hidden" => OverflowValue::Hidden,
        "clip" => OverflowValue::Clip,
        "scroll" => OverflowValue::Scroll,
        "auto" => OverflowValue::Auto,
        _ => return None,
    })
}

/// `overflow` shorthand: one value sets both axes, two values
/// set `[x, y]` independently (CSS Overflow §3). Anything
/// else is invalid and keeps the cascade winner.
fn parse_overflow_shorthand(value: &str) -> Option<[OverflowValue; 2]> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    match parts.len() {
        1 => parse_overflow_value(parts[0]).map(|v| [v, v]),
        2 => Some([
            parse_overflow_value(parts[0])?,
            parse_overflow_value(parts[1])?,
        ]),
        _ => None,
    }
}

/// One inset component: `auto` (outer `Some`, inner
/// `None`) or a signed length/percentage. Negative values
/// are valid CSS here, unlike padding/width.
fn parse_inset_value(value: &str) -> Option<Option<LengthSpec>> {
    if value == "auto" {
        Some(None)
    } else {
        parse_length_signed(value).map(Some)
    }
}

/// `inset` shorthand: 1–4 components expanding like margin
/// (`a` | `a b` | `a b c` | `a b c d` over
/// `[top, right, bottom, left]`), `auto` allowed per side.
fn parse_inset_shorthand(value: &str) -> Option<[Option<LengthSpec>; 4]> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let vals: Option<Vec<Option<LengthSpec>>> =
        parts.iter().map(|p| parse_inset_value(p)).collect();
    let vals = vals?;
    Some(match vals.len() {
        1 => [vals[0]; 4],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => return None,
    })
}

/// Margin shorthand: 1–4 signed lengths or `auto`.
fn parse_spacing_signed(value: &str) -> Option<Spacing> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let vals: Option<Vec<LengthSpec>> = parts
        .iter()
        .map(|p| {
            if *p == "auto" {
                Some(LengthSpec::Auto)
            } else {
                parse_length_signed(p)
            }
        })
        .collect();
    let vals = vals?;
    Some(match vals.len() {
        1 => [vals[0]; 4],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => return None,
    })
}

pub fn parse_dimension(value: &str) -> Option<DimensionSpec> {
    let v = value.trim();
    if v == "auto" || v.is_empty() {
        return None;
    }
    match parse_length(v) {
        Some(LengthSpec::Px(n)) => Some(DimensionSpec::Length(n)),
        Some(LengthSpec::Percent(p)) => Some(DimensionSpec::Percent(p)),
        Some(LengthSpec::Em(em)) => Some(DimensionSpec::Em(em)),
        Some(LengthSpec::Rem(rem)) => Some(DimensionSpec::Rem(rem)),
        _ => None,
    }
}

/// CSS 1-4 value shorthand: `a` | `a b` | `a b c` | `a b c d`.
/// `auto` components are accepted only when `allow_auto`
/// (margins); padding `auto` invalidates the declaration.
fn parse_spacing(value: &str, allow_auto: bool) -> Option<Spacing> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let vals: Option<Vec<LengthSpec>> = parts
        .iter()
        .map(|p| {
            if allow_auto && *p == "auto" {
                Some(LengthSpec::Auto)
            } else {
                parse_length(p)
            }
        })
        .collect();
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
        // Byte-slicing below assumes ASCII: a multibyte
        // value like `#aé` (3 bytes) would slice inside a
        // codepoint and panic (Neon #242 verify item).
        if !h.is_ascii() {
            return None;
        }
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
        "white" => Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 1.0,
        },
        "black" => Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 1.0,
        },
        "gray" | "grey" => Rgba {
            r: 128,
            g: 128,
            b: 128,
            a: 1.0,
        },
        "red" => Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 1.0,
        },
        "green" => Rgba {
            r: 0,
            g: 128,
            b: 0,
            a: 1.0,
        },
        "blue" => Rgba {
            r: 0,
            g: 0,
            b: 255,
            a: 1.0,
        },
        "yellow" => Rgba {
            r: 255,
            g: 255,
            b: 0,
            a: 1.0,
        },
        "transparent" => Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 0.0,
        },
        _ => return None,
    })
}
