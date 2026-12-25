use crate::actionability::{
    check_actionability_budgeted, Actionability, ActionabilityWorkBudget, HitTestIndex,
};
use crate::paint_order::{
    build_paint_list, classify_visibility, sanitize_oracle_id, LayoutBox, LayoutBoxId, LayoutTree,
    PaintStyle, PositionKind, OPAQUE_SURFACE_MIN_ALPHA,
};
use crate::style_parser::{
    cascaded_style, parse_stylesheets_with_diagnostics, resolve_style, to_taffy_style,
    DisplayValue, PositionValue, ResolvedStyle,
};
use crate::taint_filter::{
    check_visual_honesty, extract_safe_tainted_text, ComputedVisualStyle, TaintFilterConfig,
};
use compositor::raster::{measure_text_width, wrap_text_lines};
use dom_css::CssDiagnostics;
use dom_css::{Document, DomNodeId, NodeKind};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, Rect, SemanticNode, SemanticRole, SemanticSnapshot, TaintedText,
    VisibilityState,
};
use std::collections::HashMap;

/// Base for synthetic agent ids of plain scroll containers
/// (PR5): a `<div style="overflow:auto">` has no semantic
/// role in `dom_css`, so no `AgentNodeId`, yet the agent
/// needs a stable handle to scroll it and the renderer
/// needs a state key. The extractor assigns
/// `BASE + arena index` with role `GenericInteractive`;
/// arena indices are stable for a document's lifetime and
/// real ids are allocated from 1 upward, so the ranges
/// cannot collide in practice. The snapshot name of such a
/// container is its `aria-label` only — never descendant
/// text, which would leak clipped content past the taint
/// gate through the container's name.
pub const SYNTHETIC_SCROLL_AGENT_ID_BASE: u32 = 0x8000_0000;

/// Form submission a node would trigger
/// (ADR-0082/0085), mirroring `js_runtime`'s Submit
/// dispatch exactly: only submit controls
/// (`input[type=submit]`, `button` not
/// button/reset) and implicit-submission text
/// inputs/textareas inside an enclosing form
/// submit. Returns the destination (GET: FINAL
/// submission URL, action plus encoded fields,
/// Dot #107 loop1 P2; POST: bare action) and, for
/// POST, the exact encoded body length — so policy
/// gates the destination and sizes the body that
/// would be sent, never a prefix or a guess.
/// Unsupported-enctype POST, `method=dialog`, and
/// action-less forms expose all `None`: they never
/// submit. A submitter carrying any form override
/// (`formaction`/`formmethod`/`formenctype`/
/// `formtarget`, the shared dom_css check) also
/// exposes nothing: overrides are unsupported and
/// refused fail-safe in the Submit dispatch, never
/// silently submitted to the form's own
/// action/method/enctype. The third value is the
/// encoded length of this node's own submitted
/// value for POST forms (Dot #114 loop1 P2), so
/// policy can size a typed replacement exactly.
/// Ancestor walk is bounded by the arena size
/// (cycle-safe).
fn raw_form_submission(
    doc: &Document,
    id: DomNodeId,
) -> (Option<String>, Option<usize>, Option<usize>) {
    let node = doc.get(id);
    let NodeKind::Element { tag, attrs } = &node.kind else {
        return (None, None, None);
    };
    if doc.has_submitter_overrides(id) {
        return (None, None, None);
    }
    let control_type = attrs.get("type").map(|t| t.trim().to_ascii_lowercase());
    let submits = match tag.as_str() {
        "input" => {
            control_type.as_deref() == Some("submit")
                || matches!(
                    node.role,
                    Some(SemanticRole::TextInput { is_password: false })
                )
        }
        "button" => !matches!(control_type.as_deref(), Some("button") | Some("reset")),
        "textarea" => true,
        _ => false,
    };
    if !submits {
        return (None, None, None);
    }
    let mut cursor = node.parent;
    for _ in 0..=doc.nodes.len() {
        let Some(form_id) = cursor else {
            return (None, None, None);
        };
        let form = doc.get(form_id);
        if matches!(&form.kind, NodeKind::Element { tag, .. } if tag == "form") {
            // The effective submitter (this control,
            // or the default button for implicit
            // submission) is the only submit control
            // serialized, and its overrides refuse
            // the whole submission (Dot #114 loop1).
            // A disabled default button (or disabled
            // targeted control) exposes nothing:
            // implicit Enter submits nothing then, so
            // policy must not approve a submission
            // that will never happen — while a form
            // with no submit control still exposes
            // its implicit submission (loop2).
            let submitter = match doc.effective_submitter(form_id, id) {
                dom_css::EffectiveSubmitter::DisabledSubmitter(_) => {
                    return (None, None, None);
                }
                resolved => resolved.submitter(),
            };
            if submitter.is_some_and(|s| doc.has_submitter_overrides(s)) {
                return (None, None, None);
            }
            return match doc.form_submission_with_submitter(form_id, submitter) {
                Some(submission) => {
                    let is_post = submission.method == dom_css::FormMethod::Post;
                    let body_len = is_post.then_some(submission.body_len);
                    let field_len = is_post
                        .then(|| doc.submitted_value_encoded_len(form_id, id, submitter))
                        .flatten();
                    (Some(submission.destination), body_len, field_len)
                }
                None => (None, None, None),
            };
        }
        cursor = form.parent;
    }
    (None, None, None)
}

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
    // option/optgroup never paint as boxes: the select
    // paints the selected label (ADR-0081).
    let ua_hidden =
        matches!(&node.kind, NodeKind::Element { tag, .. } if tag == "option" || tag == "optgroup");
    let display_none = parsed.display == DisplayValue::None || hidden_attr || ua_hidden;
    (resolve_style(parsed, parent_resolved), display_none)
}

/// Style for the anonymous line container that stands in
/// for an inline formatting context (ADR-0066). This is
/// the one `taffy::Style::DEFAULT` construction outside
/// `to_taffy_style`, and it is safe only because the
/// wrapper is not an element: it has no authored size,
/// padding, border, or margin, so `box_sizing` has
/// nothing to size — `BorderBox` and `ContentBox` lay the
/// children out identically. The unit test pins those
/// zero/auto fields; giving the wrapper padding, border,
/// or an explicit size must revisit this choice instead
/// of silently changing the children's box model
/// (ADR-0071). Baseline alignment is not promised
/// (flex-start); text-align on the block container shifts
/// the whole line.
fn anonymous_line_container_style(
    text_align: Option<crate::style_parser::TextAlignValue>,
) -> taffy::Style {
    let mut wrapper = taffy::Style::DEFAULT;
    wrapper.display = taffy::Display::Flex;
    wrapper.flex_direction = taffy::FlexDirection::Row;
    wrapper.flex_wrap = taffy::FlexWrap::Wrap;
    wrapper.align_items = Some(taffy::AlignItems::FlexStart);
    wrapper.justify_content = Some(match text_align {
        Some(crate::style_parser::TextAlignValue::Center) => taffy::JustifyContent::Center,
        Some(crate::style_parser::TextAlignValue::Right) => taffy::JustifyContent::FlexEnd,
        _ => taffy::JustifyContent::FlexStart,
    });
    wrapper.box_sizing = taffy::BoxSizing::BorderBox;
    wrapper
}

/// Parse a count attribute (`size`/`cols`/`rows`) with a
/// default and a hard cap (ADR-0073): missing/invalid
/// values take the HTML default, out-of-range values
/// clamp — a hostile `size="999999"` cannot mint a
/// gigantic box.
fn attr_count(
    attrs: &std::collections::HashMap<String, String>,
    name: &str,
    default: u32,
    max: u32,
) -> u32 {
    attrs
        .get(name)
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .map(|value| value.clamp(1, i64::from(max)) as u32)
        .unwrap_or(default)
}

/// Intrinsic *content* size of the form controls in
/// scope (ADR-0073), or `None` when the box sizes from
/// its children / the legacy leaf default. Deterministic
/// formula: label text uses the kerned pinned-font
/// measure (ADR-0078) so layout and paint agree;
/// `size`/`cols` keep the 0.55em average-char width:
///
/// - `button` (inline-level, empty): `0 x line-height`;
///   a button with text shrink-wraps that text through
///   the normal inline layout, and a block button fills
///   its container — neither needs an override.
/// - `input[type=submit|button]`: value text (submit
///   defaults to `"Submit"`) x line-height.
/// - text-like `input` (incl. password): `size` chars
///   (default 20, cap 200) x line-height. Value and
///   placeholder never change the width.
/// - `textarea`: `cols` chars (default 20, cap 200) x
///   `rows` lines (default 2, cap 100).
/// - `a[href]`: `None` — inline shrink-wrap of its text;
///   authored width/height stay ignored for non-replaced
///   inline boxes (existing rule in `build_node`).
///
/// Checkbox/radio are 16x16; select shrink-wraps its
/// longest option label plus the dropdown arrow
/// (ADR-0081, needs the document for options, so the
/// caller handles select separately). The caller adds
/// padding/border according to `box-sizing`, so the
/// border box is `content + padding + border` in both
/// modes; authored width/height always win per axis and
/// min/max still apply in taffy.
fn form_control_intrinsic_content_size(
    node: &dom_css::DomNode,
    res: &ResolvedStyle,
) -> Option<(f32, f32)> {
    let NodeKind::Element { tag, attrs } = &node.kind else {
        return None;
    };
    let char_w = res.font_size_px * 0.55;
    let line_h = res.font_size_px * res.parsed.line_height.unwrap_or(1.25);
    match tag.as_str() {
        "button" => {
            if node.children.is_empty() && res.parsed.display.is_inline_level() {
                Some((0.0, line_h))
            } else {
                None
            }
        }
        "input" => {
            let input_type = attrs
                .get("type")
                .map(|t| t.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "text".to_string());
            match input_type.as_str() {
                "submit" | "button" => {
                    let label = attrs.get("value").cloned().unwrap_or_else(|| {
                        if input_type == "submit" {
                            "Submit".to_string()
                        } else {
                            String::new()
                        }
                    });
                    let text_w = measure_text_width(&label, res.font_size_px);
                    Some((text_w, line_h))
                }
                "checkbox" | "radio" => Some((16.0, 16.0)),
                "hidden" => None,
                _ => {
                    let size = attr_count(attrs, "size", 20, 200);
                    Some((size as f32 * char_w, line_h))
                }
            }
        }
        "textarea" => {
            let cols = attr_count(attrs, "cols", 20, 200);
            let rows = attr_count(attrs, "rows", 2, 100);
            Some((cols as f32 * char_w, rows as f32 * line_h))
        }
        _ => None,
    }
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

        // 1b. Positioning context per node (PR3), computed
        // parent-first over the connected tree: containing
        // block (nearest positioned ancestor for absolute,
        // viewport for fixed), fixed/top-layer subtree
        // membership, and inline-level classification.
        // Orphans get parent-based defaults; they are never
        // painted or snapshotted.
        let is_top_layer_node = |id: DomNodeId| {
            matches!(&doc.get(id).kind,
                NodeKind::Element { tag, attrs } if tag == "dialog" && attrs.contains_key("open"))
        };
        let mut containing_block: Vec<Option<usize>> = vec![None; doc.nodes.len()];
        let mut in_fixed_subtree: Vec<bool> = vec![false; doc.nodes.len()];
        let mut is_inline_level_box: Vec<bool> = vec![false; doc.nodes.len()];
        let mut display_none_chain: Vec<bool> = vec![false; doc.nodes.len()];
        let mut parent_is_flex_box: Vec<bool> = vec![false; doc.nodes.len()];
        let mut connected: Vec<bool> = vec![false; doc.nodes.len()];
        // (id, nearest positioned ancestor, in fixed subtree,
        // parent is flex, display:none on chain)
        let mut walk: Vec<(DomNodeId, Option<usize>, bool, bool, bool)> =
            vec![(doc.root, None, false, false, false)];
        while let Some((id, nearest_positioned, parent_fixed, parent_is_flex, parent_dn)) =
            walk.pop()
        {
            if connected[id.0] {
                continue;
            }
            connected[id.0] = true;
            parent_is_flex_box[id.0] = parent_is_flex;
            let node = doc.get(id);
            let parsed = &resolved[id.0].parsed;
            let top_layer = is_top_layer_node(id);
            let fixed_subtree =
                parent_fixed || parsed.position == PositionValue::Fixed || top_layer;
            in_fixed_subtree[id.0] = fixed_subtree;
            display_none_chain[id.0] = parent_dn || display_none[id.0];
            containing_block[id.0] = match parsed.position {
                PositionValue::Absolute => Some(nearest_positioned.unwrap_or(doc.root.0)),
                PositionValue::Fixed => None,
                _ => node.parent.map(|parent| parent.0),
            };
            is_inline_level_box[id.0] = match &node.kind {
                NodeKind::Text(_) => true,
                NodeKind::Element { .. } => {
                    parsed.display.is_inline_level()
                        && !parent_is_flex
                        && !matches!(
                            parsed.position,
                            PositionValue::Absolute | PositionValue::Fixed
                        )
                }
                NodeKind::Document => false,
            };
            let next_nearest = if parsed.position != PositionValue::Static || top_layer {
                Some(id.0)
            } else {
                nearest_positioned
            };
            let self_is_flex = matches!(
                parsed.display,
                DisplayValue::Flex | DisplayValue::InlineFlex
            ) && !display_none[id.0];
            for &child in node.children.iter().rev() {
                walk.push((
                    child,
                    next_nearest,
                    fixed_subtree,
                    self_is_flex,
                    display_none_chain[id.0],
                ));
            }
        }
        for node in &doc.nodes {
            if !connected[node.id.0] {
                containing_block[node.id.0] = node.parent.map(|parent| parent.0);
                in_fixed_subtree[node.id.0] = resolved[node.id.0].parsed.position
                    == PositionValue::Fixed
                    || is_top_layer_node(node.id);
                display_none_chain[node.id.0] = display_none[node.id.0];
            }
        }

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
                            // Anonymous line container (see
                            // `anonymous_line_container_style` for
                            // why its box-sizing choice is inert).
                            let wrapper = anonymous_line_container_style(res.parsed.text_align);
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
            } else if let Some((content_w, content_h)) =
                form_control_intrinsic_content_size(node, res).or_else(|| {
                    // Select: longest option label + arrow
                    // room, one line high (ADR-0081).
                    if matches!(&node.kind, NodeKind::Element { tag, .. } if tag == "select") {
                        let label_w = doc
                            .select_options(dom_id)
                            .iter()
                            .map(|(_, label, _, _)| measure_text_width(label, res.font_size_px))
                            .fold(0.0f32, f32::max);
                        Some((
                            label_w + 28.0,
                            res.font_size_px * res.parsed.line_height.unwrap_or(1.25),
                        ))
                    } else {
                        None
                    }
                })
            {
                // Intrinsic form-control sizing (ADR-0073):
                // the CSS size written here is the content
                // size under `content-box` and content +
                // padding + border under `border-box` (the
                // UA default for controls), so the border
                // box is the documented formula in both
                // modes. Percentage padding cannot be
                // resolved before layout and contributes 0
                // to the formula; authored width/height
                // win per axis, min/max apply in taffy.
                let px = |spec: crate::style_parser::LengthSpec| match spec {
                    crate::style_parser::LengthSpec::Px(value) => value,
                    _ => 0.0,
                };
                let border = res.parsed.effective_border_width();
                let extra_w = px(res.parsed.padding[1])
                    + px(res.parsed.padding[3])
                    + px(border[1])
                    + px(border[3]);
                let extra_h = px(res.parsed.padding[0])
                    + px(res.parsed.padding[2])
                    + px(border[0])
                    + px(border[2]);
                let css_size = |content: f32, extra: f32| {
                    if res.parsed.box_sizing == crate::style_parser::BoxSizingValue::BorderBox {
                        content + extra
                    } else {
                        content
                    }
                };
                if res.parsed.width.is_none() {
                    style.size.width = taffy::Dimension::Length(css_size(content_w, extra_w));
                }
                if res.parsed.height.is_none() {
                    style.size.height = taffy::Dimension::Length(css_size(content_h, extra_h));
                }
            } else if children.is_empty() {
                // Legacy empty-leaf default for the controls
                // out of ADR-0073 scope (checkbox/radio/
                // select): 120x36 as a CSS width/height
                // value, so the element's own `box-sizing`
                // still applies (ADR-0071). Button/input/
                // textarea size intrinsically above; a link
                // shrink-wraps its text and an empty link
                // is honestly zero-area.
                let is_interactive = matches!(
                    node.role,
                    Some(SemanticRole::Checkbox | SemanticRole::Radio | SemanticRole::Select)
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

        // 3. Compute layout against the viewport. The
        // measure closure is shared by the static-position
        // probe pass and the final pass (below).
        let measure = |known: taffy::Size<Option<f32>>,
                       available: taffy::Size<taffy::AvailableSpace>,
                       _node_id: taffy::NodeId,
                       context: Option<&mut TextMeasure>,
                       _style: &taffy::Style| {
            let Some(ctx) = context else {
                return taffy::Size::ZERO;
            };
            // Real pinned-font advances + pair kerning
            // (ADR-0078), the same measure paint uses, so
            // intrinsic text width matches Chromium within
            // the oracle threshold instead of the old
            // 0.55em average-char estimate.
            let text_w = measure_text_width(&ctx.text, ctx.font_size_px);
            let line_h = ctx.font_size_px * ctx.line_height_mult;
            let avail_w = known.width.or(match available.width {
                taffy::AvailableSpace::Definite(w) => Some(w),
                // Min-content width is the widest single
                // character: the shared breaker (#102)
                // breaks over-wide words by character, so
                // a long word must not pin the leaf at its
                // unwrapped width (that kept layout at 2
                // lines while paint drew 5). Returning the
                // full unwrapped width would also stop
                // flex items from ever shrinking/wrapping.
                // Max-content stays unwrapped.
                taffy::AvailableSpace::MinContent => Some(
                    ctx.text
                        .chars()
                        .filter(|ch| !ch.is_whitespace())
                        .map(|ch| measure_text_width(&ch.to_string(), ctx.font_size_px))
                        .fold(0.0f32, f32::max),
                ),
                taffy::AvailableSpace::MaxContent => None,
            });
            match avail_w {
                Some(w) if w > 0.0 && (text_w > w || ctx.text.contains('\n')) => {
                    // The shared line breaker (#102): layout
                    // reserves exactly the lines raster
                    // paints, incl. long-word char breaks
                    // and paragraphs.
                    let lines = wrap_text_lines(&ctx.text, ctx.font_size_px, w).len() as f32;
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
        };
        let available = taffy::Size {
            width: taffy::AvailableSpace::Definite(viewport.width),
            height: taffy::AvailableSpace::Definite(viewport.height),
        };
        // Taffy 0.7 positions an absolutely positioned box
        // against its immediate parent's padding box
        // (characterization probe, PR3), not against the
        // CSS containing block (nearest positioned
        // ancestor's padding box; the viewport for fixed).
        // So abs/fixed taffy nodes are reparented onto
        // their containing block before the final layout:
        // inset, percentage size/inset, and both-insets
        // stretch then all resolve against the containing
        // block in the solver, with no manual geometry
        // correction. A probe pass first records the
        // static position of abs/fixed boxes with an auto
        // inset axis (taffy's static position in the DOM
        // parent is the CSS static position); step 4
        // restores that axis after reparenting, which
        // would otherwise anchor it to the containing
        // block. Boxes under `display: none` are not
        // reparented: they generate no box, and moving
        // them out could resurrect them in layout.
        let needs_static_probe = doc.nodes.iter().any(|node| {
            connected[node.id.0]
                && !display_none_chain[node.id.0]
                && matches!(
                    resolved[node.id.0].parsed.position,
                    PositionValue::Absolute | PositionValue::Fixed
                )
                && {
                    let inset = resolved[node.id.0].parsed.inset;
                    (inset[3].is_none() && inset[1].is_none())
                        || (inset[0].is_none() && inset[2].is_none())
                }
        });
        fn taffy_origin_of(
            taffy: &taffy::TaffyTree<TextMeasure>,
            mut id: taffy::NodeId,
        ) -> (f32, f32) {
            let (mut x, mut y) = (0.0, 0.0);
            loop {
                let layout = taffy.layout(id).copied().unwrap_or_default();
                x += layout.location.x;
                y += layout.location.y;
                match taffy.parent(id) {
                    Some(parent) => id = parent,
                    None => return (x, y),
                }
            }
        }
        let mut static_origin: Vec<Option<(f32, f32)>> = vec![None; doc.nodes.len()];
        if needs_static_probe {
            let _ = taffy.compute_layout_with_measure(root_taffy, available, measure);
            for node in &doc.nodes {
                if matches!(
                    resolved[node.id.0].parsed.position,
                    PositionValue::Absolute | PositionValue::Fixed
                ) {
                    if let Some(&tid) = dom_to_taffy.get(&node.id) {
                        static_origin[node.id.0] = Some(taffy_origin_of(&taffy, tid));
                    }
                }
            }
        }
        for node in &doc.nodes {
            let position = resolved[node.id.0].parsed.position;
            if !connected[node.id.0]
                || display_none_chain[node.id.0]
                || !matches!(position, PositionValue::Absolute | PositionValue::Fixed)
            {
                continue;
            }
            let Some(&tid) = dom_to_taffy.get(&node.id) else {
                continue;
            };
            let cb_dom = match position {
                PositionValue::Fixed => doc.root,
                _ => DomNodeId(containing_block[node.id.0].unwrap_or(doc.root.0)),
            };
            let Some(&cb_taffy) = dom_to_taffy.get(&cb_dom) else {
                continue;
            };
            if taffy.parent(tid) != Some(cb_taffy) {
                if let Some(parent) = taffy.parent(tid) {
                    let _ = taffy.remove_child(parent, tid);
                }
                let _ = taffy.add_child(cb_taffy, tid);
            }
        }
        let _ = taffy.compute_layout_with_measure(root_taffy, available, measure);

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
        // Per-node origin correction (PR3), parent-first:
        // abs/fixed boxes with an auto inset axis keep
        // their probe-pass static position on that axis
        // (reparenting anchored it to the containing
        // block); fixed and top-layer subtrees reset the
        // accumulated shift because their coordinates are
        // viewport space, not document space. In-flow
        // descendants inherit the shift so a corrected
        // ancestor carries its subtree with it.
        let mut origin_shift: Vec<(f32, f32)> = vec![(0.0, 0.0); doc.nodes.len()];
        let mut shift_walk: Vec<(DomNodeId, (f32, f32))> = vec![(doc.root, (0.0, 0.0))];
        let mut shift_seen: Vec<bool> = vec![false; doc.nodes.len()];
        while let Some((id, parent_shift)) = shift_walk.pop() {
            if shift_seen[id.0] {
                continue;
            }
            shift_seen[id.0] = true;
            let parsed = &resolved[id.0].parsed;
            let (ox, oy) = abs_origin[id.0];
            let shift = if id == doc.root {
                (0.0, 0.0)
            } else if is_top_layer_node(id) {
                // Established centred top-layer placement,
                // reached through the same fixed-subtree
                // rebase as `position: fixed` (children
                // inherit the shift and follow the dialog).
                ((viewport.width - 420.0).max(20.0) * 0.5 - ox, 120.0 - oy)
            } else if parsed.position == PositionValue::Fixed {
                let auto_axis = |auto: bool, static_pos: f32, parent: f32, origin: f32| {
                    if auto {
                        static_pos + parent - origin
                    } else {
                        0.0
                    }
                };
                match static_origin[id.0] {
                    Some((sx, sy)) => (
                        auto_axis(
                            parsed.inset[3].is_none() && parsed.inset[1].is_none(),
                            sx,
                            parent_shift.0,
                            ox,
                        ),
                        auto_axis(
                            parsed.inset[0].is_none() && parsed.inset[2].is_none(),
                            sy,
                            parent_shift.1,
                            oy,
                        ),
                    ),
                    None => (0.0, 0.0),
                }
            } else if parsed.position == PositionValue::Absolute {
                match static_origin[id.0] {
                    Some((sx, sy)) => (
                        parent_shift.0
                            + if parsed.inset[3].is_none() && parsed.inset[1].is_none() {
                                sx - ox
                            } else {
                                0.0
                            },
                        parent_shift.1
                            + if parsed.inset[0].is_none() && parsed.inset[2].is_none() {
                                sy - oy
                            } else {
                                0.0
                            },
                    ),
                    None => parent_shift,
                }
            } else {
                parent_shift
            };
            origin_shift[id.0] = shift;
            for &child in doc.get(id).children.iter().rev() {
                shift_walk.push((child, shift));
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
        // One accessible-name index for the whole
        // snapshot (Dot #126 r2), not a walk per node.
        let accessible_names = doc.accessible_names();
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

            let (
                raw_name,
                raw_href,
                interactive,
                disabled,
                in_top_layer,
                has_default_fill,
                is_replaced,
                aria_label,
                oracle_id,
            ) = match &node.kind {
                NodeKind::Document => (
                    String::new(),
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                ),
                NodeKind::Text(t) => (
                    t.clone(),
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                ),
                NodeKind::Element { tag, attrs } => {
                    // ADR-0090: one shared accessible
                    // name (snapshot == activation
                    // identity), not a local formula.
                    let name = accessible_names[node.id.0].clone();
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
                    // Effective disabled (ADR-0073): own
                    // attribute, aria-disabled, or a
                    // disabled fieldset ancestor.
                    let is_disabled = doc.is_disabled(node.id);
                    let top = tag == "dialog" && attrs.contains_key("open");
                    // Controls the display list paints with a
                    // default opaque fill (keep in step with
                    // `display_list`): a link has no fill, so
                    // it is not an opaque surface by itself.
                    let default_fill = matches!(
                        node.role,
                        Some(
                            SemanticRole::Button
                                | SemanticRole::TextInput { .. }
                                | SemanticRole::TextArea
                                | SemanticRole::Checkbox
                                | SemanticRole::Radio
                                | SemanticRole::Select
                        )
                    );
                    let replaced = matches!(tag.as_str(), "img" | "canvas" | "video");
                    // Oracle identity only (ADR-0071):
                    // sanitized here, at the one place the
                    // attribute is read, so no other
                    // attribute and no unsanitized value can
                    // reach `LayoutBox`.
                    let oracle = attrs
                        .get("data-oracle")
                        .and_then(|raw| sanitize_oracle_id(raw));
                    (
                        name,
                        href,
                        is_interactive,
                        is_disabled,
                        top,
                        default_fill,
                        replaced,
                        attrs.get("aria-label").cloned(),
                        oracle,
                    )
                }
            };

            let res = &resolved[node.id.0];
            let (shift_x, shift_y) = origin_shift[node.id.0];
            let border_box = if node.id == doc.root {
                viewport
            } else if in_top_layer {
                // Top-layer dialogs keep the established
                // centred 420x240 placement; the origin
                // arrives via the fixed-subtree shift above
                // so descendants follow the dialog.
                Rect {
                    x: abs_x + shift_x,
                    y: abs_y + shift_y,
                    width: 420.0,
                    height: 240.0,
                }
            } else {
                Rect {
                    x: abs_x + shift_x,
                    y: abs_y + shift_y,
                    width: layout.size.width,
                    height: layout.size.height,
                }
            };

            let style = ComputedVisualStyle {
                display_none: display_none[node.id.0],
                visibility_hidden: res.visibility_hidden,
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
            // Stacking-context creation for the supported
            // subset (PR3): root/top-layer, fixed/sticky
            // always, positioned with z-index, flex item
            // with z-index (even static), own opacity < 1,
            // and isolation: isolate. Ancestor opacity does
            // not contextualize ordinary descendants: the
            // effective (ancestor-multiplied) opacity stays
            // a visibility input only, so a positioned
            // descendant still competes with positioned
            // siblings inside the translucent ancestor's
            // context. Transform/filter are not parsed, so
            // they create no context here; adding those
            // properties must add rules here too.
            // Stack level resolves independently of context
            // creation: `z-index` applies only to positioned
            // boxes and static flex items. A static non-flex
            // box that creates a context via opacity or
            // isolation keeps stack level 0 (auto), so its
            // inapplicable authored z-index cannot sort it
            // above/below positioned siblings. The layout box
            // stores this resolved level, never the raw value.
            let stack_level = if position != PositionKind::Static || parent_is_flex_box[node.id.0] {
                res.parsed.z_index
            } else {
                None
            };
            let creates_stacking_context = node.id == doc.root
                || in_top_layer
                || matches!(position, PositionKind::Fixed | PositionKind::Sticky)
                || stack_level.is_some()
                || res.parsed.opacity.unwrap_or(1.0) < 1.0
                || res.parsed.isolation_isolate;

            // Paint defaults a real UA sheet would give:
            // headings bold, links underlined, unless CSS
            // said otherwise.
            let paint = PaintStyle {
                background_color: res.parsed.background_color,
                background_from_ua_seed: res.parsed.background_from_ua_seed,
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
            // Plain scroll containers get a synthetic
            // handle (see SYNTHETIC_SCROLL_AGENT_ID_BASE);
            // every other box keeps its document identity.
            let (agent_id, role, raw_name) = if node.role.is_none()
                && matches!(node.kind, NodeKind::Element { .. })
                && res.parsed.overflow.iter().any(|axis| axis.is_scrollable())
            {
                (
                    Some(AgentNodeId(
                        SYNTHETIC_SCROLL_AGENT_ID_BASE + node.id.0 as u32,
                    )),
                    Some(SemanticRole::GenericInteractive),
                    aria_label.unwrap_or_default(),
                )
            } else {
                (node.agent_id, node.role, raw_name)
            };
            // A textarea's initial value is its text
            // content (the parser stores no `value`
            // attribute for it); surface it as the value
            // so snapshot/paint agree before any typing
            // (ADR-0073). After typing, `node.value` wins.
            let raw_value = if matches!(
                &node.kind,
                NodeKind::Element { tag, .. } if tag == "select"
            ) {
                // Select value is derived from its options
                // (ADR-0081), never a bare value attribute.
                let v = doc.select_value(node.id);
                if v.is_empty() {
                    None
                } else {
                    Some(v)
                }
            } else {
                node.value.clone().or_else(|| {
                    if matches!(
                        &node.kind,
                        NodeKind::Element { tag, .. } if tag == "textarea"
                    ) {
                        let text = doc.inner_text(node.id);
                        if text.is_empty() {
                            None
                        } else {
                            Some(text)
                        }
                    } else {
                        None
                    }
                })
            };
            let (raw_form_action, raw_form_post_body_len, raw_form_post_field_len) =
                raw_form_submission(doc, node.id);
            boxes.push(LayoutBox {
                dom_node_id: Some(node.id),
                id: layout_id,
                parent: node.parent.map(|p| LayoutBoxId(p.0)),
                children: node.children.iter().map(|c| LayoutBoxId(c.0)).collect(),
                agent_id,
                role,
                raw_name,
                raw_value,
                placeholder: match &node.kind {
                    NodeKind::Element { attrs, .. } => attrs.get("placeholder").cloned(),
                    _ => None,
                },
                control_label: match &node.kind {
                    NodeKind::Element { tag, attrs } if tag == "input" => {
                        let input_type = attrs
                            .get("type")
                            .map(|t| t.trim().to_ascii_lowercase())
                            .unwrap_or_else(|| "text".to_string());
                        match input_type.as_str() {
                            "submit" => Some(
                                node.value
                                    .clone()
                                    .or_else(|| attrs.get("value").cloned())
                                    .unwrap_or_else(|| "Submit".to_string()),
                            ),
                            "button" => node.value.clone().or_else(|| attrs.get("value").cloned()),
                            _ => None,
                        }
                    }
                    NodeKind::Element { tag, .. } if tag == "select" => {
                        let label = doc.select_label(node.id);
                        if label.is_empty() {
                            None
                        } else {
                            Some(label)
                        }
                    }
                    _ => None,
                },
                raw_href,
                raw_form_action,
                raw_form_post_body_len,
                raw_form_post_field_len,
                interactive,
                disabled,
                readonly: doc.is_readonly(node.id),
                focused: node.focused,
                checked: node.checked,
                border_box,
                padding_box,
                content_box,
                border_widths,
                doc_order: doc_order[node.id.0],
                overflow: res.parsed.overflow,
                scroll_offset: (0.0, 0.0),
                max_scroll_offset: (0.0, 0.0),
                position,
                containing_block: containing_block[node.id.0].map(LayoutBoxId),
                in_fixed_subtree: in_fixed_subtree[node.id.0],
                is_inline_level: is_inline_level_box[node.id.0],
                sticky_top: None,
                z_index: stack_level,
                creates_stacking_context,
                in_top_layer,
                // PR4 (SPEC G12): visual occlusion and
                // pointer blocking are separate facts. A
                // plain overlay div with an opaque
                // background occludes; a transparent one
                // still blocks the click. Text alone is
                // not opaque (glyphs do not cover the box).
                paints_opaque_surface: {
                    // An authored background replaces the
                    // default control fill at paint time, so
                    // its alpha is the surface alpha; only a
                    // missing/transparent background falls
                    // back to the default-filled/replaced/
                    // top-layer surface.
                    let surface_alpha = match res.parsed.background_color {
                        Some(bg) if bg.a > 0.0 => bg.a,
                        _ if has_default_fill || is_replaced || in_top_layer => 1.0,
                        _ => 0.0,
                    };
                    surface_alpha * res.effective_opacity >= OPAQUE_SURFACE_MIN_ALPHA
                },
                blocks_pointer_events: !res.pointer_events_none
                    && !res.visibility_hidden
                    && !display_none[node.id.0],
                style,
                paint,
                is_text: matches!(node.kind, NodeKind::Text(_)),
                oracle_id,
            });
        }

        // Sticky thresholds resolve after boxes exist:
        // a percentage `top` is relative to the containing
        // block (parent) height.
        for index in 0..boxes.len() {
            if boxes[index].position != PositionKind::Sticky {
                continue;
            }
            let parent_height = boxes[index]
                .parent
                .map(|parent| boxes[parent.0].border_box.height)
                .unwrap_or(viewport.height);
            boxes[index].sticky_top = match resolved[index].parsed.inset[0] {
                Some(crate::style_parser::LengthSpec::Px(px)) => Some(px),
                Some(crate::style_parser::LengthSpec::Percent(frac)) => Some(frac * parent_height),
                Some(crate::style_parser::LengthSpec::Em(em)) => Some(em * 16.0),
                Some(crate::style_parser::LengthSpec::Rem(rem)) => Some(rem * 16.0),
                _ => None,
            };
        }

        // Scrollable-overflow extents (PR5), one bottom-up
        // pass over the connected tree. `extent[b]` is the
        // right/bottom edge of everything that contributes
        // to an ancestor's scrollable overflow through `b`:
        // a child that clips an axis caps that axis at its
        // border box; fixed/top-layer children contribute
        // nothing; an absolute child contributes through
        // its containing block (registered in `pending`),
        // not through the intermediate ancestors it escapes
        // — so a badge anchored outside a scroll container
        // does not inflate the container's scroll range,
        // while one anchored inside it does. Max offset is
        // content extent + end padding - padding box, per
        // scrollable axis (taffy's `scroll_width` drops the
        // end padding; the hand-computed extent does not).
        {
            let mut extent: Vec<(f32, f32)> = boxes
                .iter()
                .map(|b| {
                    (
                        b.border_box.x + b.border_box.width,
                        b.border_box.y + b.border_box.height,
                    )
                })
                .collect();
            let mut pending: Vec<Vec<(f32, f32)>> = vec![Vec::new(); boxes.len()];
            let mut order: Vec<usize> = Vec::new();
            let mut stack = vec![0usize];
            let mut seen = vec![false; boxes.len()];
            while let Some(idx) = stack.pop() {
                if seen[idx] {
                    continue;
                }
                seen[idx] = true;
                order.push(idx);
                for child in &boxes[idx].children {
                    stack.push(child.0);
                }
            }
            for &idx in order.iter().rev() {
                let b = &boxes[idx];
                if b.style.display_none {
                    continue;
                }
                let mut content_right = b.content_box.x + b.content_box.width;
                let mut content_bottom = b.content_box.y + b.content_box.height;
                for child_id in &b.children {
                    let child = &boxes[child_id.0];
                    if child.style.display_none
                        || child.in_top_layer
                        || child.position == PositionKind::Fixed
                    {
                        continue;
                    }
                    // Absolute children contribute via their
                    // containing block's pending list, unless
                    // this box is that containing block (then
                    // the direct contribution below is it).
                    if child.position == PositionKind::Absolute
                        && child.containing_block != Some(b.id)
                    {
                        continue;
                    }
                    let child_extent = extent[child_id.0];
                    let contrib_x = if child.overflow[0].clips() {
                        child.border_box.x + child.border_box.width
                    } else {
                        child_extent.0
                    };
                    let contrib_y = if child.overflow[1].clips() {
                        child.border_box.y + child.border_box.height
                    } else {
                        child_extent.1
                    };
                    content_right = content_right.max(contrib_x);
                    content_bottom = content_bottom.max(contrib_y);
                }
                for (right, bottom) in pending[idx].drain(..) {
                    content_right = content_right.max(right);
                    content_bottom = content_bottom.max(bottom);
                }
                extent[idx].0 = extent[idx].0.max(content_right);
                extent[idx].1 = extent[idx].1.max(content_bottom);
                let pad_right = (b.padding_box.x + b.padding_box.width)
                    - (b.content_box.x + b.content_box.width);
                let pad_bottom = (b.padding_box.y + b.padding_box.height)
                    - (b.content_box.y + b.content_box.height);
                let max_x = if b.overflow[0].is_scrollable() {
                    (content_right + pad_right - (b.padding_box.x + b.padding_box.width)).max(0.0)
                } else {
                    0.0
                };
                let max_y = if b.overflow[1].is_scrollable() {
                    (content_bottom + pad_bottom - (b.padding_box.y + b.padding_box.height))
                        .max(0.0)
                } else {
                    0.0
                };
                let registration = if b.position == PositionKind::Absolute {
                    b.containing_block
                        .filter(|cb| cb.0 < boxes.len() && *cb != b.id)
                        .map(|cb| {
                            let capped_x = if b.overflow[0].clips() {
                                b.border_box.x + b.border_box.width
                            } else {
                                extent[idx].0
                            };
                            let capped_y = if b.overflow[1].clips() {
                                b.border_box.y + b.border_box.height
                            } else {
                                extent[idx].1
                            };
                            (cb, capped_x, capped_y)
                        })
                } else {
                    None
                };
                boxes[idx].max_scroll_offset = (max_x, max_y);
                // Register this box's contribution with its
                // containing block when absolute: capped at
                // its own border box on axes it clips.
                if let Some((cb, capped_x, capped_y)) = registration {
                    pending[cb.0].push((capped_x, capped_y));
                }
            }
        }

        LayoutTree {
            root: LayoutBoxId(0),
            boxes,
            epoch,
            layout_epoch: ipc_proto::types::LayoutPaintEpoch(0),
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
        self.extract_impl(tree, epoch, url, raw_title, viewport, scroll_offset, opts)
            .0
    }

    /// [`SemanticExtractor::extract`] also returning the
    /// actionability work budget it spent, so tests can
    /// assert the bound directly instead of timing.
    #[allow(clippy::too_many_arguments)] // snapshot inputs are one extraction context
    fn extract_impl(
        &self,
        tree: &LayoutTree,
        epoch: DomEpoch,
        url: String,
        raw_title: &str,
        viewport: Rect,
        scroll_offset: (f32, f32),
        opts: ExtractOptions,
    ) -> (SemanticSnapshot, ActionabilityWorkBudget) {
        let paint_list = build_paint_list(tree, viewport, scroll_offset);

        let mut paint_index_by_box: HashMap<LayoutBoxId, usize> =
            HashMap::with_capacity(paint_list.len());
        for (idx, item) in paint_list.iter().enumerate() {
            paint_index_by_box.insert(item.box_id, idx);
        }

        let mut kept_nodes: Vec<SemanticNode> = Vec::new();
        let mut kept_agent_by_box: HashMap<LayoutBoxId, AgentNodeId> = HashMap::new();
        let mut has_opaque_canvas_or_webgl = false;
        // Interactive kept nodes awaiting budgeted
        // actionability verification after the traversal
        // (ADR-0068): (kept index, box, paint index,
        // opaque blocker id from visibility classification).
        // They start non-actionable and only a verified
        // check below may flip them.
        let mut pending_actionability: Vec<(usize, LayoutBoxId, usize, Option<AgentNodeId>)> =
            Vec::new();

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
            let paint_item = paint_list[paint_idx].clone();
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

            // Known-empty is distinct from unavailable: a
            // value-bearing control whose raw value is absent
            // or empty surfaces `Some("")` only when the
            // visual-honesty gate passes, so consumers can
            // assert emptiness strictly. A withheld value
            // (password, camouflaged/hidden, whitespace-only
            // normalization) stays `None` and can never
            // satisfy an empty-value assertion.
            let safe_value = match (&role, &b.raw_value) {
                (SemanticRole::TextInput { is_password: true }, _) => None,
                (
                    SemanticRole::TextInput { .. } | SemanticRole::TextArea | SemanticRole::Select,
                    raw,
                ) if raw.as_deref().is_none_or(str::is_empty) => {
                    check_visual_honesty(&b.style, bounds, occlusion.visibility, &self.taint_cfg)
                        .ok()
                        .map(|()| TaintedText::from_untrusted(String::new()))
                }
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

            if b.interactive {
                pending_actionability.push((
                    kept_nodes.len(),
                    box_id,
                    paint_idx,
                    occlusion.occluded_by,
                ));
            }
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
                // Placeholder until the budgeted
                // verification below: unverified entries
                // are non-actionable, never optimistic.
                actionable: false,
                occluded_by: None,
            });
        }

        // Actionability at the snapshot epoch (PR4),
        // bounded work (ADR-0068): `max_nodes` caps the
        // snapshot output, so it also caps this analysis —
        // the budget is derived from it, hit tests reuse
        // one spatial index over the paint list instead of
        // scanning it per interactive node, and targets
        // are verified in the order truncation values
        // them (visible, then partially occluded, then the
        // rest; document order within a tier) so an
        // offscreen tail cannot starve visible controls.
        // When the budget is exhausted the remaining
        // entries stay at their non-actionable placeholder
        // with no claimed blocker. A snapshot epoch that
        // does not match the layout epoch likewise fails
        // closed for every entry. `occluded_by` carries an
        // id only, never page text.
        let mut budget = ActionabilityWorkBudget::for_snapshot(opts.max_nodes);
        // No index or verification at all when nothing can
        // be verified: no interactive entries, a zero
        // budget, or a stale epoch (every entry then stays
        // at its non-actionable placeholder).
        let can_verify =
            !pending_actionability.is_empty() && budget.remaining() > 0 && epoch == tree.epoch;
        let hit_index = HitTestIndex::build(if can_verify { &paint_list } else { &[] }, viewport);
        let mut tiers: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (pending_idx, &(kept_idx, _, _, _)) in pending_actionability.iter().enumerate() {
            let node = &kept_nodes[kept_idx];
            let tier = match (node.disabled, node.visibility) {
                (false, VisibilityState::Visible) => 0,
                (false, VisibilityState::PartiallyOccluded) => 1,
                _ => 2,
            };
            tiers[tier].push(pending_idx);
        }
        for pending_idx in tiers.into_iter().flatten() {
            if !can_verify || budget.remaining() == 0 {
                break;
            }
            let (kept_idx, box_id, paint_idx, opaque_occluder) = pending_actionability[pending_idx];
            match check_actionability_budgeted(
                tree,
                &paint_list,
                &hit_index,
                &mut budget,
                epoch,
                box_id,
                paint_idx,
                viewport,
            ) {
                Actionability::Actionable { .. } => {
                    // Partially covered but clickable:
                    // still name the opaque blocker, by
                    // id, so policy/framing can show why
                    // confirmation is required.
                    kept_nodes[kept_idx].actionable = true;
                    kept_nodes[kept_idx].occluded_by = opaque_occluder;
                }
                Actionability::Occluded { by } => {
                    kept_nodes[kept_idx].occluded_by = by;
                }
                _ => {}
            }
        }

        if kept_nodes.len() > opts.max_nodes {
            truncate_preserving_interactive(&mut kept_nodes, opts.max_nodes);
        }

        (
            SemanticSnapshot {
                epoch,
                url,
                title: TaintedText::from_untrusted(raw_title.chars().take(256).collect()),
                viewport,
                scroll_offset,
                nodes: kept_nodes,
                has_opaque_canvas_or_webgl,
            },
            budget,
        )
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
            // Actionable interactive nodes survive
            // truncation first (PR4): a visible but
            // non-actionable target (transparent overlay)
            // is worth less snapshot budget than readable
            // text, because the agent cannot act on it.
            let tier = match (n.interactive, n.actionable, n.visibility) {
                (true, true, VisibilityState::Visible) => 0,
                (true, true, VisibilityState::PartiallyOccluded) => 1,
                (false, _, VisibilityState::Visible) => 2,
                (true, _, _) => 3,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taint_filter::TaintFilterConfig;

    fn viewport() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: 1280.0,
            height: 800.0,
        }
    }

    /// Extract a snapshot and also return the tree and
    /// the actionability budget spent, so work bounds are
    /// asserted on the counter, never on timing.
    fn extract_html(
        html: &str,
        max_nodes: usize,
    ) -> (SemanticSnapshot, ActionabilityWorkBudget, LayoutTree) {
        let doc = dom_css::Document::parse_simple_html("https://example.test", html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let extractor = SemanticExtractor::new(TaintFilterConfig::default());
        let (snapshot, budget) = extractor.extract_impl(
            &tree,
            DomEpoch(0),
            "https://example.test".to_string(),
            "test",
            viewport(),
            (0.0, 0.0),
            ExtractOptions {
                viewport_only: false,
                max_nodes,
            },
        );
        (snapshot, budget, tree)
    }

    #[test]
    fn snapshot_known_empty_value_is_distinct_from_unavailable() {
        let html = concat!(
            "<input type=\"text\" aria-label=\"Empty\" ",
            "style=\"display:block; width:200px; height:36px\">",
            "<input type=\"password\" aria-label=\"Secret\" ",
            "style=\"display:block; width:200px; height:36px\">",
            "<input type=\"text\" aria-label=\"Camouflaged\" value=\"populated\" ",
            "style=\"display:block; width:200px; height:36px; ",
            "color:#ffffff; background-color:#ffffff\">",
            "<input type=\"text\" aria-label=\"Camouflaged empty\" ",
            "style=\"display:block; width:200px; height:36px; ",
            "color:#ffffff; background-color:#ffffff\">",
            "<input type=\"text\" aria-label=\"Whitespace\" value=\" \" ",
            "style=\"display:block; width:200px; height:36px\">",
            "<textarea aria-label=\"Empty note\" ",
            "style=\"display:block; width:200px; height:60px\"></textarea>",
            "<textarea aria-label=\"Filled note\" ",
            "style=\"display:block; width:200px; height:60px\">note</textarea>",
            "<select aria-label=\"Empty plan\" ",
            "style=\"display:block; width:200px; height:36px\">",
            "<option value=\"\" selected>None</option></select>",
            "<select aria-label=\"Filled plan\" ",
            "style=\"display:block; width:200px; height:36px\">",
            "<option value=\"plus\" selected>Plus</option></select>",
        );
        let (snapshot, _, _) = extract_html(html, 64);
        let by_name = |name: &str| {
            snapshot
                .nodes
                .iter()
                .find(|n| n.name.as_untrusted_str() == name)
                .unwrap_or_else(|| panic!("node {name} in {snapshot:?}"))
        };
        assert_eq!(
            by_name("Empty")
                .value
                .as_ref()
                .map(|v| v.as_untrusted_str()),
            Some(""),
            "known-empty input surfaces Some(empty)"
        );
        assert_eq!(by_name("Secret").value, None, "password value withheld");
        // Withheld controls never surface a known-empty
        // value: they are dropped from the snapshot or
        // carry `None`, never `Some("")`.
        for (name, want) in [
            ("Empty note", Some("")),
            ("Filled note", Some("note")),
            ("Empty plan", Some("")),
            ("Filled plan", Some("plus")),
        ] {
            assert_eq!(
                by_name(name).value.as_ref().map(|v| v.as_untrusted_str()),
                want,
                "{name} known value contract"
            );
        }
        assert!(
            snapshot
                .nodes
                .iter()
                .find(|n| n.name.as_untrusted_str() == "Whitespace")
                .is_none_or(|n| n.value.is_none()),
            "whitespace-only value stays unavailable, not known-empty"
        );
        for name in ["Camouflaged", "Camouflaged empty"] {
            let node = snapshot
                .nodes
                .iter()
                .find(|n| n.name.as_untrusted_str() == name);
            assert!(
                node.is_none_or(|n| n.value.is_none()),
                "{name} withheld value must stay unavailable, got {node:?}"
            );
        }
    }

    #[test]
    fn snapshot_actionability_large_document_work_stays_within_budget() {
        // Ordinary large document: 800 stacked buttons,
        // far more interactive nodes than the snapshot may
        // output. Before the budget/index, actionability
        // scanned the paint list per interactive node
        // before truncation, so `max_nodes` did not bound
        // the analysis at all.
        let mut html = String::new();
        for i in 0..800 {
            html.push_str(&format!(
                "<button style=\"display:block; width:200px; height:40px\">Item {i}</button>"
            ));
        }
        let (snapshot, budget, tree) = extract_html(&html, 64);

        assert_eq!(snapshot.nodes.len(), 64, "output still capped by max_nodes");
        assert_eq!(
            budget.limit(),
            64 * crate::actionability::ACTIONABILITY_WORK_UNITS_PER_SNAPSHOT_NODE,
            "budget is derived from max_nodes"
        );
        assert!(
            budget.spent() <= budget.limit(),
            "spent {} exceeds limit {}",
            budget.spent(),
            budget.limit()
        );
        // The old per-node paint scan would have examined
        // on the order of interactive x paint items; the
        // indexed, budgeted analysis must stay far below
        // that product on an ordinary document.
        let paint_len = build_paint_list(&tree, viewport(), (0.0, 0.0)).len();
        let interactive = tree.boxes.iter().filter(|b| b.interactive).count();
        assert_eq!(interactive, 800);
        assert!(
            budget.spent() * 20 < interactive * paint_len,
            "spent {} is not far below interactive x paint ({} x {})",
            budget.spent(),
            interactive,
            paint_len
        );
        // Visible controls still verify and survive
        // truncation first: bounding the work must not
        // degrade an ordinary page to unverified.
        let actionable: Vec<_> = snapshot.nodes.iter().filter(|n| n.actionable).collect();
        assert!(
            actionable.len() >= 10,
            "visible buttons stay actionable, got {}",
            actionable.len()
        );
        assert!(
            actionable
                .iter()
                .all(|n| n.visibility == VisibilityState::Visible),
            "only visible targets are actionable"
        );
    }

    #[test]
    fn snapshot_actionability_budget_exhausted_entries_stay_non_actionable() {
        // 600 tiny visible buttons packed into one index
        // cell (a 128px-wide container): verifying even the first one would examine
        // more paint items than a 2-node snapshot budget
        // allows. The entries that survive truncation are
        // unverified and must stay non-actionable with no
        // claimed blocker.
        let mut html = String::from("<div style=\"width:128px\">");
        for i in 0..600 {
            html.push_str(&format!(
                "<button aria-label=\"B{i}\" style=\"width:4px; height:4px; padding:0; border:0\"></button>"
            ));
        }
        html.push_str("</div>");
        let (snapshot, budget, _tree) = extract_html(&html, 2);

        assert_eq!(
            budget.spent(),
            budget.limit(),
            "budget fully spent, never over"
        );
        assert_eq!(snapshot.nodes.len(), 2);
        assert!(
            snapshot.nodes.iter().all(|n| n.interactive),
            "kept entries are the interactive targets: {:?}",
            snapshot.nodes.iter().map(|n| n.role).collect::<Vec<_>>()
        );
        assert!(
            snapshot
                .nodes
                .iter()
                .all(|n| !n.actionable && n.occluded_by.is_none()),
            "unverified entries are non-actionable with no claimed blocker"
        );
    }

    #[test]
    fn anonymous_line_container_has_no_box_model_inputs() {
        // ADR-0071: the wrapper's BorderBox is inert only
        // while it carries no size/padding/border/margin. Pin
        // those fields so a future wrapper change cannot
        // silently alter inline children's box model.
        let style = anonymous_line_container_style(None);
        assert_eq!(style.box_sizing, taffy::BoxSizing::BorderBox);
        assert_eq!(style.size.width, taffy::Dimension::Auto);
        assert_eq!(style.size.height, taffy::Dimension::Auto);
        for side in [
            style.margin.top,
            style.margin.right,
            style.margin.bottom,
            style.margin.left,
        ] {
            assert_eq!(side, taffy::LengthPercentageAuto::Length(0.0));
        }
        for side in [
            style.padding.top,
            style.padding.right,
            style.padding.bottom,
            style.padding.left,
            style.border.top,
            style.border.right,
            style.border.bottom,
            style.border.left,
        ] {
            assert_eq!(side, taffy::LengthPercentage::Length(0.0));
        }
    }

    #[test]
    fn inline_padded_children_keep_content_box_geometry_in_line_container() {
        // Two inline-block spans inside the anonymous line
        // container: content-box width 100 + padding 20 +
        // border 4 = 124 each, second starts at x=124.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<div style=\"width:400px\"><span style=\"display:inline-block; width:100px; height:40px; padding:10px; border:2px solid #000000\"></span><span style=\"display:inline-block; width:100px; height:40px; padding:10px; border:2px solid #000000\"></span></div>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let mut spans: Vec<Rect> = tree
            .boxes
            .iter()
            .filter(|b| (b.border_box.width - 124.0).abs() < 0.01)
            .map(|b| b.border_box)
            .collect();
        spans.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
        assert_eq!(spans.len(), 2, "both spans laid out: {spans:?}");
        assert!((spans[0].x - 0.0).abs() < 0.01, "first at {spans:?}");
        assert!((spans[1].x - 124.0).abs() < 0.01, "second at {spans:?}");
        assert!((spans[0].height - 64.0).abs() < 0.01);
    }

    fn control_box(html: &str, role: SemanticRole) -> Rect {
        let doc = dom_css::Document::parse_simple_html("https://example.test", html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        tree.boxes
            .iter()
            .find(|b| b.role == Some(role))
            .expect("control box")
            .border_box
    }

    #[test]
    fn empty_button_intrinsic_size_same_border_box_in_both_box_sizing_modes() {
        // ADR-0073 replaces the ADR-0071 120x36 leaf
        // override for form controls: an empty inline
        // button is padding (20) + border (4) wide and
        // line-height (13.333*1.25) + padding + border
        // tall, identically under author content-box and
        // border-box — the formula is the border box.
        for mode in ["content-box", "border-box"] {
            let rect = control_box(
                &format!(
                    "<button style=\"padding:10px; border:2px solid #000000; box-sizing:{mode}\"></button>"
                ),
                SemanticRole::Button,
            );
            assert!((rect.width - 24.0).abs() < 0.51, "{mode} width {rect:?}");
            assert!(
                (rect.height - (13.333_334 * 1.25 + 24.0)).abs() < 0.51,
                "{mode} height {rect:?}"
            );
        }
    }

    #[test]
    fn form_control_intrinsic_sizing_is_deterministic() {
        // UA font 13.333px; size/cols char 0.55em =
        // 7.333px, button label is the kerned pinned-font
        // measure (ADR-0078). Taffy rounds layout to
        // integer px, hence the 0.51 tolerance.
        // line-height 16.667px (ADR-0073 formulas).
        let button = control_box("<button>Pay</button>", SemanticRole::Button);
        assert!((button.width - 38.0).abs() < 0.51, "button {button:?}");
        assert!((button.height - 20.667).abs() < 0.51, "button {button:?}");

        let input10 = control_box(
            "<input type=\"text\" size=\"10\">",
            SemanticRole::TextInput { is_password: false },
        );
        let input30 = control_box(
            "<input type=\"text\" size=\"30\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!((input10.width - 79.333).abs() < 0.51, "size10 {input10:?}");
        assert!((input30.width - 226.0).abs() < 0.51, "size30 {input30:?}");
        assert!(
            ((input30.width - input10.width) - 20.0 * 13.333_334 * 0.55).abs() < 0.51,
            "size delta is exactly 20 chars"
        );
        assert!((input10.height - 20.667).abs() < 0.51, "input {input10:?}");

        // Default size=20; value/placeholder never resize.
        let input_default = control_box(
            "<input type=\"text\" value=\"a very long value that must not resize the field\" placeholder=\"Name\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!(
            (input_default.width - 152.667).abs() < 0.51,
            "default {input_default:?}"
        );

        // size is capped at 200 chars.
        let input_capped = control_box(
            "<input type=\"text\" size=\"99999\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!(
            (input_capped.width - (200.0 * 13.333_334 * 0.55 + 6.0)).abs() < 0.51,
            "capped {input_capped:?}"
        );

        let textarea = control_box(
            "<textarea cols=\"10\" rows=\"3\">hello</textarea>",
            SemanticRole::TextArea,
        );
        assert!(
            (textarea.width - 79.333).abs() < 0.51,
            "textarea {textarea:?}"
        );
        assert!(
            (textarea.height - 56.0).abs() < 0.51,
            "textarea {textarea:?}"
        );

        // Submit label sizes the control; absent value
        // defaults to "Submit".
        let submit = control_box("<input type=\"submit\" value=\"Go\">", SemanticRole::Button);
        assert!((submit.width - 24.0).abs() < 0.51, "submit {submit:?}");
        let submit_default = control_box("<input type=\"submit\">", SemanticRole::Button);
        assert!(
            (submit_default.width - 53.0).abs() < 0.51,
            "submit default {submit_default:?}"
        );

        // Link shrink-wraps its text (16px inherited font).
        let link = control_box("<a href=\"/next\">Go</a>", SemanticRole::Link);
        assert!((link.width - 22.0).abs() < 0.51, "link {link:?}");
        assert!((link.height - 20.0).abs() < 0.51, "link {link:?}");
    }

    #[test]
    fn form_control_author_size_and_min_max_win_over_intrinsic() {
        let explicit = control_box(
            "<input type=\"text\" size=\"10\" style=\"width:50px; height:44px\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!((explicit.width - 50.0).abs() < 0.51, "{explicit:?}");
        assert!((explicit.height - 44.0).abs() < 0.51, "{explicit:?}");

        let min_clamped = control_box(
            "<input type=\"text\" size=\"10\" style=\"min-width:120px\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!((min_clamped.width - 120.0).abs() < 0.51, "{min_clamped:?}");

        let max_clamped = control_box(
            "<textarea cols=\"40\" rows=\"2\" style=\"max-width:100px\"></textarea>",
            SemanticRole::TextArea,
        );
        assert!((max_clamped.width - 100.0).abs() < 0.51, "{max_clamped:?}");

        // Author content-box + padding/border: the border
        // box is still content + padding + border.
        let content_box = control_box(
            "<input type=\"text\" size=\"10\" style=\"box-sizing:content-box; padding:10px; border:2px solid #000000\">",
            SemanticRole::TextInput { is_password: false },
        );
        assert!(
            (content_box.width - (10.0 * 13.333_334 * 0.55 + 24.0)).abs() < 0.51,
            "{content_box:?}"
        );
    }

    #[test]
    fn fieldset_disabled_propagates_with_legend_exception_and_readonly_flagged() {
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test",
            "<fieldset disabled><legend><button>Legend</button></legend>\
             <button>Inside</button><input type=\"text\" readonly>\
             <textarea readonly>note</textarea><a href=\"/x\">Link</a></fieldset>\
             <button disabled>Own</button>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let by_name = |name: &str| {
            tree.boxes
                .iter()
                .find(|b| b.raw_name.contains(name) && b.interactive)
                .unwrap_or_else(|| panic!("box {name}"))
        };
        assert!(!by_name("Legend").disabled, "first legend stays enabled");
        assert!(by_name("Inside").disabled, "fieldset disables button");
        assert!(by_name("Own").disabled, "own disabled attribute");
        assert!(!by_name("Link").disabled, "link is not a form control");
        let input = tree
            .boxes
            .iter()
            .find(|b| matches!(b.role, Some(SemanticRole::TextInput { .. })))
            .expect("input box");
        assert!(input.disabled && input.readonly, "input {input:?}");
        let textarea = tree
            .boxes
            .iter()
            .find(|b| b.role == Some(SemanticRole::TextArea))
            .expect("textarea box");
        assert!(
            textarea.disabled && textarea.readonly,
            "textarea {textarea:?}"
        );
        assert_eq!(
            textarea.raw_value.as_deref(),
            Some("note"),
            "textarea initial value is its text content"
        );
    }

    #[test]
    fn layout_retains_dom_identity_without_agent_identity() {
        let doc = Document::parse_simple_html("about:blank", "<div id='target'>Target</div>");
        let id = doc.get_element_by_id("target").unwrap();
        let tree = SemanticExtractor::layout_document(
            &doc,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        );
        let target = tree
            .boxes
            .iter()
            .find(|b| b.dom_node_id == Some(id))
            .unwrap();
        assert_eq!(target.agent_id, None);
    }

    #[test]
    fn oracle_id_is_carried_only_when_sanitized() {
        // Valid fixture id survives; uppercase/space and
        // overlong page-controlled values are dropped, not
        // truncated into a plausible-looking id.
        let long = "a".repeat(65);
        let html = format!(
            "<div data-oracle=\"good-id_1\" style=\"width:10px; height:10px\"></div>\
             <div data-oracle=\"Bad Id!\" style=\"width:10px; height:10px\"></div>\
             <div data-oracle=\"{long}\" style=\"width:10px; height:10px\"></div>"
        );
        let doc = dom_css::Document::parse_simple_html("https://example.test", &html);
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let ids: Vec<&str> = tree
            .boxes
            .iter()
            .filter_map(|b| b.oracle_id.as_deref())
            .collect();
        assert_eq!(ids, ["good-id_1"]);
    }
    #[test]
    fn form_action_only_for_submitting_nodes_of_get_forms() {
        // ADR-0082/0085: the snapshot destination
        // mirrors js_runtime Submit exactly — submit
        // controls and implicit-submission text
        // inputs/textareas of a form with an action;
        // GET exposes the final URL, POST the bare
        // action plus body length; action-less,
        // plain-button, and password nodes expose
        // nothing.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test/page",
            "<form action=\"/search\" method=\"get\">\
             <input type=\"text\" name=\"q\" value=\"a b\" aria-label=\"Query\">\
             <input type=\"password\" aria-label=\"Secret\">\
             <textarea aria-label=\"Note\"></textarea>\
             <button type=\"submit\">Go</button>\
             <button type=\"button\">Plain</button>\
             <input type=\"submit\" value=\"Send\">\
             </form>\
             <form action=\"/post\" method=\"post\">\
             <button type=\"submit\">Post</button>\
             </form>\
             <form method=\"get\">\
             <button type=\"submit\">NoAction</button>\
             </form>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let actions: Vec<Option<&str>> = tree
            .boxes
            .iter()
            .filter(|b| b.interactive)
            .map(|b| b.raw_form_action.as_deref())
            .collect();
        assert_eq!(
            actions,
            vec![
                Some("/search?q=a+b"),
                None,
                Some("/search?q=a+b"),
                Some("/search?q=a+b"),
                None,
                Some("/search?q=a+b"),
                Some("/post"),
                None,
            ],
            "interactive boxes in document order"
        );
        let body_lens: Vec<Option<usize>> = tree
            .boxes
            .iter()
            .filter(|b| b.interactive)
            .map(|b| b.raw_form_post_body_len)
            .collect();
        assert_eq!(
            body_lens,
            vec![None, None, None, None, None, None, Some(0), None],
            "only the POST submitter carries a body length"
        );
    }

    #[test]
    fn formenctype_override_exposes_nothing_and_post_field_len_exact() {
        // Dot #114 loop1 P2: a submitter carrying
        // formenctype exposes no destination/body
        // (policy must never approve the form's own
        // enctype in its place), and a POST field
        // exposes the encoded length of its own
        // submitted value so policy sizes a typed
        // replacement exactly.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test/page",
            "<form action=\"/post\" method=\"post\">\
             <input type=\"text\" name=\"q\" value=\"a b\" aria-label=\"Query\">\
             <button type=\"submit\">Send</button>\
             <button type=\"submit\" formenctype=\"multipart/form-data\">Upload</button>\
             </form>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let exposed: Vec<(Option<&str>, Option<usize>, Option<usize>)> = tree
            .boxes
            .iter()
            .filter(|b| b.interactive)
            .map(|b| {
                (
                    b.raw_form_action.as_deref(),
                    b.raw_form_post_body_len,
                    b.raw_form_post_field_len,
                )
            })
            .collect();
        assert_eq!(
            exposed,
            vec![
                // q=a+b: body 5, own value "a+b" is 3.
                (Some("/post"), Some(5), Some(3)),
                (Some("/post"), Some(5), None),
                (None, None, None),
            ],
            "interactive boxes in document order"
        );
    }

    #[test]
    fn disabled_default_button_exposes_no_implicit_submission() {
        // Dot #114 loop2 P2: with a disabled default
        // button the text field exposes NO form
        // destination/body (implicit Enter submits
        // nothing, so policy approves nothing), the
        // disabled button itself exposes nothing,
        // and the later enabled button still exposes
        // its explicit submission. A form with no
        // submit control still exposes the implicit
        // submission.
        let doc = dom_css::Document::parse_simple_html(
            "https://example.test/page",
            "<form action=\"/post\" method=\"post\">\
             <input type=\"text\" name=\"q\" value=\"1\" aria-label=\"Query\">\
             <button type=\"submit\" name=\"intent\" value=\"draft\" disabled>Save draft</button>\
             <button type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
             </form>\
             <form action=\"/bare\" method=\"post\">\
             <input type=\"text\" name=\"q\" value=\"1\" aria-label=\"Bare\">\
             </form>",
        );
        let tree = SemanticExtractor::layout_document(&doc, viewport());
        let exposed: Vec<(Option<&str>, Option<usize>)> = tree
            .boxes
            .iter()
            .filter(|b| b.interactive)
            .map(|b| (b.raw_form_action.as_deref(), b.raw_form_post_body_len))
            .collect();
        assert_eq!(
            exposed,
            vec![
                (None, None),
                (None, None),
                // q=1&intent=publish
                (Some("/post"), Some(18)),
                (Some("/bare"), Some(3)),
            ],
            "interactive boxes in document order"
        );
    }
}
