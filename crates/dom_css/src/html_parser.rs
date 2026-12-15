//! HTML parsing into the arena `Document` (PR #71).
//!
//! The hand-written tokenizer/tree-builder that used to live
//! here is replaced by html5ever (the Servo WHATWG HTML5
//! parser, MIT OR Apache-2.0) driving an `ArenaSink`
//! `TreeSink` that writes directly into the existing
//! `Document` arena, so `DomNodeId` / `AgentNodeId`
//! allocation and every downstream consumer are unchanged.
//! `Document::parse_simple_html` keeps its signature.
//!
//! Arena-mapping choices that preserve the semantics the
//! rest of the browser (and its tests) rely on:
//!
//! - Implicit `html`/`head`/`body`, void elements, character
//!   references (full WHATWG named table), foster parenting,
//!   and adoption-agency recovery now follow the spec.
//! - Text is buffered per insertion target and materialized
//!   trimmed, whitespace-only chunks dropped — the old
//!   parser's behavior, which `inner_text`/`textContent`
//!   joining (single-space between runs) assumes. Adjacent
//!   character data (split by entities or comments) is
//!   merged before trimming, so `a&amp;b` stays one run.
//! - `<script>` / `<style>` bodies are collected into
//!   `Document::scripts` / `Document::stylesheets` (trimmed,
//!   non-empty, document order) and `<title>` text into
//!   `Document::title`; none of them become DOM text nodes,
//!   as before. Raw text inside `<template>` contents is
//!   not collected (template contents are inert).
//! - Comments, processing instructions, and the doctype
//!   produce no arena-visible nodes, as before.
//! - `<template>` children go to a detached template-contents
//!   node (spec behavior), not into the connected tree.
//! - Scripting is disabled for tree construction, so
//!   `<noscript>` contents parse as DOM (the old behavior;
//!   the JS runtime still runs collected scripts itself).
//!
//! Hostile-input bounds (documented caps, never panics):
//! attached depth is capped at `MAX_HTML_DEPTH`, attached
//! nodes at `MAX_HTML_ATTACHED_NODES`, and total arena
//! allocation at `MAX_HTML_ARENA_NODES`. Subtrees past a cap
//! are dropped (left detached in the arena, or aliased to a
//! single dummy element past the arena cap) instead of
//! growing without bound or recursing — every walk in this
//! module is iterative. The depth cap also bounds the
//! recursive consumers (`inner_text`, layout) on parsed
//! trees. Input is fed to the parser in chunks and feeding
//! stops once a cap is exceeded by a margin, so tree
//! construction itself (whose scope checks are O(depth))
//! cannot be made quadratic by hostile nesting; the rest of
//! such a document is truncated, which only affects inputs
//! already past the caps.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::{ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{parse_document, Attribute, LocalName, Namespace, ParseOpts, QualName};

use crate::arena::{Document, DomNodeId, NodeKind};

/// Maximum attached tree depth (document root = 0, `html` = 1,
/// `body` = 2) produced by the parser. Deeper subtrees are
/// dropped. 512 matches the nesting limit browsers apply and
/// bounds recursive walks over parsed trees.
pub const MAX_HTML_DEPTH: usize = 512;

/// Maximum number of nodes the parser attaches to the tree.
/// Further nodes are left detached.
pub const MAX_HTML_ATTACHED_NODES: usize = 200_000;

/// Maximum total arena allocation during parsing (attached,
/// detached, dropped, comment, and text nodes). Past this,
/// element creation aliases one dummy element so hostile
/// input cannot grow the arena without bound.
pub const MAX_HTML_ARENA_NODES: usize = 250_000;

impl Document {
    /// Parse `html` into an arena `Document` with html5ever's
    /// WHATWG tree construction (PR #71; see the module docs
    /// for the arena mapping and hostile-input caps). The
    /// name and signature predate the html5ever swap and are
    /// kept for callers.
    pub fn parse_simple_html(url: impl Into<String>, html: &str) -> Self {
        let sink = ArenaSink::new(Document::new(url));
        let opts = ParseOpts {
            tree_builder: html5ever::tree_builder::TreeBuilderOpts {
                // <noscript> contents parse as DOM, as with the
                // old hand parser; collected scripts are run by
                // the JS runtime, not by the parser.
                scripting_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let over_limit = sink.over_limit.clone();
        let mut parser = parse_document(sink, opts);
        // Feed in chunks so feeding can stop once a hostile-
        // input cap is exceeded (see module docs); chunk
        // boundaries only need to be char boundaries, the
        // tokenizer buffers partial tags/entities itself.
        let mut rest = html;
        while !rest.is_empty() {
            if over_limit.get() {
                break;
            }
            let mut end = rest.len().min(8192);
            while end < rest.len() && !rest.is_char_boundary(end) {
                end += 1;
            }
            let (chunk, tail) = rest.split_at(end);
            parser.process(chunk.into());
            rest = tail;
        }
        let mut doc = parser.finish();
        // Autofocus (ADR-0073): the first connected,
        // enabled element carrying `autofocus` starts
        // focused, as in a browser. No focus event fires
        // for it here — page scripts run after parsing in
        // the renderer and observe the focused state.
        let autofocus = doc.nodes.iter().find_map(|node| match &node.kind {
            NodeKind::Element { attrs, .. }
                if attrs.contains_key("autofocus")
                    && doc.is_connected(node.id)
                    && !doc.is_disabled(node.id) =>
            {
                Some(node.id)
            }
            _ => None,
        });
        if let Some(id) = autofocus {
            for node in &mut doc.nodes {
                node.focused = node.id == id;
            }
        }
        doc
    }
}

/// Where buffered character data will be inserted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    ChildOf(DomNodeId),
    BeforeSibling(DomNodeId),
}

/// Raw-text/RCDATA elements whose text is diverted out of the
/// DOM, as with the old parser.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RawKind {
    Script,
    Style,
    Title,
}

struct SinkState {
    doc: Document,
    /// Qualified name per arena node (elements only), parallel
    /// to `doc.nodes`; the tree builder asks for it via
    /// `elem_name` for scope/adoption-agency checks.
    names: Vec<Option<QualName>>,
    /// Attached depth per arena node, parallel to `doc.nodes`.
    depth: Vec<usize>,
    /// Node was dropped by a cap (or is inside a dropped
    /// subtree) and must not be attached or collected from.
    dropped: Vec<bool>,
    /// Node lives inside `<template>` contents (inert).
    in_template: Vec<bool>,
    /// Comment/PI handles: allocated so the builder has a
    /// handle, never attached.
    inert: HashSet<usize>,
    template_contents: HashMap<usize, DomNodeId>,
    template_contents_ids: HashSet<usize>,
    /// Buffered character data, in arrival order.
    pending_text: Vec<(TextTarget, String)>,
    /// Diverted raw text per element, in creation order.
    raw_text: Vec<(DomNodeId, RawKind, String)>,
    raw_index: HashMap<usize, usize>,
    attached: usize,
    dummy: Option<DomNodeId>,
    /// Set when a cap is exceeded by a margin; the feeding
    /// loop in `parse_simple_html` stops at the next chunk.
    over_limit: Rc<Cell<bool>>,
}

impl SinkState {
    fn new(doc: Document, over_limit: Rc<Cell<bool>>) -> Self {
        let mut state = Self {
            doc,
            names: Vec::new(),
            depth: Vec::new(),
            dropped: Vec::new(),
            in_template: Vec::new(),
            inert: HashSet::new(),
            template_contents: HashMap::new(),
            template_contents_ids: HashSet::new(),
            pending_text: Vec::new(),
            raw_text: Vec::new(),
            raw_index: HashMap::new(),
            attached: 0,
            dummy: None,
            over_limit,
        };
        state.sync_side_tables();
        state
    }

    /// Extend the parallel side tables to cover every arena
    /// node (text nodes are created through `Document`
    /// methods that know nothing about them).
    fn sync_side_tables(&mut self) {
        let n = self.doc.nodes.len();
        self.names.resize_with(n, || None);
        self.depth.resize(n, 0);
        self.dropped.resize(n, false);
        self.in_template.resize(n, false);
    }

    fn arena_full(&self) -> bool {
        self.doc.nodes.len() >= MAX_HTML_ARENA_NODES
    }

    /// The single aliased element returned once the arena cap
    /// is hit. Its qualified name is rewritten per creation
    /// so `elem_name` stays as accurate as possible for the
    /// builder's stack checks; it is never attached.
    fn dummy_element(&mut self, name: QualName) -> DomNodeId {
        if let Some(dummy) = self.dummy {
            self.names[dummy.0] = Some(name);
            return dummy;
        }
        let tag = name.local.to_string();
        let id = self
            .doc
            .create_detached_element_with_attrs(tag, HashMap::new());
        self.sync_side_tables();
        self.names[id.0] = Some(name);
        self.dropped[id.0] = true;
        self.dummy = Some(id);
        id
    }

    fn tag_of(&self, id: DomNodeId) -> Option<&str> {
        match &self.doc.nodes[id.0].kind {
            NodeKind::Element { tag, .. } => Some(tag),
            _ => None,
        }
    }

    fn raw_kind_of(&self, id: DomNodeId) -> Option<RawKind> {
        match self.tag_of(id) {
            Some("script") => Some(RawKind::Script),
            Some("style") => Some(RawKind::Style),
            Some("title") => Some(RawKind::Title),
            _ => None,
        }
    }

    /// Buffer character data for `target`, merging with the
    /// previous buffer when it has the same target (adjacent
    /// runs split by entities/comments stay one text node).
    /// Raw-text element bodies are diverted instead.
    fn buffer_text(&mut self, target: TextTarget, text: &str) {
        if let TextTarget::ChildOf(parent) = target {
            if self.raw_kind_of(parent).is_some() {
                if let Some(&idx) = self.raw_index.get(&parent.0) {
                    self.raw_text[idx].2.push_str(text);
                }
                return;
            }
        }
        if let Some((last_target, buf)) = self.pending_text.last_mut() {
            if *last_target == target {
                buf.push_str(text);
                return;
            }
        }
        self.pending_text.push((target, text.to_string()));
    }

    /// Materialize buffered text as text nodes. Interior
    /// whitespace is kept; boundary whitespace collapses to
    /// a single leading / trailing space, and a
    /// whitespace-only chunk collapses to a single space
    /// node, so inline layout keeps the separation between
    /// adjacent inline elements (`<span>a</span> <span>b</span>`,
    /// Dot PR #79 P3) as well as between text and elements
    /// (`Hello <a>link</a> world`). Layout decides whether a
    /// separator space generates a box (between inline
    /// siblings) or not (run edges, between blocks, flex
    /// items); snapshot/inner-text normalization trims it
    /// back off. Called before every structural operation so
    /// text keeps its document position and `AgentNodeId`
    /// allocation order relative to following elements.
    fn flush_text(&mut self) {
        if self.pending_text.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_text);
        for (target, raw) in pending {
            let trimmed = raw.trim();
            if self.arena_full() {
                continue;
            }
            let text = if trimmed.is_empty() {
                // Whitespace-only separator: exactly one space.
                " ".to_string()
            } else {
                format!(
                    "{}{}{}",
                    if raw.starts_with(char::is_whitespace) {
                        " "
                    } else {
                        ""
                    },
                    trimmed,
                    if raw.ends_with(char::is_whitespace) {
                        " "
                    } else {
                        ""
                    }
                )
            };
            let text = text.as_str();
            let (parent, before) = match target {
                TextTarget::ChildOf(parent) => (parent, None),
                TextTarget::BeforeSibling(sibling) => match self.doc.nodes[sibling.0].parent {
                    Some(parent) => (parent, Some(sibling)),
                    None => continue,
                },
            };
            if self.dropped[parent.0] || self.depth[parent.0] + 1 > MAX_HTML_DEPTH {
                continue;
            }
            if self.attached >= MAX_HTML_ATTACHED_NODES {
                continue;
            }
            let text_id = self.doc.append_text(parent, text);
            self.sync_side_tables();
            self.depth[text_id.0] = self.depth[parent.0] + 1;
            self.in_template[text_id.0] = self.in_template[parent.0];
            self.attached += 1;
            if let Some(sibling) = before {
                // append_text put it last; move it before the
                // sibling it was foster-parented ahead of.
                let children = &mut self.doc.nodes[parent.0].children;
                if let Some(pos) = children.iter().position(|&c| c == text_id) {
                    children.remove(pos);
                }
                let at = children
                    .iter()
                    .position(|&c| c == sibling)
                    .unwrap_or(children.len());
                children.insert(at, text_id);
            }
        }
    }

    /// Iteratively set depth/dropped/in_template for a whole
    /// subtree and return its node count.
    fn set_subtree_state(
        &mut self,
        root: DomNodeId,
        depth: usize,
        dropped: bool,
        in_template: bool,
    ) -> usize {
        let mut count = 0;
        let mut stack = vec![(root, depth)];
        while let Some((id, d)) = stack.pop() {
            count += 1;
            self.depth[id.0] = d;
            self.dropped[id.0] = dropped;
            self.in_template[id.0] = in_template;
            for &child in &self.doc.nodes[id.0].children {
                stack.push((child, d + 1));
            }
        }
        count
    }

    fn detach(&mut self, id: DomNodeId) {
        if let Some(parent) = self.doc.nodes[id.0].parent.take() {
            self.doc.nodes[parent.0].children.retain(|&c| c != id);
        }
    }

    /// Attach `child` under `parent` (at the end, or before
    /// `before` when given), applying the hostile-input caps.
    /// A capped child is left detached and marked dropped,
    /// together with its existing subtree.
    fn attach(&mut self, parent: DomNodeId, child: DomNodeId, before: Option<DomNodeId>) {
        if self.inert.contains(&child.0) || child == self.doc.root {
            return;
        }
        self.detach(child);
        let child_depth = self.depth[parent.0] + 1;
        if self.dropped[parent.0]
            || child_depth > MAX_HTML_DEPTH
            || self.attached >= MAX_HTML_ATTACHED_NODES
        {
            if child_depth > MAX_HTML_DEPTH + 1024 || self.attached >= MAX_HTML_ATTACHED_NODES {
                self.over_limit.set(true);
            }
            let in_template = self.in_template[parent.0];
            self.set_subtree_state(child, child_depth, true, in_template);
            if let Some(&contents) = self.template_contents.get(&child.0) {
                self.set_subtree_state(contents, child_depth, true, true);
            }
            return;
        }
        let in_template =
            self.in_template[parent.0] || self.template_contents_ids.contains(&parent.0);
        let count = self.set_subtree_state(child, child_depth, false, in_template);
        self.attached += count;
        if let Some(&contents) = self.template_contents.get(&child.0) {
            self.set_subtree_state(contents, child_depth, false, true);
        }
        self.doc.nodes[child.0].parent = Some(parent);
        let children = &mut self.doc.nodes[parent.0].children;
        match before.and_then(|b| children.iter().position(|&c| c == b)) {
            Some(at) => children.insert(at, child),
            None => children.push(child),
        }
    }
}

/// Owned element name for `TreeSink::elem_name`: the arena
/// stores tag strings, so the name is cloned out of the
/// sink's side table (atoms clone cheaply).
#[derive(Debug)]
pub struct OwnedElemName {
    ns: Namespace,
    local: LocalName,
}

impl ElemName for OwnedElemName {
    fn ns(&self) -> &Namespace {
        &self.ns
    }
    fn local_name(&self) -> &LocalName {
        &self.local
    }
}

struct ArenaSink {
    state: RefCell<SinkState>,
    over_limit: Rc<Cell<bool>>,
}

impl ArenaSink {
    fn new(doc: Document) -> Self {
        let over_limit = Rc::new(Cell::new(false));
        Self {
            state: RefCell::new(SinkState::new(doc, over_limit.clone())),
            over_limit,
        }
    }
}

fn attrs_to_map(attrs: Vec<Attribute>) -> HashMap<String, String> {
    let mut map = HashMap::with_capacity(attrs.len());
    for attr in attrs {
        // Namespaced attributes keep their prefix
        // (`xlink:href`), as the old parser stored them;
        // duplicate attributes keep the first value (spec).
        let key = match &attr.name.prefix {
            Some(prefix) => format!("{}:{}", prefix, attr.name.local),
            None => attr.name.local.to_string(),
        };
        map.entry(key).or_insert_with(|| attr.value.to_string());
    }
    map
}

impl TreeSink for ArenaSink {
    type Handle = DomNodeId;
    type Output = Document;
    type ElemName<'a> = OwnedElemName;

    fn finish(self) -> Document {
        let mut state = self.state.into_inner();
        state.flush_text();
        // Diverted raw text, in element creation (document)
        // order. Dropped and template-inert elements do not
        // contribute scripts, stylesheets, or the title.
        let raw_text = std::mem::take(&mut state.raw_text);
        for (id, kind, raw) in raw_text {
            if state.dropped[id.0] || state.in_template[id.0] {
                continue;
            }
            let body = raw.trim();
            if body.is_empty() {
                continue;
            }
            match kind {
                RawKind::Script => state.doc.scripts.push(body.to_string()),
                RawKind::Style => state.doc.stylesheets.push(body.to_string()),
                // Last non-empty <title> wins, as with the old
                // parser (each title chunk overwrote the field).
                RawKind::Title => state.doc.title = body.to_string(),
            }
        }
        state.doc
    }

    fn parse_error(&self, _msg: std::borrow::Cow<'static, str>) {}

    fn get_document(&self) -> DomNodeId {
        self.state.borrow().doc.root
    }

    fn elem_name<'a>(&'a self, target: &'a DomNodeId) -> OwnedElemName {
        let state = self.state.borrow();
        match state.names.get(target.0).and_then(|n| n.as_ref()) {
            Some(name) => OwnedElemName {
                ns: name.ns.clone(),
                local: name.local.clone(),
            },
            // Root/comment handles: the builder only asks for
            // element names, but never panic on hostile input.
            None => OwnedElemName {
                ns: html5ever::ns!(html),
                local: LocalName::from("div"),
            },
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> DomNodeId {
        let mut state = self.state.borrow_mut();
        // Preceding text materializes first, so AgentNodeId
        // allocation stays in document order.
        state.flush_text();
        if state.arena_full() {
            state.over_limit.set(true);
            return state.dummy_element(name);
        }
        let tag = name.local.to_string();
        let raw_kind = match tag.as_str() {
            "script" => Some(RawKind::Script),
            "style" => Some(RawKind::Style),
            "title" => Some(RawKind::Title),
            _ => None,
        };
        let id = state
            .doc
            .create_detached_element_with_attrs(tag, attrs_to_map(attrs));
        state.sync_side_tables();
        state.names[id.0] = Some(name);
        if let Some(kind) = raw_kind {
            let raw_idx = state.raw_text.len();
            state.raw_index.insert(id.0, raw_idx);
            state.raw_text.push((id, kind, String::new()));
        }
        if flags.template && !state.arena_full() {
            // Template contents: a detached fragment node the
            // builder appends the template's children to.
            let contents = DomNodeId(state.doc.nodes.len());
            state.doc.nodes.push(crate::arena::DomNode {
                id: contents,
                parent: None,
                children: Vec::new(),
                kind: NodeKind::Document,
                agent_id: None,
                role: None,
                value: None,
                checked: None,
                selected_option: None,
                focused: false,
            });
            state.sync_side_tables();
            state.in_template[contents.0] = true;
            state.template_contents.insert(id.0, contents);
            state.template_contents_ids.insert(contents.0);
        }
        id
    }

    fn create_comment(&self, _text: html5ever::tendril::StrTendril) -> DomNodeId {
        self.create_inert()
    }

    fn create_pi(
        &self,
        _target: html5ever::tendril::StrTendril,
        _data: html5ever::tendril::StrTendril,
    ) -> DomNodeId {
        self.create_inert()
    }

    fn append(&self, parent: &DomNodeId, child: NodeOrText<DomNodeId>) {
        let mut state = self.state.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                state.buffer_text(TextTarget::ChildOf(*parent), &text);
            }
            NodeOrText::AppendNode(node) => {
                state.flush_text();
                state.attach(*parent, node, None);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &DomNodeId,
        prev_element: &DomNodeId,
        child: NodeOrText<DomNodeId>,
    ) {
        let has_parent = self.state.borrow().doc.nodes[element.0].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: html5ever::tendril::StrTendril,
        _public_id: html5ever::tendril::StrTendril,
        _system_id: html5ever::tendril::StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &DomNodeId) -> DomNodeId {
        let state = self.state.borrow();
        state
            .template_contents
            .get(&target.0)
            .copied()
            .unwrap_or(*target)
    }

    fn same_node(&self, x: &DomNodeId, y: &DomNodeId) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &DomNodeId, new_node: NodeOrText<DomNodeId>) {
        let mut state = self.state.borrow_mut();
        match new_node {
            NodeOrText::AppendText(text) => {
                state.buffer_text(TextTarget::BeforeSibling(*sibling), &text);
            }
            NodeOrText::AppendNode(node) => {
                state.flush_text();
                match state.doc.nodes[sibling.0].parent {
                    Some(parent) => state.attach(parent, node, Some(*sibling)),
                    None => {
                        // Sibling is detached (e.g. dropped by a
                        // cap): the new node drops with it.
                        let depth = state.depth[sibling.0];
                        let in_template = state.in_template[sibling.0];
                        state.set_subtree_state(node, depth, true, in_template);
                    }
                }
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &DomNodeId, attrs: Vec<Attribute>) {
        let mut state = self.state.borrow_mut();
        if state.inert.contains(&target.0) {
            return;
        }
        let mut changed = false;
        if let NodeKind::Element {
            attrs: existing, ..
        } = &mut state.doc.nodes[target.0].kind
        {
            for (key, value) in attrs_to_map(attrs) {
                if let std::collections::hash_map::Entry::Vacant(e) = existing.entry(key) {
                    e.insert(value);
                    changed = true;
                }
            }
        }
        if changed {
            state.doc.refresh_element_state(*target);
        }
    }

    fn remove_from_parent(&self, target: &DomNodeId) {
        let mut state = self.state.borrow_mut();
        state.flush_text();
        state.detach(*target);
    }

    fn reparent_children(&self, node: &DomNodeId, new_parent: &DomNodeId) {
        let mut state = self.state.borrow_mut();
        state.flush_text();
        let children = std::mem::take(&mut state.doc.nodes[node.0].children);
        for child in children {
            state.doc.nodes[child.0].parent = None;
            state.attach(*new_parent, child, None);
        }
    }
}

impl ArenaSink {
    /// Comment/PI handle: an empty detached text node that is
    /// never attached, so comments stay invisible exactly as
    /// with the old parser.
    fn create_inert(&self) -> DomNodeId {
        let mut state = self.state.borrow_mut();
        if state.arena_full() {
            if let Some(dummy) = state.dummy {
                return dummy;
            }
        }
        let id = DomNodeId(state.doc.nodes.len());
        state.doc.nodes.push(crate::arena::DomNode {
            id,
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Text(String::new()),
            agent_id: None,
            role: None,
            value: None,
            checked: None,
            selected_option: None,
            focused: false,
        });
        state.sync_side_tables();
        state.inert.insert(id.0);
        id
    }
}
