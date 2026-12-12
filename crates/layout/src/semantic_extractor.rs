use crate::paint_order::{
    build_paint_list, classify_visibility, LayoutBox, LayoutBoxId, LayoutTree, PaintStyle,
    PositionKind,
};
use crate::style_parser::{
    cascaded_style, parse_stylesheets_with_diagnostics, resolve_style, text_size_estimate,
    to_taffy_style, DisplayValue, PositionValue, ResolvedStyle,
};
use crate::taint_filter::{
    check_visual_honesty, extract_safe_tainted_text, ComputedVisualStyle, TaintFilterConfig,
};
use dom_css::CssDiagnostics;
use dom_css::{Document, DomNodeId, NodeKind};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, Rect, SemanticNode, SemanticRole, SemanticSnapshot, TaintedText,
    VisibilityState,
};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions {
    pub viewport_only: bool,
    pub max_nodes: usize,
}

pub struct SemanticExtractor {
    taint_cfg: TaintFilterConfig,
}

/// Resolve one node's style against its parent's already-resolved style
/// (`resolved` is indexed by `DomNodeId`; unvisited parents read as
/// `None`, i.e. defaults). Returns the resolved style and whether the
/// node is `display: none` (or carries a `hidden` attribute).
fn resolve_node_style(
    doc: &Document,
    stylesheet: &crate::style_parser::Stylesheet,
    resolved: &[Option<ResolvedStyle>],
    id: DomNodeId,
    viewport_width: f32,
) -> (ResolvedStyle, bool) {
    let node = doc.get(id);
    let parent_resolved = node
        .parent
        .and_then(|p| resolved.get(p.0))
        .and_then(|r| r.as_ref());
    let parsed = match &node.kind {
        NodeKind::Document => crate::style_parser::ParsedStyle::default(),
        NodeKind::Text(_) => crate::style_parser::ParsedStyle::default(),
        NodeKind::Element { tag, attrs } => cascaded_style(tag, attrs, stylesheet, viewport_width),
    };
    let hidden_attr = match &node.kind {
        NodeKind::Element { attrs, .. } => attrs.contains_key("hidden"),
        _ => false,
    };
    let display_none = parsed.display == DisplayValue::None || hidden_attr;
    (resolve_style(parsed, parent_resolved), display_none)
}

impl SemanticExtractor {
    pub fn new(taint_cfg: TaintFilterConfig) -> Self {
        Self { taint_cfg }
    }

    /// Taffy-backed CSS Block/Flexbox layout: mirrors `doc.nodes` into a
    /// `taffy::TaffyTree`, computes layout against the viewport, and converts
    /// each computed taffy `Layout` (accumulating parent offsets) into a
    /// `LayoutBox` whose `ComputedVisualStyle` is resolved from real inline
    /// styles with inherited properties propagated down the tree.
    pub fn layout_document(doc: &Document, viewport: Rect) -> LayoutTree {
        let mut diag = CssDiagnostics::default();
        Self::layout_document_with_diagnostics(doc, viewport, DomEpoch(0), &mut diag)
    }

    /// [`SemanticExtractor::layout_document`] recording bounded
    /// CSS diagnostics for `epoch` (reset on epoch change).
    /// Diagnostics are local telemetry: they never enter the
    /// semantic snapshot or IPC.
    pub fn layout_document_with_diagnostics(
        doc: &Document,
        viewport: Rect,
        epoch: DomEpoch,
        diag: &mut CssDiagnostics,
    ) -> LayoutTree {
        // 1. Resolve styles in connected-tree parent-first order.
        // Stylesheet rules are parsed once per document; each element's
        // merged style comes from the specificity cascade (tag < .class
        // < #id < inline style="..."), then the existing resolve_style /
        // to_taffy_style pipeline runs unchanged on the merged style.
        //
        // Arena order is NOT parent-first: `append_child` can move an
        // older node under a later-allocated parent, and resolving the
        // child before its new parent would give it defaults instead of
        // its inherited style. So walk the connected tree from the root
        // (a parent is always resolved before its children), then resolve
        // any node unreachable from the root (detached/orphaned) in arena
        // order, reusing whatever parent resolution is available.
        let stylesheet = parse_stylesheets_with_diagnostics(&doc.stylesheets, epoch, diag);
        let mut resolved: Vec<Option<ResolvedStyle>> = vec![None; doc.nodes.len()];
        let mut display_none: Vec<bool> = vec![false; doc.nodes.len()];
        let mut stack = vec![doc.root];
        while let Some(id) = stack.pop() {
            if resolved[id.0].is_some() {
                continue;
            }
            let (res, hidden) = resolve_node_style(doc, &stylesheet, &resolved, id, viewport.width);
            display_none[id.0] = hidden;
            resolved[id.0] = Some(res);
            for &child in doc.get(id).children.iter().rev() {
                stack.push(child);
            }
        }
        for node in &doc.nodes {
            if resolved[node.id.0].is_none() {
                let (res, hidden) =
                    resolve_node_style(doc, &stylesheet, &resolved, node.id, viewport.width);
                display_none[node.id.0] = hidden;
                resolved[node.id.0] = Some(res);
            }
        }
        // Every node is resolved by one of the two passes above; the
        // fallback is unreachable but keeps this panic-free.
        let resolved: Vec<ResolvedStyle> = resolved
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    resolve_style(crate::style_parser::ParsedStyle::default(), None)
                })
            })
            .collect();

        // 2. Build the taffy tree mirroring the DOM (post-order via recursion).
        // Text leaves carry a measure context so wrapped text
        // reserves its real multi-line height (PR #73: the
        // old fixed single-line estimate made painted text
        // overlap following siblings).
        #[derive(Clone)]
        struct TextMeasure {
            text: String,
            font_size_px: f32,
            line_height_mult: f32,
        }
        /// How a text leaf participates in a line container:
        /// whitespace-only text between inline-level siblings
        /// collapses to one space; at the edges of a run (or
        /// alone between blocks) it generates no box. The HTML
        /// parser preserves such separators as one space node
        /// (Dot PR #79 P3); JS-created text nodes take the
        /// same path.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum TextRole {
            Normal,
            CollapsedSpace,
            ZeroSize,
        }
        fn is_inline_level(
            doc: &Document,
            resolved: &[ResolvedStyle],
            display_none: &[bool],
            id: DomNodeId,
        ) -> bool {
            if display_none[id.0] {
                return false;
            }
            match &doc.get(id).kind {
                NodeKind::Text(_) => true,
                NodeKind::Element { .. } => {
                    let parsed = &resolved[id.0].parsed;
                    // Absolutely positioned boxes are blockified
                    // and out of flow: they break the run.
                    parsed.display.is_inline_level()
                        && !matches!(
                            parsed.position,
                            PositionValue::Absolute | PositionValue::Fixed
                        )
                }
                NodeKind::Document => false,
            }
        }
        fn is_whitespace_text(doc: &Document, id: DomNodeId) -> bool {
            matches!(&doc.get(id).kind, NodeKind::Text(t) if t.trim().is_empty())
        }
        let mut taffy: taffy::TaffyTree<TextMeasure> = taffy::TaffyTree::new();
        let mut dom_to_taffy: HashMap<DomNodeId, taffy::NodeId> = HashMap::new();
        #[allow(clippy::too_many_arguments)]
        fn build_node(
            doc: &Document,
            resolved: &[ResolvedStyle],
            display_none: &[bool],
            taffy: &mut taffy::TaffyTree<TextMeasure>,
            dom_to_taffy: &mut HashMap<DomNodeId, taffy::NodeId>,
            viewport: Rect,
            dom_id: DomNodeId,
            text_role: TextRole,
            in_line_container: bool,
            is_flex_item: bool,
        ) -> taffy::NodeId {
            let node = doc.get(dom_id);
            let res = &resolved[dom_id.0];
            // Children of a flex container are flex items
            // (blockified by taffy, per CSS) and are never
            // grouped. Everywhere else, runs of inline-level
            // children are wrapped in an anonymous line
            // container: taffy has no inline formatting
            // context, so a wrapping row flex box stands in
            // for line breaking (ADR-0066).
            let parent_is_flex = matches!(
                res.parsed.display,
                DisplayValue::Flex | DisplayValue::InlineFlex
            ) && !display_none[dom_id.0];
            let mut children: Vec<taffy::NodeId> = Vec::new();
            if parent_is_flex {
                for &child in &node.children {
                    // Whitespace-only text between flex items
                    // generates no flex item (CSS Flexbox §4:
                    // only text runs with content are wrapped),
                    // so formatted source adds no item or gap.
                    if is_whitespace_text(doc, child) {
                        continue;
                    }
                    children.push(build_node(
                        doc,
                        resolved,
                        display_none,
                        taffy,
                        dom_to_taffy,
                        viewport,
                        child,
                        TextRole::Normal,
                        false,
                        true,
                    ));
                }
            } else {
                // Segment children into inline runs and singles.
                // display:none children generate no box and do
                // not break a run.
                enum Segment {
                    Run(Vec<DomNodeId>),
                    Single(DomNodeId),
                }
                let mut segments: Vec<Segment> = Vec::new();
                for &child in &node.children {
                    if display_none[child.0] {
                        match segments.last_mut() {
                            Some(Segment::Run(run)) => run.push(child),
                            _ => segments.push(Segment::Single(child)),
                        }
                    } else if is_inline_level(doc, resolved, display_none, child) {
                        match segments.last_mut() {
                            Some(Segment::Run(run)) => run.push(child),
                            _ => segments.push(Segment::Run(vec![child])),
                        }
                    } else {
                        segments.push(Segment::Single(child));
                    }
                }
                for segment in segments {
                    match segment {
                        Segment::Single(child) => children.push(build_node(
                            doc,
                            resolved,
                            display_none,
                            taffy,
                            dom_to_taffy,
                            viewport,
                            child,
                            TextRole::Normal,
                            false,
                            false,
                        )),
                        Segment::Run(run) => {
                            // A separator space generates a box
                            // only between two content siblings,
                            // and a run of separators (split by
                            // display:none boxes, which generate
                            // no box) collapses to a single
                            // space, as does a separator next to
                            // a boundary space already carried by
                            // an adjacent text node.
                            let content: Vec<bool> = run
                                .iter()
                                .map(|&id| !is_whitespace_text(doc, id) && !display_none[id.0])
                                .collect();
                            if !content.iter().any(|&c| c) {
                                // Whitespace-only run (e.g.
                                // formatted source between block
                                // siblings) generates no line
                                // box at all: an empty wrapper
                                // would block margin collapsing
                                // between the surrounding blocks.
                                // display:none children still get
                                // their (boxless) taffy nodes.
                                for &child in &run {
                                    if display_none[child.0] {
                                        children.push(build_node(
                                            doc,
                                            resolved,
                                            display_none,
                                            taffy,
                                            dom_to_taffy,
                                            viewport,
                                            child,
                                            TextRole::Normal,
                                            false,
                                            false,
                                        ));
                                    }
                                }
                                continue;
                            }
                            let text_boundary_space = |id: DomNodeId, leading: bool| {
                                matches!(&doc.get(id).kind, NodeKind::Text(t)
                                if if leading {
                                    t.starts_with(char::is_whitespace)
                                } else {
                                    t.ends_with(char::is_whitespace)
                                })
                            };
                            let mut line_children = Vec::with_capacity(run.len());
                            let mut separator_emitted = false;
                            for (idx, &child) in run.iter().enumerate() {
                                let role = if is_whitespace_text(doc, child) {
                                    let prev_content =
                                        (0..idx).rev().find(|&i| content[i]).map(|i| run[i]);
                                    let next_content =
                                        (idx + 1..run.len()).find(|&i| content[i]).map(|i| run[i]);
                                    let between_content =
                                        prev_content.is_some() && next_content.is_some();
                                    let boundary_already = prev_content
                                        .is_some_and(|id| text_boundary_space(id, false))
                                        || next_content
                                            .is_some_and(|id| text_boundary_space(id, true));
                                    if between_content && !separator_emitted && !boundary_already {
                                        separator_emitted = true;
                                        TextRole::CollapsedSpace
                                    } else {
                                        TextRole::ZeroSize
                                    }
                                } else {
                                    if content[idx] {
                                        separator_emitted = false;
                                    }
                                    TextRole::Normal
                                };
                                line_children.push(build_node(
                                    doc,
                                    resolved,
                                    display_none,
                                    taffy,
                                    dom_to_taffy,
                                    viewport,
                                    child,
                                    role,
                                    true,
                                    false,
                                ));
                            }
                            // Anonymous line container. Baseline
                            // alignment is not promised (flex-start);
                            // text-align on the block container
                            // shifts the whole line.
                            let mut wrapper = taffy::Style::DEFAULT;
                            wrapper.display = taffy::Display::Flex;
                            wrapper.flex_direction = taffy::FlexDirection::Row;
                            wrapper.flex_wrap = taffy::FlexWrap::Wrap;
                            wrapper.align_items = Some(taffy::AlignItems::FlexStart);
                            wrapper.justify_content = Some(match res.parsed.text_align {
                                Some(crate::style_parser::TextAlignValue::Center) => {
                                    taffy::JustifyContent::Center
                                }
                                Some(crate::style_parser::TextAlignValue::Right) => {
                                    taffy::JustifyContent::FlexEnd
                                }
                                _ => taffy::JustifyContent::FlexStart,
                            });
                            wrapper.box_sizing = taffy::BoxSizing::BorderBox;
                            let wrapper_id = taffy
                                .new_with_children(wrapper, &line_children)
                                .expect("taffy line container creation");
                            children.push(wrapper_id);
                        }
                    }
                }
            }
            let mut style = to_taffy_style(&res.parsed);
            if in_line_container
                && matches!(node.kind, NodeKind::Element { .. })
                && res.parsed.display.is_inline_level()
            {
                // Inline-level boxes wrap to the next line
                // instead of shrinking below their width.
                style.flex_shrink = 0.0;
            }
            if res.parsed.display == DisplayValue::Inline
                && !is_flex_item
                && !matches!(
                    res.parsed.position,
                    PositionValue::Absolute | PositionValue::Fixed
                )
            {
                // Non-replaced inline: width/height and
                // vertical margins do not apply (CSS 2.1
                // §10.3.1/§10.6.1); content sizes the box.
                // A direct flex child is blockified (CSS
                // Flexbox §4), so its authored sizes and
                // vertical margins do apply there.
                style.size = taffy::Size {
                    width: taffy::Dimension::Auto,
                    height: taffy::Dimension::Auto,
                };
                style.min_size = taffy::Size {
                    width: taffy::Dimension::Auto,
                    height: taffy::Dimension::Auto,
                };
                style.max_size = taffy::Size {
                    width: taffy::Dimension::Auto,
                    height: taffy::Dimension::Auto,
                };
                style.margin.top = taffy::LengthPercentageAuto::Length(0.0);
                style.margin.bottom = taffy::LengthPercentageAuto::Length(0.0);
            }
            if text_role == TextRole::ZeroSize {
                style.size = taffy::Size {
                    width: taffy::Dimension::Length(0.0),
                    height: taffy::Dimension::Length(0.0),
                };
            }
            if dom_id == doc.root {
                style.size = taffy::Size {
                    width: taffy::Dimension::Length(viewport.width),
                    height: taffy::Dimension::Length(viewport.height),
                };
            } else if matches!(node.kind, NodeKind::Text(_)) {
                // Sized by the measure function below.
            } else if children.is_empty() {
                // Sized leaf elements with no explicit size and no children
                // (e.g. an empty <button> or <input>) get a usable default
                // instead of collapsing to 0x0.
                let is_interactive = matches!(
                    node.role,
                    Some(
                        SemanticRole::Button
                            | SemanticRole::Link
                            | SemanticRole::TextInput { .. }
                            | SemanticRole::TextArea
                            | SemanticRole::Checkbox
                            | SemanticRole::Radio
                            | SemanticRole::Select
                    )
                );
                if is_interactive {
                    if res.parsed.width.is_none() {
                        style.size.width = taffy::Dimension::Length(120.0);
                    }
                    if res.parsed.height.is_none() {
                        style.size.height = taffy::Dimension::Length(36.0);
                    }
                } else if let NodeKind::Element { tag, .. } = &node.kind {
                    if tag == "img" {
                        if res.parsed.width.is_none() {
                            style.size.width = taffy::Dimension::Length(120.0);
                        }
                        if res.parsed.height.is_none() {
                            style.size.height = taffy::Dimension::Length(90.0);
                        }
                    }
                }
            }
            let taffy_id = if let NodeKind::Text(text) = &node.kind {
                taffy.new_leaf_with_context(
                    style,
                    TextMeasure {
                        text: if text_role == TextRole::CollapsedSpace {
                            " ".to_string()
                        } else {
                            text.clone()
                        },
                        font_size_px: res.font_size_px,
                        line_height_mult: res.parsed.line_height.unwrap_or(1.25),
                    },
                )
            } else if children.is_empty() {
                taffy.new_leaf(style)
            } else {
                taffy.new_with_children(style, &children)
            }
            .expect("taffy node creation");
            dom_to_taffy.insert(dom_id, taffy_id);
            taffy_id
        }
        let root_taffy = build_node(
            doc,
            &resolved,
            &display_none,
            &mut taffy,
            &mut dom_to_taffy,
            viewport,
            doc.root,
            TextRole::Normal,
            false,
            false,
        );

        // 3. Compute layout against the viewport.
        let _ = taffy.compute_layout_with_measure(
            root_taffy,
            taffy::Size {
                width: taffy::AvailableSpace::Definite(viewport.width),
                height: taffy::AvailableSpace::Definite(viewport.height),
            },
            |known, available, _node_id, context, _style| {
                let Some(ctx) = context else {
                    return taffy::Size::ZERO;
                };
                let (text_w, line_h) = text_size_estimate(&ctx.text, ctx.font_size_px);
                let line_h = line_h / 1.25 * ctx.line_height_mult;
                let avail_w = known.width.or(match available.width {
                    taffy::AvailableSpace::Definite(w) => Some(w),
                    // Min-content width is the longest word:
                    // returning the full unwrapped width here
                    // would stop flex items (text leaves in a
                    // line container) from ever shrinking or
                    // wrapping. Max-content stays unwrapped.
                    taffy::AvailableSpace::MinContent => Some(
                        ctx.text
                            .split_whitespace()
                            .map(|word| word.chars().count() as f32 * ctx.font_size_px * 0.55)
                            .fold(0.0f32, f32::max),
                    ),
                    taffy::AvailableSpace::MaxContent => None,
                });
                match avail_w {
                    Some(w) if w > 0.0 && text_w > w => {
                        // Greedy word wrap estimate, mirroring
                        // the rasterizer's line breaking.
                        let char_w = ctx.font_size_px * 0.55;
                        let mut lines = 1.0f32;
                        let mut line_w = 0.0f32;
                        for word in ctx.text.split_whitespace() {
                            let word_w = word.chars().count() as f32 * char_w;
                            let sep = if line_w > 0.0 { char_w } else { 0.0 };
                            if line_w > 0.0 && line_w + sep + word_w > w {
                                lines += 1.0;
                                line_w = word_w;
                            } else {
                                line_w += sep + word_w;
                            }
                        }
                        taffy::Size {
                            width: known.width.unwrap_or(w),
                            height: known.height.unwrap_or(lines * line_h),
                        }
                    }
                    _ => taffy::Size {
                        width: known.width.unwrap_or(text_w),
                        height: known.height.unwrap_or(line_h),
                    },
                }
            },
        );

        // 4. Convert taffy layouts (parent-relative) to document-space boxes.
        // Absolute origins accumulate through the *taffy*
        // parent chain, not the DOM chain: anonymous line
        // containers exist only in the taffy tree, so walking
        // DOM parents would lose their offset. The taffy tree
        // is built from the connected tree, so this stays
        // correct for reparented nodes (#59) regardless of
        // arena order. Orphaned arena nodes were never
        // mirrored and keep the zero origin. Boxes are still
        // emitted in arena order below so
        // `LayoutBoxId == arena index` is preserved.
        fn taffy_abs_origin(
            taffy: &taffy::TaffyTree<TextMeasure>,
            id: taffy::NodeId,
            memo: &mut HashMap<taffy::NodeId, (f32, f32)>,
        ) -> (f32, f32) {
            if let Some(&origin) = memo.get(&id) {
                return origin;
            }
            let layout = taffy.layout(id).copied().unwrap_or_default();
            let (px, py) = match taffy.parent(id) {
                Some(parent) => taffy_abs_origin(taffy, parent, memo),
                None => (0.0, 0.0),
            };
            let origin = (px + layout.location.x, py + layout.location.y);
            memo.insert(id, origin);
            origin
        }
        let mut origin_memo: HashMap<taffy::NodeId, (f32, f32)> = HashMap::new();
        let mut abs_origin: Vec<(f32, f32)> = vec![(0.0, 0.0); doc.nodes.len()];
        for node in &doc.nodes {
            if let Some(&tid) = dom_to_taffy.get(&node.id) {
                abs_origin[node.id.0] = taffy_abs_origin(&taffy, tid, &mut origin_memo);
            }
        }
        // Document order: preorder walk of the connected tree.
        let mut doc_order: Vec<usize> = vec![usize::MAX; doc.nodes.len()];
        let mut next_doc_order = 0usize;
        let mut seen: Vec<bool> = vec![false; doc.nodes.len()];
        let mut stack = vec![doc.root];
        while let Some(id) = stack.pop() {
            if seen[id.0] {
                continue;
            }
            seen[id.0] = true;
            doc_order[id.0] = next_doc_order;
            next_doc_order += 1;
            for &child in doc.get(id).children.iter().rev() {
                stack.push(child);
            }
        }
        // Orphans (unreachable from the root) keep a stable
        // doc_order after the connected tree, in arena order.
        for order in doc_order.iter_mut() {
            if *order == usize::MAX {
                *order = next_doc_order;
                next_doc_order += 1;
            }
        }
        let mut boxes: Vec<LayoutBox> = Vec::with_capacity(doc.nodes.len());
        for node in &doc.nodes {
            let layout_id = LayoutBoxId(boxes.len());
            // Nodes orphaned in the arena (e.g. a text node detached by
            // `Document::set_text_content`, unreachable from the tree) were
            // never mirrored into the taffy tree; indexing `dom_to_taffy`
            // for them panicked and killed the renderer. Treat such nodes
            // as zero-size: they are unreachable from the root traversal
            // in `extract`, so they never appear in a snapshot.
            let layout = dom_to_taffy
                .get(&node.id)
                .and_then(|tid| taffy.layout(*tid).ok().copied())
                .unwrap_or_default();
            let (abs_x, abs_y) = abs_origin[node.id.0];

            let (raw_name, raw_href, interactive, disabled, in_top_layer) = match &node.kind {
                NodeKind::Document => (String::new(), None, false, false, false),
                NodeKind::Text(t) => (t.clone(), None, false, false, false),
                NodeKind::Element { tag, attrs } => {
                    let name = attrs
                        .get("aria-label")
                        .or_else(|| attrs.get("placeholder"))
                        .or_else(|| attrs.get("alt"))
                        .cloned()
                        .unwrap_or_else(|| doc.inner_text(node.id));
                    let href = attrs.get("href").cloned();
                    let is_interactive = matches!(
                        node.role,
                        Some(
                            SemanticRole::Button
                                | SemanticRole::Link
                                | SemanticRole::TextInput { .. }
                                | SemanticRole::TextArea
                                | SemanticRole::Checkbox
                                | SemanticRole::Radio
                                | SemanticRole::Select
                        )
                    );
                    let is_disabled = attrs.contains_key("disabled");
                    let top = tag == "dialog" && attrs.contains_key("open");
                    (name, href, is_interactive, is_disabled, top)
                }
            };

            let res = &resolved[node.id.0];
            let border_box = if node.id == doc.root {
                viewport
            } else if in_top_layer {
                // Top-layer dialogs keep the established centred placement.
                Rect {
                    x: (viewport.width - 420.0).max(20.0) * 0.5,
                    y: 120.0,
                    width: 420.0,
                    height: 240.0,
                }
            } else {
                Rect {
                    x: abs_x,
                    y: abs_y,
                    width: layout.size.width,
                    height: layout.size.height,
                }
            };

            let style = ComputedVisualStyle {
                display_none: display_none[node.id.0],
                visibility_hidden: res.parsed.visibility_hidden,
                effective_opacity: res.effective_opacity,
                font_size_px: res.font_size_px,
                text_color: res.text_color,
                effective_bg_color: res.effective_bg_color,
                clipped_to_zero: false,
                aria_hidden: res.parsed.aria_hidden,
            };
            let position = match res.parsed.position {
                PositionValue::Static => PositionKind::Static,
                PositionValue::Relative => PositionKind::Relative,
                PositionValue::Absolute => PositionKind::Absolute,
                PositionValue::Fixed => PositionKind::Fixed,
                PositionValue::Sticky => PositionKind::Sticky,
            };
            let creates_stacking_context = in_top_layer
                || res.effective_opacity < 1.0
                || (res.parsed.z_index.is_some() && position != PositionKind::Static);

            // Paint defaults a real UA sheet would give:
            // headings bold, links underlined, unless CSS
            // said otherwise.
            let paint = PaintStyle {
                background_color: res.parsed.background_color,
                border_color: res.parsed.border_color,
                border_radius_px: match res.parsed.border_radius {
                    Some(crate::style_parser::LengthSpec::Px(px)) => px,
                    Some(crate::style_parser::LengthSpec::Percent(frac)) => {
                        frac * border_box.width.min(border_box.height)
                    }
                    _ => 0.0,
                },
                text_align: res
                    .parsed
                    .text_align
                    .unwrap_or(crate::style_parser::TextAlignValue::Left),
                bold: res
                    .parsed
                    .font_weight_bold
                    .unwrap_or(matches!(node.role, Some(SemanticRole::Heading { .. }))),
                underline: res
                    .parsed
                    .text_underline
                    .unwrap_or(matches!(node.role, Some(SemanticRole::Link))),
                line_height_mult: res.parsed.line_height.unwrap_or(1.25),
            };
            // Padding/content boxes from taffy's resolved
            // border/padding rects (percentages already
            // resolved against the containing block there).
            let border_widths = [
                layout.border.top,
                layout.border.right,
                layout.border.bottom,
                layout.border.left,
            ];
            let inset_rect = |rect: Rect, top: f32, right: f32, bottom: f32, left: f32| Rect {
                x: rect.x + left,
                y: rect.y + top,
                width: (rect.width - left - right).max(0.0),
                height: (rect.height - top - bottom).max(0.0),
            };
            let padding_box = inset_rect(
                border_box,
                border_widths[0],
                border_widths[1],
                border_widths[2],
                border_widths[3],
            );
            let content_box = inset_rect(
                padding_box,
                layout.padding.top,
                layout.padding.right,
                layout.padding.bottom,
                layout.padding.left,
            );
            boxes.push(LayoutBox {
                id: layout_id,
                parent: node.parent.map(|p| LayoutBoxId(p.0)),
                children: node.children.iter().map(|c| LayoutBoxId(c.0)).collect(),
                agent_id: node.agent_id,
                role: node.role,
                raw_name,
                raw_value: node.value.clone(),
                raw_href,
                interactive,
                disabled,
                focused: node.focused,
                checked: node.checked,
                border_box,
                padding_box,
                content_box,
                border_widths,
                doc_order: doc_order[node.id.0],
                clips_children: res.parsed.overflow_hidden,
                position,
                z_index: res.parsed.z_index,
                creates_stacking_context,
                in_top_layer,
                paints_opaque_surface: interactive || in_top_layer,
                blocks_pointer_events: interactive || in_top_layer,
                style,
                paint,
                is_text: matches!(node.kind, NodeKind::Text(_)),
            });
        }

        LayoutTree {
            root: LayoutBoxId(0),
            boxes,
        }
    }

    #[allow(clippy::too_many_arguments)] // snapshot inputs are one extraction context
    pub fn extract(
        &self,
        tree: &LayoutTree,
        epoch: DomEpoch,
        url: String,
        raw_title: &str,
        viewport: Rect,
        scroll_offset: (f32, f32),
        opts: ExtractOptions,
    ) -> SemanticSnapshot {
        let paint_list = build_paint_list(tree, viewport, scroll_offset);

        let mut paint_index_by_box: HashMap<LayoutBoxId, usize> =
            HashMap::with_capacity(paint_list.len());
        for (idx, item) in paint_list.iter().enumerate() {
            paint_index_by_box.insert(item.box_id, idx);
        }

        let mut kept_nodes: Vec<SemanticNode> = Vec::new();
        let mut kept_agent_by_box: HashMap<LayoutBoxId, AgentNodeId> = HashMap::new();
        let mut has_opaque_canvas_or_webgl = false;

        let mut stack = vec![tree.root];
        while let Some(box_id) = stack.pop() {
            let b = tree.get(box_id);
            if b.style.display_none {
                continue;
            }

            for &child in b.children.iter().rev() {
                stack.push(child);
            }

            let Some(&paint_idx) = paint_index_by_box.get(&box_id) else {
                continue;
            };
            let paint_item = paint_list[paint_idx];
            let occlusion = classify_visibility(tree, &paint_list, paint_idx, viewport);

            if matches!(b.role, Some(SemanticRole::Canvas))
                && !matches!(
                    occlusion.visibility,
                    VisibilityState::Offscreen | VisibilityState::FullyOccluded
                )
            {
                has_opaque_canvas_or_webgl = true;
            }

            if opts.viewport_only && matches!(occlusion.visibility, VisibilityState::Offscreen) {
                continue;
            }

            let (Some(agent_id), Some(role)) = (b.agent_id, b.role) else {
                continue;
            };

            let bounds = paint_item.clipped_viewport_rect;
            if check_visual_honesty(&b.style, bounds, occlusion.visibility, &self.taint_cfg)
                .is_err()
            {
                continue;
            }

            let safe_name = extract_safe_tainted_text(
                &b.raw_name,
                &b.style,
                bounds,
                occlusion.visibility,
                &self.taint_cfg,
            );

            if matches!(role, SemanticRole::Text) && safe_name.is_none() {
                continue;
            }

            let safe_value = match (&role, &b.raw_value) {
                (SemanticRole::TextInput { is_password: true }, _) => None,
                (_, Some(v)) => extract_safe_tainted_text(
                    v,
                    &b.style,
                    bounds,
                    occlusion.visibility,
                    &self.taint_cfg,
                ),
                _ => None,
            };

            let safe_href = b
                .raw_href
                .as_deref()
                .filter(|h| !h.trim().is_empty())
                .map(|h| TaintedText::from_untrusted(h.chars().take(512).collect()));

            let semantic_parent = nearest_kept_ancestor(tree, b.parent, &kept_agent_by_box);
            kept_agent_by_box.insert(box_id, agent_id);

            kept_nodes.push(SemanticNode {
                id: agent_id,
                parent: semantic_parent,
                role,
                name: safe_name.unwrap_or_else(|| TaintedText::from_untrusted(String::new())),
                value: safe_value,
                href: safe_href,
                bounds,
                visibility: occlusion.visibility,
                interactive: b.interactive,
                disabled: b.disabled,
                focused: b.focused,
                checked: b.checked,
            });
        }

        if kept_nodes.len() > opts.max_nodes {
            truncate_preserving_interactive(&mut kept_nodes, opts.max_nodes);
        }

        SemanticSnapshot {
            epoch,
            url,
            title: TaintedText::from_untrusted(raw_title.chars().take(256).collect()),
            viewport,
            scroll_offset,
            nodes: kept_nodes,
            has_opaque_canvas_or_webgl,
        }
    }
}

fn nearest_kept_ancestor(
    tree: &LayoutTree,
    mut parent: Option<LayoutBoxId>,
    kept: &HashMap<LayoutBoxId, AgentNodeId>,
) -> Option<AgentNodeId> {
    while let Some(pid) = parent {
        if let Some(&aid) = kept.get(&pid) {
            return Some(aid);
        }
        parent = tree.get(pid).parent;
    }
    None
}

fn truncate_preserving_interactive(nodes: &mut Vec<SemanticNode>, max_nodes: usize) {
    let mut prioritized: Vec<(u8, usize)> = nodes
        .iter()
        .enumerate()
        .map(|(idx, n)| {
            let tier = match (n.interactive, n.visibility) {
                (true, VisibilityState::Visible) => 0,
                (true, VisibilityState::PartiallyOccluded) => 1,
                (false, VisibilityState::Visible) => 2,
                (true, _) => 3,
                _ => 4,
            };
            (tier, idx)
        })
        .collect();

    prioritized.sort_unstable();
    let mut keep_indices: Vec<usize> = prioritized
        .into_iter()
        .take(max_nodes)
        .map(|(_, idx)| idx)
        .collect();
    keep_indices.sort_unstable();

    let mut next = Vec::with_capacity(keep_indices.len());
    let mut cursor = 0usize;
    for (idx, node) in nodes.drain(..).enumerate() {
        if cursor < keep_indices.len() && keep_indices[cursor] == idx {
            next.push(node);
            cursor += 1;
        }
    }
    *nodes = next;
}
