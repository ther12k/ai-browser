//! CSS parsing moved to `dom_css::style_parser` in PR #71
//! (CSS ownership unified in `dom_css`). This module
//! re-exports it so existing `layout::style_parser::...`
//! paths keep working, and keeps the one layout-specific
//! piece: mapping a `ParsedStyle` onto a taffy style.

pub use dom_css::style_parser::*;

/// Map a parsed style onto a taffy style. Callers override `size` for the
/// document root, text leaves, and sized interactive leaves.
///
/// Every field is set explicitly from the CSS computed style
/// (PR2 / ADR-0066): taffy's own defaults differ from CSS
/// (notably `box_sizing: BorderBox` vs the CSS initial
/// `content-box`), so relying on `Style::DEFAULT` for any
/// property we parse would silently change the box model.
/// Inline-level display values map to `Display::Block` on the
/// node itself (taffy has no inline formatting context); the
/// extractor's anonymous line containers provide the
/// inline-level placement in the parent.
pub fn to_taffy_style(parsed: &ParsedStyle) -> taffy::Style {
    use taffy::{
        AlignContent, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
        LengthPercentage, LengthPercentageAuto, Overflow, Position, Rect, Size,
    };
    let mut s = taffy::Style::DEFAULT;
    s.display = match parsed.display {
        DisplayValue::None => Display::None,
        DisplayValue::Flex | DisplayValue::InlineFlex => Display::Flex,
        DisplayValue::Block | DisplayValue::Inline | DisplayValue::InlineBlock => Display::Block,
    };
    s.box_sizing = match parsed.box_sizing {
        BoxSizingValue::ContentBox => BoxSizing::ContentBox,
        BoxSizingValue::BorderBox => BoxSizing::BorderBox,
    };
    s.flex_direction = match parsed.flex_direction {
        FlexDirectionValue::Row => FlexDirection::Row,
        FlexDirectionValue::RowReverse => FlexDirection::RowReverse,
        FlexDirectionValue::Column => FlexDirection::Column,
        FlexDirectionValue::ColumnReverse => FlexDirection::ColumnReverse,
    };
    s.flex_wrap = match parsed.flex_wrap {
        FlexWrapValue::NoWrap => FlexWrap::NoWrap,
        FlexWrapValue::Wrap => FlexWrap::Wrap,
        FlexWrapValue::WrapReverse => FlexWrap::WrapReverse,
    };
    s.position = match parsed.position {
        // Sticky lays out in flow like relative; its `top`
        // inset is a paint-time clamp (PR3), not a layout
        // offset, so it maps to Relative with auto insets.
        PositionValue::Static | PositionValue::Sticky => Position::Relative,
        PositionValue::Relative => Position::Relative,
        // Fixed shares taffy's Absolute; the extractor
        // reparents it to the root (viewport) containing
        // block and stores its subtree in viewport space.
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
        height: dim(parsed.max_height),
    };
    s.min_size = Size {
        width: dim(parsed.min_width),
        height: dim(parsed.min_height),
    };
    let lp = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentage::Length(n),
        LengthSpec::Percent(p) => LengthPercentage::Percent(p),
        LengthSpec::Em(em) => LengthPercentage::Length(em * 16.0),
        LengthSpec::Rem(rem) => LengthPercentage::Length(rem * 16.0),
        // Padding/border `auto` is invalid and never reaches
        // here; treat as zero rather than panicking.
        LengthSpec::Auto => LengthPercentage::Length(0.0),
    };
    let lpa = |l: LengthSpec| match l {
        LengthSpec::Px(n) => LengthPercentageAuto::Length(n),
        LengthSpec::Percent(p) => LengthPercentageAuto::Percent(p),
        LengthSpec::Em(em) => LengthPercentageAuto::Length(em * 16.0),
        LengthSpec::Rem(rem) => LengthPercentageAuto::Length(rem * 16.0),
        LengthSpec::Auto => LengthPercentageAuto::Auto,
    };
    let rect_lp = |spacing: Spacing| {
        let [top, right, bottom, left] = spacing;
        Rect {
            top: lp(top),
            right: lp(right),
            bottom: lp(bottom),
            left: lp(left),
        }
    };
    s.padding = rect_lp(parsed.padding);
    // Effective widths only: a `none`/`hidden` (or initial)
    // border style lays out and paints as zero even when a
    // width was authored (Dot PR #79 P2).
    s.border = rect_lp(parsed.effective_border_width());
    let [mt, mr, mb, ml] = parsed.margin;
    s.margin = Rect {
        top: lpa(mt),
        right: lpa(mr),
        bottom: lpa(mb),
        left: lpa(ml),
    };
    // Inset offsets. Static ignores them (CSS); sticky
    // keeps them out of layout (paint clamp only, above).
    // Relative/absolute/fixed pass them through: taffy
    // resolves percentages against the containing block
    // and left/top win over right/bottom in LTR (both
    // verified by characterization probe, PR3).
    s.inset = match parsed.position {
        PositionValue::Static | PositionValue::Sticky => Rect {
            top: LengthPercentageAuto::Auto,
            right: LengthPercentageAuto::Auto,
            bottom: LengthPercentageAuto::Auto,
            left: LengthPercentageAuto::Auto,
        },
        PositionValue::Relative | PositionValue::Absolute | PositionValue::Fixed => {
            let [top, right, bottom, left] = parsed.inset;
            Rect {
                top: top.map(lpa).unwrap_or(LengthPercentageAuto::Auto),
                right: right.map(lpa).unwrap_or(LengthPercentageAuto::Auto),
                bottom: bottom.map(lpa).unwrap_or(LengthPercentageAuto::Auto),
                left: left.map(lpa).unwrap_or(LengthPercentageAuto::Auto),
            }
        }
    };
    // gap axes: taffy Size width = column gap (between
    // columns), height = row gap (between rows).
    s.gap = Size {
        width: parsed
            .column_gap
            .map(lp)
            .unwrap_or(LengthPercentage::Length(0.0)),
        height: parsed
            .row_gap
            .map(lp)
            .unwrap_or(LengthPercentage::Length(0.0)),
    };
    let align_items = |v: Option<AlignValue>| {
        v.map(|v| match v {
            AlignValue::Stretch => AlignItems::Stretch,
            AlignValue::FlexStart => AlignItems::FlexStart,
            AlignValue::FlexEnd => AlignItems::FlexEnd,
            AlignValue::Center => AlignItems::Center,
            AlignValue::Baseline => AlignItems::Baseline,
            AlignValue::Start => AlignItems::Start,
            AlignValue::End => AlignItems::End,
            // Distribution keywords are rejected for item
            // alignment at parse time; defensive fallback.
            AlignValue::SpaceBetween | AlignValue::SpaceAround | AlignValue::SpaceEvenly => {
                AlignItems::FlexStart
            }
        })
    };
    let align_content = |v: Option<AlignValue>| {
        v.map(|v| match v {
            AlignValue::Stretch => AlignContent::Stretch,
            AlignValue::FlexStart => AlignContent::FlexStart,
            AlignValue::FlexEnd => AlignContent::FlexEnd,
            AlignValue::Center => AlignContent::Center,
            AlignValue::SpaceBetween => AlignContent::SpaceBetween,
            AlignValue::SpaceAround => AlignContent::SpaceAround,
            AlignValue::SpaceEvenly => AlignContent::SpaceEvenly,
            AlignValue::Start => AlignContent::Start,
            AlignValue::End => AlignContent::End,
            // taffy has no baseline content distribution.
            AlignValue::Baseline => AlignContent::FlexStart,
        })
    };
    s.justify_content = align_content(parsed.justify_content);
    s.align_content = align_content(parsed.align_content);
    s.align_items = align_items(parsed.align_items);
    s.align_self = align_items(parsed.align_self);
    s.flex_grow = parsed.flex_grow;
    s.flex_shrink = parsed.flex_shrink;
    s.flex_basis = match parsed.flex_basis {
        FlexBasisValue::Auto => Dimension::Auto,
        // taffy 0.7 has no pure `content` basis; Auto sizes
        // from content when width/height are auto, which is
        // the common case (deviation recorded in ADR-0066).
        FlexBasisValue::Content => Dimension::Auto,
        FlexBasisValue::Dimension(d) => dim(Some(d)),
    };
    // Per-axis overflow (PR5). Scroll/Auto map to taffy's
    // Scroll with no reserved scrollbar space: we paint no
    // scrollbar, so layout must not shrink the content box
    // for one (deviation recorded in ADR-0069).
    let overflow = |v: OverflowValue| match v {
        OverflowValue::Visible => Overflow::Visible,
        OverflowValue::Clip => Overflow::Clip,
        OverflowValue::Hidden => Overflow::Hidden,
        OverflowValue::Scroll | OverflowValue::Auto => Overflow::Scroll,
    };
    s.overflow = taffy::geometry::Point {
        x: overflow(parsed.overflow[0]),
        y: overflow(parsed.overflow[1]),
    };
    s.scrollbar_width = 0.0;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_taffy_style_initial_box_sizing_is_content_box() {
        // No declaration: CSS initial content-box, never
        // taffy's BorderBox default (ADR-0066/0071).
        let parsed = ParsedStyle::default();
        assert_eq!(parsed.box_sizing, BoxSizingValue::ContentBox);
        assert_eq!(
            to_taffy_style(&parsed).box_sizing,
            taffy::BoxSizing::ContentBox
        );
    }

    #[test]
    fn to_taffy_style_maps_explicit_content_box() {
        let parsed = ParsedStyle {
            box_sizing: BoxSizingValue::ContentBox,
            ..ParsedStyle::default()
        };
        assert_eq!(
            to_taffy_style(&parsed).box_sizing,
            taffy::BoxSizing::ContentBox
        );
    }

    #[test]
    fn to_taffy_style_maps_border_box() {
        let parsed = ParsedStyle {
            box_sizing: BoxSizingValue::BorderBox,
            ..ParsedStyle::default()
        };
        assert_eq!(
            to_taffy_style(&parsed).box_sizing,
            taffy::BoxSizing::BorderBox
        );
    }
}
