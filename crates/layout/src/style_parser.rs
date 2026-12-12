//! CSS parsing moved to `dom_css::style_parser` in PR #71
//! (CSS ownership unified in `dom_css`). This module
//! re-exports it so existing `layout::style_parser::...`
//! paths keep working, and keeps the one layout-specific
//! piece: mapping a `ParsedStyle` onto a taffy style.

pub use dom_css::style_parser::*;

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
    // em/rem are resolved to px in dom_css::resolve_style
    // before layout; the *16 arms are a defensive fallback for
    // unresolved styles, not the normal path.
    let dim = |d: Option<DimensionSpec>| match d {
        Some(DimensionSpec::Length(n)) => Dimension::Length(n),
        Some(DimensionSpec::Percent(p)) => Dimension::Percent(p),
        Some(DimensionSpec::Em(em)) => Dimension::Length(em * 16.0),
        Some(DimensionSpec::Rem(rem)) => Dimension::Length(rem * 16.0),
        None => Dimension::Auto,
    };
    s.size = Size {
        width: dim(parsed.width),
        height: dim(parsed.height),
    };
    s.max_size = Size {
        width: dim(parsed.max_width),
        height: Dimension::Auto,
    };
    s.min_size = Size {
        width: dim(parsed.min_width),
        height: Dimension::Auto,
    };
    let lp = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentage::Length(n),
        LengthSpec::Percent(p) => LengthPercentage::Percent(p),
        LengthSpec::Em(em) => LengthPercentage::Length(em * 16.0),
        LengthSpec::Rem(rem) => LengthPercentage::Length(rem * 16.0),
        // Padding `auto` is invalid and never reaches here;
        // treat as zero rather than panicking.
        LengthSpec::Auto => LengthPercentage::Length(0.0),
    };
    let lpa = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentageAuto::Length(n),
        LengthSpec::Percent(p) => LengthPercentageAuto::Percent(p),
        LengthSpec::Em(em) => LengthPercentageAuto::Length(em * 16.0),
        LengthSpec::Rem(rem) => LengthPercentageAuto::Length(rem * 16.0),
        LengthSpec::Auto => LengthPercentageAuto::Auto,
    };
    let [pt, pr, pb, pl] = parsed.padding;
    s.padding = Rect {
        top: lp(pt),
        right: lp(pr),
        bottom: lp(pb),
        left: lp(pl),
    };
    let [mt, mr, mb, ml] = parsed.margin;
    s.margin = Rect {
        top: lpa(mt),
        right: lpa(mr),
        bottom: lpa(mb),
        left: lpa(ml),
    };
    if let Some(g) = parsed.gap {
        s.gap = Size {
            width: lp(g),
            height: lp(g),
        };
    }
    if parsed.overflow_hidden {
        s.overflow = taffy::geometry::Point {
            x: Overflow::Hidden,
            y: Overflow::Hidden,
        };
    }
    s
}
