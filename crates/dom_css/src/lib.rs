use std::collections::HashMap;
use ipc_proto::types::{AgentNodeId, SemanticRole};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DomNodeId(pub usize);

#[derive(Debug, Clone)]
pub enum NodeKind {
    Document,
    Element {
        tag: String,
        attrs: HashMap<String, String>,
    },
    Text(String),
}

#[derive(Debug, Clone)]
pub struct DomNode {
    pub id: DomNodeId,
    pub parent: Option<DomNodeId>,
    pub children: Vec<DomNodeId>,
    pub kind: NodeKind,
    /// Stable handle monotonically assigned to interactive or semantically meaningful nodes.
    pub agent_id: Option<AgentNodeId>,
    pub role: Option<SemanticRole>,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub focused: bool,
}

/// Arena-backed DOM document with monotonic `AgentNodeId` allocation.
pub struct Document {
    pub url: String,
    pub title: String,
    /// Whether the title text has been materialized into the
    /// `<title>` element by a DOM edit (`set_document_title` or
    /// `set_text_content` on the title element). Parsed titles live
    /// only in the `title` field (no text node, like script/style
    /// bodies), so `document_title` falls back to the field only
    /// while this is false — an explicitly cleared title must read
    /// back empty, not resurrect the parsed value (PR #33 P2).
    title_materialized: bool,
    pub root: DomNodeId,
    pub nodes: Vec<DomNode>,
    /// Inline `<script>` bodies collected during parsing, in document order.
    /// Script text is never added as visible DOM text nodes.
    pub scripts: Vec<String>,
    /// `<style>` bodies collected during parsing, in document order.
    /// Style text is never added as visible DOM text nodes; the layout
    /// cascade (`layout::style_parser::Stylesheet`) parses them instead.
    pub stylesheets: Vec<String>,
    next_agent_id: u32,
    agent_index: HashMap<AgentNodeId, DomNodeId>,
}

impl Document {
    pub fn new(url: impl Into<String>) -> Self {
        let root_node = DomNode {
            id: DomNodeId(0),
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Document,
            agent_id: None,
            role: Some(SemanticRole::Document),
            value: None,
            checked: None,
            focused: false,
        };
        Self {
            url: url.into(),
            title: String::new(),
            title_materialized: false,
            root: DomNodeId(0),
            nodes: vec![root_node],
            scripts: Vec::new(),
            stylesheets: Vec::new(),
            next_agent_id: 1,
            agent_index: HashMap::new(),
        }
    }

    pub fn get(&self, id: DomNodeId) -> &DomNode {
        &self.nodes[id.0]
    }

    pub fn get_mut(&mut self, id: DomNodeId) -> &mut DomNode {
        &mut self.nodes[id.0]
    }

    pub fn lookup_agent_node(&self, id: AgentNodeId) -> Option<DomNodeId> {
        self.agent_index.get(&id).copied()
    }

    /// Finds the first element whose `id` attribute equals `id`,
    /// traversing depth-first from `self.root` only. Detached or
    /// removed nodes live on in the arena but are unreachable from
    /// the root, so they are never returned (the Task 17 quirk where
    /// the old arena scan still found removed nodes).
    pub fn get_element_by_id(&self, id: &str) -> Option<DomNodeId> {
        self.find_connected(|n| match &n.kind {
            NodeKind::Element { attrs, .. } => {
                attrs.get("id").map(|v| v.as_str()) == Some(id)
            }
            _ => false,
        })
    }

    /// Depth-first pre-order traversal from `self.root` (document
    /// order), returning the first node matching `pred`. Only nodes
    /// connected to the tree are visited.
    fn find_connected<F: Fn(&DomNode) -> bool>(&self, pred: F) -> Option<DomNodeId> {
        let mut stack = vec![self.root];
        while let Some(cur) = stack.pop() {
            if pred(&self.nodes[cur.0]) {
                return Some(cur);
            }
            // Push children reversed so they pop in document order.
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// Simple `querySelector`: `#id`, `.class`, or a tag name
    /// (case-insensitive), matched in document order from the root.
    /// Returns `None` cleanly for empty selectors and for unsupported
    /// complex selectors (descendant/combinator/attribute/pseudo).
    /// `tag.class` is NOT supported (it parses to `None`, as before);
    /// the grammar is exactly what this parser accepts, and
    /// `query_selector_all` shares it (Task 25).
    pub fn query_selector(&self, selector: &str) -> Option<DomNodeId> {
        let parsed = parse_simple_selector(selector)?;
        self.find_connected(|n| matches_simple_selector(n, &parsed))
    }

    /// All connected nodes matching `selector`, in document tree order
    /// (pre-order traversal from the root). Returns an empty vec for
    /// empty/invalid selectors and when nothing matches — never an
    /// error. Detached nodes are never returned: the walk starts at
    /// the root, so only connected nodes are visited (Task 25).
    pub fn query_selector_all(&self, selector: &str) -> Vec<DomNodeId> {
        let Some(parsed) = parse_simple_selector(selector) else {
            return Vec::new();
        };
        self.collect_connected(|n| matches_simple_selector(n, &parsed))
    }

    /// First descendant of `root` matching `selector`, in document
    /// order. The root itself is never matched (subtree-scoped
    /// `element.querySelector`, Task 25). Returns `None` for an
    /// out-of-range root, empty/invalid selectors, and no match.
    pub fn query_selector_within(
        &self,
        root: DomNodeId,
        selector: &str,
    ) -> Option<DomNodeId> {
        let parsed = parse_simple_selector(selector)?;
        self.find_within(root, |n| matches_simple_selector(n, &parsed))
    }

    /// All descendants of `root` matching `selector`, in document
    /// order (the root itself excluded). Empty vec for out-of-range
    /// roots, empty/invalid selectors, and no match (Task 25).
    pub fn query_selector_all_within(
        &self,
        root: DomNodeId,
        selector: &str,
    ) -> Vec<DomNodeId> {
        let Some(parsed) = parse_simple_selector(selector) else {
            return Vec::new();
        };
        self.collect_within(root, |n| matches_simple_selector(n, &parsed))
    }

    /// All descendant element nodes under `root` (not including
    /// `root` itself, per the DOM standard) in document order
    /// (depth-first pre-order) whose tag name matches `tag` (ASCII
    /// case-insensitive; `"*"` matches all element nodes, never
    /// text nodes). Empty vec when `tag` is empty, `root` is
    /// out-of-range, or `root` is detached (`!is_connected`,
    /// Task 27 contract). The walk is bounded by the arena size,
    /// so a corrupted children cycle can never loop forever
    /// (Task 36). Tags are stored lowercase by the parser, so the
    /// comparison is case-insensitive against the caller's tag.
    pub fn get_elements_by_tag_name(&self, root: DomNodeId, tag: &str) -> Vec<DomNodeId> {
        if tag.is_empty() || !self.is_connected(root) {
            return Vec::new();
        }
        let wildcard = tag == "*";
        self.collect_within_bounded(root, |n| match &n.kind {
            NodeKind::Element { tag: node_tag, .. } => {
                wildcard || node_tag.eq_ignore_ascii_case(tag)
            }
            _ => false,
        })
    }

    /// All descendant element nodes under `root` (not including
    /// `root` itself) in document order whose `"class"` attribute
    /// contains every class token from ASCII-whitespace-splitting
    /// `class_names` (exact, case-sensitive token matching — not
    /// substring, so `class="item2"` never matches `"item"`).
    /// Empty vec when `class_names` is empty or only whitespace,
    /// `root` is out-of-range, or `root` is detached
    /// (`!is_connected`, Task 27 contract). The walk is bounded
    /// by the arena size, so a corrupted children cycle can never
    /// loop forever (Task 36).
    pub fn get_elements_by_class_name(
        &self,
        root: DomNodeId,
        class_names: &str,
    ) -> Vec<DomNodeId> {
        let wanted: Vec<&str> = class_names.split_ascii_whitespace().collect();
        if wanted.is_empty() || !self.is_connected(root) {
            return Vec::new();
        }
        self.collect_within_bounded(root, |n| match &n.kind {
            NodeKind::Element { attrs, .. } => {
                let Some(class) = attrs.get("class") else {
                    return false;
                };
                let present: Vec<&str> = class.split_ascii_whitespace().collect();
                wanted.iter().all(|w| present.iter().any(|p| p == w))
            }
            _ => false,
        })
    }

    /// Whether connected node `id` matches `selector` in the existing
    /// `SimpleSelector` grammar (`#id`, `.class`, tag). Returns
    /// `false` for invalid/empty selectors, out-of-range ids, and
    /// disconnected nodes (Task 26). Reuses `parse_simple_selector`
    /// / `matches_simple_selector`; the grammar is not expanded.
    pub fn matches_selector(&self, id: DomNodeId, selector: &str) -> bool {
        let Some(parsed) = parse_simple_selector(selector) else {
            return false;
        };
        if !self.is_connected(id) {
            return false;
        }
        matches_simple_selector(&self.nodes[id.0], &parsed)
    }

    /// First node on `id`'s own ancestor chain (starting at `id`
    /// itself) matching `selector`, or `None` when nothing matches,
    /// `id` is disconnected/out-of-range, or the selector is
    /// empty/invalid (Task 26). The walk is capped at the arena
    /// size, so a corrupted parent cycle can never loop forever.
    pub fn closest(&self, id: DomNodeId, selector: &str) -> Option<DomNodeId> {
        let Some(parsed) = parse_simple_selector(selector) else {
            return None;
        };
        if !self.is_connected(id) {
            return None;
        }
        let mut cur = id;
        for _ in 0..=self.nodes.len() {
            if matches_simple_selector(&self.nodes[cur.0], &parsed) {
                return Some(cur);
            }
            match self.nodes[cur.0].parent {
                Some(parent) => cur = parent,
                None => return None,
            }
        }
        None
    }

    /// The parent of `id`, but only when that parent is an element
    /// node — `None` when `id` is invalid or disconnected, has no
    /// parent, or its parent is the document node (or a text node)
    /// (Task 27). A top-level element whose parent is the document
    /// node therefore returns `None`, never the document itself.
    /// The parent index is range-checked, so a corrupted parent
    /// link can never panic.
    pub fn parent_element(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        let parent = self.nodes[id.0].parent?;
        if parent.0 >= self.nodes.len() {
            return None;
        }
        match self.nodes[parent.0].kind {
            NodeKind::Element { .. } => Some(parent),
            _ => None,
        }
    }

    /// Direct element children of `id`, in DOM order — text nodes
    /// are skipped (Task 27). Empty vec when `id` is invalid or
    /// disconnected, so a detached subtree never leaks its tree
    /// relations. Child indices are range-checked, so a corrupted
    /// children list can never panic.
    pub fn element_children(&self, id: DomNodeId) -> Vec<DomNodeId> {
        if !self.is_connected(id) {
            return Vec::new();
        }
        self.nodes[id.0]
            .children
            .iter()
            .copied()
            .filter(|&child| {
                child.0 < self.nodes.len()
                    && matches!(self.nodes[child.0].kind, NodeKind::Element { .. })
            })
            .collect()
    }

    /// Next element sibling of `id`, skipping text nodes (Task 27).
    /// `None` when `id` is invalid or disconnected, has no parent,
    /// or is the last element child. The parent index is
    /// range-checked, so a corrupted parent link can never panic.
    pub fn next_element_sibling(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        let parent = self.nodes[id.0].parent?;
        if parent.0 >= self.nodes.len() {
            return None;
        }
        let mut seen_self = false;
        for &child in &self.nodes[parent.0].children {
            if seen_self
                && child.0 < self.nodes.len()
                && matches!(self.nodes[child.0].kind, NodeKind::Element { .. })
            {
                return Some(child);
            }
            if child == id {
                seen_self = true;
            }
        }
        None
    }

    /// Previous element sibling of `id`, skipping text nodes (Task
    /// 27). `None` when `id` is invalid or disconnected, has no
    /// parent, or is the first element child. The parent index is
    /// range-checked, so a corrupted parent link can never panic.
    pub fn previous_element_sibling(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        let parent = self.nodes[id.0].parent?;
        if parent.0 >= self.nodes.len() {
            return None;
        }
        let mut prev = None;
        for &child in &self.nodes[parent.0].children {
            if child == id {
                return prev;
            }
            if child.0 < self.nodes.len()
                && matches!(self.nodes[child.0].kind, NodeKind::Element { .. })
            {
                prev = Some(child);
            }
        }
        None
    }

    /// Next sibling of `id` in the parent's RAW children list,
    /// including text nodes (Task 45) — unlike
    /// `next_element_sibling` (Task 27), which skips text nodes.
    /// `None` when `id` is out-of-range, not an element,
    /// disconnected, has no parent, or is already the last child.
    /// The parent index is range-checked, so a corrupted parent
    /// link can never panic.
    pub fn next_sibling(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return None;
        }
        let parent = self.nodes[id.0].parent?;
        if parent.0 >= self.nodes.len() {
            return None;
        }
        let mut seen_self = false;
        for &child in &self.nodes[parent.0].children {
            if seen_self && child.0 < self.nodes.len() {
                return Some(child);
            }
            if child == id {
                seen_self = true;
            }
        }
        None
    }

    /// Previous sibling of `id` in the parent's RAW children list,
    /// including text nodes (Task 45) — unlike
    /// `previous_element_sibling` (Task 27), which skips text
    /// nodes. `None` when `id` is out-of-range, not an element,
    /// disconnected, has no parent, or is already the first child.
    /// The parent index is range-checked, so a corrupted parent
    /// link can never panic.
    pub fn previous_sibling(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return None;
        }
        let parent = self.nodes[id.0].parent?;
        if parent.0 >= self.nodes.len() {
            return None;
        }
        let mut prev = None;
        for &child in &self.nodes[parent.0].children {
            if child == id {
                return prev;
            }
            if child.0 < self.nodes.len() {
                prev = Some(child);
            }
        }
        None
    }

    /// Whether connected node `target` is `ancestor` itself or a
    /// descendant of it (Task 31). `false` when either id is
    /// out-of-range or disconnected, so a detached subtree never
    /// leaks its tree relations (Task 27 contract). The parent-chain
    /// walk is capped at the arena size and the parent index is
    /// range-checked, so a corrupted parent cycle can never loop
    /// forever or panic.
    pub fn contains(&self, ancestor: DomNodeId, target: DomNodeId) -> bool {
        if !self.is_connected(ancestor) || !self.is_connected(target) {
            return false;
        }
        let mut cur = target;
        for _ in 0..=self.nodes.len() {
            if cur == ancestor {
                return true;
            }
            let Some(parent) = self.nodes[cur.0].parent else {
                return false;
            };
            if parent.0 >= self.nodes.len() {
                return false;
            }
            cur = parent;
        }
        false
    }

    /// First direct child of `id` that is an element node, skipping
    /// text nodes at the start (Task 31). `None` when `id` is
    /// out-of-range, detached (`!is_connected`), or has no element
    /// child. Child indices are range-checked, so a corrupted
    /// children list can never panic.
    pub fn first_element_child(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        self.nodes[id.0].children.iter().copied().find(|&child| {
            child.0 < self.nodes.len()
                && matches!(self.nodes[child.0].kind, NodeKind::Element { .. })
        })
    }

    /// Last direct child of `id` that is an element node, skipping
    /// text nodes at the end (Task 31). `None` when `id` is
    /// out-of-range, detached (`!is_connected`), or has no element
    /// child. Child indices are range-checked, so a corrupted
    /// children list can never panic.
    pub fn last_element_child(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        self.nodes[id.0]
            .children
            .iter()
            .rev()
            .copied()
            .find(|&child| {
                child.0 < self.nodes.len()
                    && matches!(self.nodes[child.0].kind, NodeKind::Element { .. })
            })
    }

    /// First direct child of `id` in the RAW children list,
    /// including text nodes (Task 45) — unlike
    /// `first_element_child` (Task 31), which skips leading text
    /// nodes. `None` when `id` is out-of-range, not an element,
    /// detached (`!is_connected`), or has no child. Child indices
    /// are range-checked, so a corrupted children list can never
    /// panic.
    pub fn first_child(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return None;
        }
        self.nodes[id.0]
            .children
            .iter()
            .copied()
            .find(|&child| child.0 < self.nodes.len())
    }

    /// Last direct child of `id` in the RAW children list,
    /// including text nodes (Task 45) — unlike
    /// `last_element_child` (Task 31), which skips trailing text
    /// nodes. `None` when `id` is out-of-range, not an element,
    /// detached, or has no child. Child indices are
    /// range-checked, so a corrupted children list can never
    /// panic.
    pub fn last_child(&self, id: DomNodeId) -> Option<DomNodeId> {
        if !self.is_connected(id) {
            return None;
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return None;
        }
        self.nodes[id.0]
            .children
            .iter()
            .rev()
            .copied()
            .find(|&child| child.0 < self.nodes.len())
    }

    /// First direct child of the document root that is an element
    /// node (Task 34) — typically the `<html>` element. `None`
    /// when the root has no element child or is invalid.
    pub fn document_element(&self) -> Option<DomNodeId> {
        self.first_element_child(self.root)
    }

    /// The connected `<body>` element of the document (Task 34):
    /// first the direct element child tagged `"body"` (ASCII
    /// case-insensitive) of the document element, then a
    /// depth-first search from the root bounded by the arena size.
    /// `None` when no body is found. Every candidate is reachable
    /// from the root, so a detached subtree can never be returned.
    pub fn body_element(&self) -> Option<DomNodeId> {
        if let Some(html) = self.document_element() {
            for &child in &self.nodes[html.0].children {
                if child.0 < self.nodes.len() {
                    if let NodeKind::Element { tag, .. } = &self.nodes[child.0].kind {
                        if tag.eq_ignore_ascii_case("body") {
                            return Some(child);
                        }
                    }
                }
            }
        }
        // Depth-first fallback from the root, bounded by the arena
        // size so a corrupted children list can never loop forever.
        let mut stack = vec![self.root];
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                return None;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if let NodeKind::Element { tag, .. } = &self.nodes[cur.0].kind {
                if tag.eq_ignore_ascii_case("body") {
                    return Some(cur);
                }
            }
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// Count of direct element children of `id`, skipping text
    /// nodes (Task 34). `0` when `id` is out-of-range or detached
    /// (`!is_connected`, Task 27 contract, consistent with
    /// `element_children`).
    pub fn child_element_count(&self, id: DomNodeId) -> usize {
        self.element_children(id).len()
    }

    /// The connected `<head>` element of the document (Task 35):
    /// first the direct element child tagged `"head"` (ASCII
    /// case-insensitive) of the document element, then a
    /// depth-first search from the root bounded by the arena size.
    /// `None` when no head is found. Every candidate is reachable
    /// from the root, so a detached subtree can never be returned.
    pub fn head_element(&self) -> Option<DomNodeId> {
        if let Some(html) = self.document_element() {
            for &child in &self.nodes[html.0].children {
                if child.0 < self.nodes.len() {
                    if let NodeKind::Element { tag, .. } = &self.nodes[child.0].kind {
                        if tag.eq_ignore_ascii_case("head") {
                            return Some(child);
                        }
                    }
                }
            }
        }
        // Depth-first fallback from the root, bounded by the arena
        // size so a corrupted children list can never loop forever.
        let mut stack = vec![self.root];
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                return None;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if let NodeKind::Element { tag, .. } = &self.nodes[cur.0].kind {
                if tag.eq_ignore_ascii_case("head") {
                    return Some(cur);
                }
            }
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// First connected `<title>` element of the document (Task 35),
    /// preferring a direct child of the head element, then a
    /// depth-first search from the root bounded by the arena size.
    /// `None` when no title element exists. Every candidate is
    /// reachable from the root, so a detached subtree can never be
    /// returned.
    fn title_element(&self) -> Option<DomNodeId> {
        if let Some(head) = self.head_element() {
            for &child in &self.nodes[head.0].children {
                if child.0 < self.nodes.len() {
                    if let NodeKind::Element { tag, .. } = &self.nodes[child.0].kind {
                        if tag.eq_ignore_ascii_case("title") {
                            return Some(child);
                        }
                    }
                }
            }
        }
        // Depth-first fallback from the root, bounded by the arena
        // size so a corrupted children list can never loop forever.
        let mut stack = vec![self.root];
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                return None;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if let NodeKind::Element { tag, .. } = &self.nodes[cur.0].kind {
                if tag.eq_ignore_ascii_case("title") {
                    return Some(cur);
                }
            }
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// Whether `id` is the document's current `<title>` element
    /// (the one `document_title` reads). Detached or non-current
    /// title elements return `false`.
    pub fn is_current_title_element(&self, id: DomNodeId) -> bool {
        self.title_element() == Some(id)
    }

    /// Text of the first connected `<title>` element (Task 35), or
    /// an empty string when the document has no title element.
    /// The text is read from the element's text children
    /// (`inner_text`); while the title has not been materialized
    /// into the element — `parse_simple_html` stores a parsed
    /// title's text in the `Document::title` field instead of a
    /// text node — the field is the fallback, so a parsed title
    /// still reads back. Once a DOM edit materializes the title
    /// (`set_document_title`, or `set_text_content` on the title
    /// element), the element is authoritative: an explicitly
    /// cleared title reads back empty instead of resurrecting the
    /// cached field (PR #33 review P2). Both edit paths keep the
    /// field in sync for the tab/snapshot title.
    pub fn document_title(&self) -> String {
        let Some(id) = self.title_element() else {
            return String::new();
        };
        let text = self.inner_text(id);
        if !text.is_empty() || self.title_materialized {
            return text;
        }
        self.title.clone()
    }

    /// Updates the document title (Task 35). When a connected
    /// `<title>` element already exists, its text is replaced via
    /// `set_text_content` only when it differs from the current
    /// title (a same-value write is a no-op returning `false`).
    /// When there is no title yet, a new `<title>` element is
    /// created via `create_detached_element` — so it gets the same
    /// inferred role / `AgentNodeId` treatment as any created
    /// element — and attached under the head element, or the
    /// document element when there is no head. Returns `false`
    /// without panicking when neither a head nor a document
    /// element exists. The `Document::title` field is kept in sync
    /// on every successful change, so the tab/snapshot title
    /// (read from the field) tracks `document.title`.
    pub fn set_document_title(&mut self, title: String) -> bool {
        if let Some(title_id) = self.title_element() {
            if self.document_title() == title {
                return false;
            }
            self.set_text_content(title_id, title.clone());
            self.title = title;
            self.title_materialized = true;
            return true;
        }
        let Some(parent) = self.head_element().or_else(|| self.document_element()) else {
            return false;
        };
        let title_id = self.create_detached_element("title");
        self.append_child(parent, title_id);
        self.set_text_content(title_id, title.clone());
        self.title = title;
        self.title_materialized = true;
        true
    }

    /// Whether `id` is connected to the document tree: the root
    /// itself, or any node whose parent chain reaches the root.
    /// Detached nodes (created but never appended, or removed) have
    /// no parent chain to the root. The walk is capped at the arena
    /// size, so a corrupted parent cycle can never loop forever
    /// (Task 25).
    pub fn is_connected(&self, id: DomNodeId) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        let mut cur = id;
        for _ in 0..=self.nodes.len() {
            if cur == self.root {
                return true;
            }
            match self.nodes[cur.0].parent {
                Some(parent) => cur = parent,
                None => return false,
            }
        }
        false
    }

    /// Depth-first pre-order traversal from `self.root` (document
    /// order), collecting every node matching `pred`. Only nodes
    /// connected to the tree are visited.
    fn collect_connected<F: Fn(&DomNode) -> bool>(&self, pred: F) -> Vec<DomNodeId> {
        self.walk_from(&[self.root])
            .into_iter()
            .filter(|&id| pred(&self.nodes[id.0]))
            .collect()
    }

    /// First descendant of `root` matching `pred`, in document order.
    /// The root itself is never matched. `None` for an out-of-range
    /// root and when nothing matches. Depth-first stack that
    /// returns on the first match without walking or allocating
    /// the rest of the subtree (bug #53); steps are bounded by
    /// the arena size so a corrupted children cycle terminates,
    /// matching `collect_within_bounded`.
    fn find_within<F: Fn(&DomNode) -> bool>(
        &self,
        root: DomNodeId,
        pred: F,
    ) -> Option<DomNodeId> {
        if root.0 >= self.nodes.len() {
            return None;
        }
        let mut stack: Vec<DomNodeId> =
            self.nodes[root.0].children.iter().rev().copied().collect();
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                break;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if pred(&self.nodes[cur.0]) {
                return Some(cur);
            }
            // Push children reversed so they pop in document order.
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// All descendants of `root` matching `pred`, in document order
    /// (the root itself excluded). Empty vec for an out-of-range root
    /// and when nothing matches.
    fn collect_within<F: Fn(&DomNode) -> bool>(
        &self,
        root: DomNodeId,
        pred: F,
    ) -> Vec<DomNodeId> {
        if root.0 >= self.nodes.len() {
            return Vec::new();
        }
        self.walk_from(&self.nodes[root.0].children)
            .into_iter()
            .filter(|&id| pred(&self.nodes[id.0]))
            .collect()
    }

    /// Same as `collect_within`, but the walk is bounded by the
    /// arena size (Task 36): `walk_from` has no step cap, so a
    /// corrupted children cycle would loop it forever. A valid
    /// tree visits each node at most once, so the cap never
    /// truncates a well-formed walk — it only terminates a
    /// corrupted one. Out-of-range node ids are skipped, never
    /// indexed.
    fn collect_within_bounded<F: Fn(&DomNode) -> bool>(
        &self,
        root: DomNodeId,
        pred: F,
    ) -> Vec<DomNodeId> {
        if root.0 >= self.nodes.len() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack: Vec<DomNodeId> =
            self.nodes[root.0].children.iter().rev().copied().collect();
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                break;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if pred(&self.nodes[cur.0]) {
                out.push(cur);
            }
            // Push children reversed so they pop in document order.
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    /// Every node reachable from `starts`, in pre-order (document
    /// order within each start's subtree). `starts` are visited in
    /// order. Out-of-range starts are skipped.
    fn walk_from(&self, starts: &[DomNodeId]) -> Vec<DomNodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<DomNodeId> = starts.iter().rev().copied().collect();
        while let Some(cur) = stack.pop() {
            if cur.0 >= self.nodes.len() {
                continue;
            }
            out.push(cur);
            // Push children reversed so they pop in document order.
            for &child in self.nodes[cur.0].children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    /// Adds `class_name` to the element's whitespace-separated `class`
    /// attribute (no-op on non-elements, out-of-range ids, or empty /
    /// whitespace-containing names; never duplicates a token).
    pub fn add_class(&mut self, id: DomNodeId, class_name: &str) {
        let class_name = class_name.trim_matches(|c: char| c.is_ascii_whitespace());
        if class_name.is_empty()
            || class_name.chars().any(|c| c.is_ascii_whitespace())
            || id.0 >= self.nodes.len()
        {
            return;
        }
        if let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind {
            let mut tokens: Vec<String> = attrs
                .get("class")
                .map(|v| v.split_ascii_whitespace().map(String::from).collect())
                .unwrap_or_default();
            if !tokens.iter().any(|t| t == class_name) {
                tokens.push(class_name.to_string());
                attrs.insert("class".to_string(), tokens.join(" "));
            }
        }
    }

    /// Removes `class_name` from the element's `class` attribute
    /// (no-op when absent; drops the attribute entirely when no
    /// tokens remain).
    pub fn remove_class(&mut self, id: DomNodeId, class_name: &str) {
        let class_name = class_name.trim_matches(|c: char| c.is_ascii_whitespace());
        if class_name.is_empty()
            || class_name.chars().any(|c| c.is_ascii_whitespace())
            || id.0 >= self.nodes.len()
        {
            return;
        }
        if let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind {
            if let Some(class) = attrs.get("class").cloned() {
                let tokens: Vec<&str> = class
                    .split_ascii_whitespace()
                    .filter(|t| *t != class_name)
                    .collect();
                if tokens.is_empty() {
                    attrs.remove("class");
                } else {
                    attrs.insert("class".to_string(), tokens.join(" "));
                }
            }
        }
    }

    /// Toggles `class_name` on the element: returns `true` if the
    /// class is now present, `false` if it was removed. Invalid
    /// names are a no-op returning `false`.
    pub fn toggle_class(&mut self, id: DomNodeId, class_name: &str) -> bool {
        let class_name = class_name.trim_matches(|c: char| c.is_ascii_whitespace());
        if class_name.is_empty()
            || class_name.chars().any(|c| c.is_ascii_whitespace())
            || id.0 >= self.nodes.len()
        {
            return false;
        }
        let present = match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs
                .get("class")
                .map(|v| v.split_ascii_whitespace().any(|t| t == class_name))
                .unwrap_or(false),
            _ => false,
        };
        if present {
            self.remove_class(id, class_name);
            false
        } else {
            self.add_class(id, class_name);
            true
        }
    }

    /// A class-list token is valid when it is non-empty and contains
    /// no ASCII whitespace (Task 44). This is stricter than the
    /// Task 18 helpers' `trim()`: a token with leading/trailing
    /// whitespace is invalid here, not trimmed into a valid token.
    fn valid_class_token(class: &str) -> bool {
        !class.is_empty() && !class.chars().any(|c| c.is_ascii_whitespace())
    }

    /// Whether element `id`'s `class` attribute contains the exact
    /// token `class` (Task 44, `classList.contains`). `false` for
    /// out-of-range ids, non-elements, and invalid tokens — never
    /// a panic.
    pub fn class_list_contains(&self, id: DomNodeId, class: &str) -> bool {
        if !Self::valid_class_token(class) || id.0 >= self.nodes.len() {
            return false;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs
                .get("class")
                .map(|v| v.split_ascii_whitespace().any(|t| t == class))
                .unwrap_or(false),
            _ => false,
        }
    }

    /// Adds token `class` to element `id`'s `class` attribute
    /// (Task 44, `classList.add`). Returns `true` only when the
    /// attribute actually changed. `false` without mutation for
    /// out-of-range ids, non-elements, invalid tokens, or a token
    /// that is already present. Token splitting uses ASCII
    /// whitespace only (PR #44 review P2), matching
    /// `valid_class_token`: a token containing a nonbreaking
    /// space is one token here, so it round-trips through
    /// `class_list_contains` / `class_list_remove`. All class
    /// readers/writers share this ASCII tokenizer (bug #51).
    pub fn class_list_add(&mut self, id: DomNodeId, class: &str) -> bool {
        if !Self::valid_class_token(class) || id.0 >= self.nodes.len() {
            return false;
        }
        if self.class_list_contains(id, class) {
            return false;
        }
        if let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind {
            let mut tokens: Vec<String> = attrs
                .get("class")
                .map(|v| v.split_ascii_whitespace().map(String::from).collect())
                .unwrap_or_default();
            tokens.push(class.to_string());
            attrs.insert("class".to_string(), tokens.join(" "));
            true
        } else {
            false
        }
    }

    /// Removes token `class` from element `id`'s `class` attribute
    /// (Task 44, `classList.remove`). Returns `true` only when the
    /// attribute actually changed. `false` without mutation for
    /// invalid tokens, or when the token is absent — the
    /// `class_list_contains` check also covers out-of-range ids
    /// and non-elements. ASCII-whitespace splitting only (PR #44
    /// review P2), dropping the attribute entirely when no tokens
    /// remain.
    pub fn class_list_remove(&mut self, id: DomNodeId, class: &str) -> bool {
        if !Self::valid_class_token(class) {
            return false;
        }
        if !self.class_list_contains(id, class) {
            return false;
        }
        if let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind {
            if let Some(current) = attrs.get("class").cloned() {
                let tokens: Vec<&str> = current
                    .split_ascii_whitespace()
                    .filter(|t| *t != class)
                    .collect();
                if tokens.is_empty() {
                    attrs.remove("class");
                } else {
                    attrs.insert("class".to_string(), tokens.join(" "));
                }
            }
        }
        true
    }

    /// Toggles token `class` on element `id` (Task 44,
    /// `classList.toggle`), following the `toggle_attribute`
    /// pattern (Task 37): returns `(present_after, mutated)`.
    /// An invalid token returns `(false, false)` without mutation.
    /// Unlike the Task 18 `toggle_class`, this does its own
    /// element check first: `toggle_class` returns `true` without
    /// mutating for a non-element (it reads `present == false`
    /// and then `add_class` no-ops), which would lie about the
    /// mutation here. Delegates the token manipulation to the
    /// Task 18 `add_class` / `remove_class`.
    pub fn class_list_toggle(&mut self, id: DomNodeId, class: &str) -> (bool, bool) {
        if !Self::valid_class_token(class) || id.0 >= self.nodes.len() {
            return (false, false);
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return (false, false);
        }
        if self.class_list_contains(id, class) {
            self.class_list_remove(id, class);
            (false, true)
        } else {
            self.class_list_add(id, class);
            (true, true)
        }
    }

    /// Returns the value of attribute `name` on element `id`, if present.
    pub fn get_attribute(&self, id: DomNodeId, name: &str) -> Option<String> {
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.get(name).cloned(),
            _ => None,
        }
    }

    /// Sets attribute `name` to `value` on element `id` (no-op on non-elements).
    pub fn set_attribute(&mut self, id: DomNodeId, name: String, value: String) {
        if let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind {
            attrs.insert(name, value);
        }
    }

    /// Returns `true` if element `id` has attribute `name`. Uses the
    /// same exact-key matching as `get_attribute`; `false` for
    /// out-of-range ids, non-elements, or an empty name (Task 30).
    pub fn has_attribute(&self, id: DomNodeId, name: &str) -> bool {
        if name.is_empty() || id.0 >= self.nodes.len() {
            return false;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.contains_key(name),
            _ => false,
        }
    }

    /// Removes attribute `name` from element `id` (same exact-key
    /// matching as `get_attribute` / `set_attribute`). Returns `true`
    /// only if the attribute actually existed and was removed;
    /// `false` for out-of-range ids, non-elements, an empty name, or
    /// a missing attribute — never a panic (Task 30).
    pub fn remove_attribute(&mut self, id: DomNodeId, name: &str) -> bool {
        if name.is_empty() || id.0 >= self.nodes.len() {
            return false;
        }
        match &mut self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.remove(name).is_some(),
            _ => false,
        }
    }

    /// Toggles attribute `name` on element `id` (same exact-key
    /// matching as `has_attribute` / `remove_attribute`). Returns
    /// `(present_after, mutated)`: `force == Some(true)` adds the
    /// attribute (empty value) unless already present; `force ==
    /// Some(false)` removes it unless already absent; `force ==
    /// None` flips presence. A no-op reports `mutated == false`.
    /// Returns `(false, false)` without mutation for out-of-range
    /// ids, non-elements, or an empty name — never a panic
    /// (Task 37).
    pub fn toggle_attribute(
        &mut self,
        id: DomNodeId,
        name: &str,
        force: Option<bool>,
    ) -> (bool, bool) {
        if name.is_empty() || id.0 >= self.nodes.len() {
            return (false, false);
        }
        let NodeKind::Element { attrs, .. } = &mut self.nodes[id.0].kind else {
            return (false, false);
        };
        match force {
            Some(true) => {
                if attrs.contains_key(name) {
                    (true, false)
                } else {
                    attrs.insert(name.to_string(), String::new());
                    (true, true)
                }
            }
            Some(false) => {
                if attrs.remove(name).is_some() {
                    (false, true)
                } else {
                    (false, false)
                }
            }
            None => {
                if attrs.remove(name).is_some() {
                    (false, true)
                } else {
                    attrs.insert(name.to_string(), String::new());
                    (true, true)
                }
            }
        }
    }

    /// Returns the lexicographically sorted list of attribute
    /// names owned by element `id`, so the order is deterministic
    /// even though `attrs` is a `HashMap`. Returns an empty list
    /// for out-of-range ids and non-elements (Task 37).
    pub fn attribute_names(&self, id: DomNodeId) -> Vec<String> {
        if id.0 >= self.nodes.len() {
            return Vec::new();
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => {
                let mut names: Vec<String> = attrs.keys().cloned().collect();
                names.sort();
                names
            }
            _ => Vec::new(),
        }
    }

    /// Returns `true` if element `id` owns at least one
    /// attribute. `false` for out-of-range ids and non-elements
    /// (Task 41).
    pub fn has_attributes(&self, id: DomNodeId) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => !attrs.is_empty(),
            _ => false,
        }
    }

    /// Converts a `dataset` property name to its attribute name
    /// (Task 48, HTML `DOMStringMap`): `"data-"` plus the name
    /// with each ASCII uppercase letter replaced by `'-'` and
    /// its lowercase form; every other character passes through
    /// unchanged. Returns `None` for an invalid name — one
    /// containing `'-'` followed by an ASCII lowercase letter,
    /// which the named setter rejects with a `SyntaxError`
    /// because it could not round-trip (`"user-id"` would read
    /// back as `userId`). The empty name maps to `"data-"`,
    /// matching browsers.
    fn dataset_attr_name(prop: &str) -> Option<String> {
        let bytes = prop.as_bytes();
        for pair in bytes.windows(2) {
            if pair[0] == b'-' && pair[1].is_ascii_lowercase() {
                return None;
            }
        }
        let mut name = String::with_capacity(prop.len() + 5);
        name.push_str("data-");
        for ch in prop.chars() {
            if ch.is_ascii_uppercase() {
                name.push('-');
                name.push(ch.to_ascii_lowercase());
            } else {
                name.push(ch);
            }
        }
        Some(name)
    }

    /// Converts an attribute name to its `dataset` property name
    /// (Task 48), or `None` when the attribute is not a data
    /// attribute. The name must start with `"data-"`; in the
    /// remainder, each `'-'` followed by an ASCII lowercase
    /// letter is dropped and the letter uppercased, every other
    /// character passes through unchanged (so `"data-"` reads
    /// as the empty property and `"data-x-1"` as `"x-1"`).
    fn dataset_prop_name(attr: &str) -> Option<String> {
        let rest = attr.strip_prefix("data-")?;
        let mut prop = String::with_capacity(rest.len());
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '-'
                && chars
                    .peek()
                    .is_some_and(|next| next.is_ascii_lowercase())
            {
                prop.push(chars.next().unwrap().to_ascii_uppercase());
            } else {
                prop.push(ch);
            }
        }
        Some(prop)
    }

    /// Whether `prop` is a valid `dataset` property name
    /// (Task 48): no `'-'` followed by an ASCII lowercase
    /// letter. The JS binding checks this before writing so
    /// the `SyntaxError` fires even with no active document.
    pub fn dataset_name_valid(prop: &str) -> bool {
        Self::dataset_attr_name(prop).is_some()
    }

    /// Reads `dataset[prop]` on element `id` (Task 48): the
    /// value of the converted `data-*` attribute, or `None`
    /// when absent, the name is invalid, or `id` is
    /// out-of-range / not an element — never a panic. Detached
    /// elements read normally, like `get_attribute`.
    pub fn dataset_get(&self, id: DomNodeId, prop: &str) -> Option<String> {
        if id.0 >= self.nodes.len() {
            return None;
        }
        let attr = Self::dataset_attr_name(prop)?;
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.get(&attr).cloned(),
            _ => None,
        }
    }

    /// Whether `dataset[prop]` exists on element `id` (Task 48,
    /// the `in` operator). `false` for invalid names,
    /// out-of-range ids, and non-elements.
    pub fn dataset_has(&self, id: DomNodeId, prop: &str) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        let Some(attr) = Self::dataset_attr_name(prop) else {
            return false;
        };
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.contains_key(&attr),
            _ => false,
        }
    }

    /// Writes `dataset[prop] = value` on element `id` (Task 48).
    /// `Err(())` for an invalid property name (the JS binding
    /// throws `SyntaxError`); otherwise `Ok(changed)` where
    /// `changed` is `false` for a same-value write, an
    /// out-of-range id, or a non-element, so the binding marks
    /// the DOM dirty only on a real change. Detached elements
    /// write normally, like `set_attribute`.
    pub fn dataset_set(
        &mut self,
        id: DomNodeId,
        prop: &str,
        value: &str,
    ) -> Result<bool, ()> {
        let attr = Self::dataset_attr_name(prop).ok_or(())?;
        if id.0 >= self.nodes.len() {
            return Ok(false);
        }
        match &mut self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => {
                if attrs.get(&attr).is_some_and(|v| v == value) {
                    Ok(false)
                } else {
                    attrs.insert(attr, value.to_string());
                    Ok(true)
                }
            }
            _ => Ok(false),
        }
    }

    /// Deletes `dataset[prop]` from element `id` (Task 48).
    /// Returns `true` only when the attribute existed and was
    /// removed; `false` for invalid names, missing attributes,
    /// out-of-range ids, and non-elements.
    pub fn dataset_remove(&mut self, id: DomNodeId, prop: &str) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        let Some(attr) = Self::dataset_attr_name(prop) else {
            return false;
        };
        match &mut self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => attrs.remove(&attr).is_some(),
            _ => false,
        }
    }

    /// The live `dataset` entries of element `id` as
    /// `(property, value)` pairs (Task 48, `Object.keys` /
    /// ownKeys), sorted by property name so the order is
    /// deterministic even though `attrs` is a `HashMap` (the
    /// `attribute_names` pattern, Task 37). Empty for
    /// out-of-range ids and non-elements.
    pub fn dataset_entries(&self, id: DomNodeId) -> Vec<(String, String)> {
        if id.0 >= self.nodes.len() {
            return Vec::new();
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { attrs, .. } => {
                let mut entries: Vec<(String, String)> = attrs
                    .iter()
                    .filter_map(|(name, value)| {
                        Self::dataset_prop_name(name)
                            .map(|prop| (prop, value.clone()))
                    })
                    .collect();
                entries.sort();
                entries
            }
            _ => Vec::new(),
        }
    }

    /// Returns the tag name of element `id` in ASCII uppercase (e.g.
    /// "DIV", "BUTTON"), or `None` for out-of-range ids and
    /// non-elements (Task 30).
    pub fn tag_name(&self, id: DomNodeId) -> Option<String> {
        if id.0 >= self.nodes.len() {
            return None;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { tag, .. } => Some(tag.to_ascii_uppercase()),
            _ => None,
        }
    }

    /// Returns the DOM `Node.nodeType` code for node `id`: 1
    /// (ELEMENT_NODE) for elements, 3 (TEXT_NODE) for text nodes,
    /// 9 (DOCUMENT_NODE) for the document root (whose kind is
    /// `NodeKind::Document`), and 0 for out-of-range ids. Text
    /// nodes are real arena nodes here (`NodeKind::Text`), so 3
    /// is reachable. Never a panic (Task 42).
    pub fn node_type(&self, id: DomNodeId) -> u8 {
        if id.0 >= self.nodes.len() {
            return 0;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Document => 9,
            NodeKind::Element { .. } => 1,
            NodeKind::Text(_) => 3,
        }
    }

    /// Moves focus to element `id` (Task 43): requires
    /// `is_connected(id)` and an element node; out-of-range,
    /// detached, or non-element ids return `false` without
    /// mutation and without panic. An already-focused target is
    /// a no-op returning `false` — checked before the clear, so
    /// a re-focus does not clear-and-reset anything. Otherwise
    /// clears `focused` on every node in the arena and sets it
    /// on the target, returning `true`.
    pub fn focus_element(&mut self, id: DomNodeId) -> bool {
        if !self.is_connected(id) {
            return false;
        }
        if !matches!(self.nodes[id.0].kind, NodeKind::Element { .. }) {
            return false;
        }
        if self.nodes[id.0].focused {
            return false;
        }
        for node in self.nodes.iter_mut() {
            node.focused = false;
        }
        self.nodes[id.0].focused = true;
        true
    }

    /// Removes focus from element `id` (Task 43): out-of-range
    /// ids or a not-focused node return `false` (no-op). No
    /// `is_connected` check is required here; removal already
    /// clears focus (bug #48), so blurring a detached node is
    /// a plain no-op. Never a panic.
    pub fn blur_element(&mut self, id: DomNodeId) -> bool {
        let Some(node) = self.nodes.get_mut(id.0) else {
            return false;
        };
        if !node.focused {
            return false;
        }
        node.focused = false;
        true
    }

    /// Clears `focused` on `root` and every descendant (bug
    /// #48): when a subtree leaves the connected tree, focus
    /// inside it dies with the removal instead of being
    /// hidden until reinsertion. Bounded by arena size so a
    /// corrupted children cycle terminates.
    fn clear_focus_in_subtree(&mut self, root: DomNodeId) {
        let mut stack = vec![root];
        let mut steps = 0usize;
        while let Some(cur) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() {
                break;
            }
            if cur.0 >= self.nodes.len() {
                continue;
            }
            self.nodes[cur.0].focused = false;
            stack.extend(self.nodes[cur.0].children.iter().copied());
        }
    }

    /// Returns the currently active element (Task 43): the first
    /// element node in arena order that is connected
    /// (`is_connected`) and `focused`. When no connected element
    /// is focused, falls back to the standard DOM default,
    /// `body_element()` — `None` when there is no `<body>`.
    /// Removal clears focus (bug #48), so a reinserted element
    /// is not active again without an explicit focus call.
    pub fn active_element(&self) -> Option<DomNodeId> {
        for (i, node) in self.nodes.iter().enumerate() {
            if matches!(node.kind, NodeKind::Element { .. })
                && node.focused
                && self.is_connected(DomNodeId(i))
            {
                return Some(DomNodeId(i));
            }
        }
        self.body_element()
    }

    /// Returns the stored form-control `value` of node `id` as a
    /// string slice, or `None` if the id is out-of-range or the node
    /// has no value yet. `value` is `Option<String>` on `DomNode`
    /// (populated from the `value` attribute by `append_element`),
    /// so an absent value is `None`, not `""` — the JS side maps
    /// it to `""` (Task 33).
    pub fn node_value(&self, id: DomNodeId) -> Option<&str> {
        self.nodes.get(id.0)?.value.as_deref()
    }

    /// Sets the form-control `value` of node `id`. Returns `true`
    /// only if the value actually changed; `false` for
    /// out-of-range ids or a same-value write (an absent value
    /// counts as `""`, so writing `""` to a valueless node is a
    /// no-op). Never a panic (Task 33).
    pub fn set_node_value(&mut self, id: DomNodeId, value: String) -> bool {
        let Some(node) = self.nodes.get_mut(id.0) else {
            return false;
        };
        if node.value.as_deref().unwrap_or("") == value {
            return false;
        }
        node.value = Some(value);
        true
    }

    /// Returns the text of text node `id`, or `None` if the id is
    /// out-of-range or the node is not a text node (element,
    /// document, or anything else). This is the DOM `nodeValue`
    /// read — it is NOT the form-control `value` of `node_value`
    /// (Task 33), which lives in the separate `DomNode.value`
    /// field; the two must never be confused. Read-only, never
    /// a panic (Task 47).
    pub fn text_node_value(&self, id: DomNodeId) -> Option<String> {
        match self.nodes.get(id.0)?.kind {
            NodeKind::Text(ref text) => Some(text.clone()),
            _ => None,
        }
    }

    /// Sets the text of text node `id`. Returns `true` only if
    /// the node is a text node AND its text actually changed;
    /// `false` without mutation for out-of-range ids, non-text
    /// nodes, or a same-value write. No `is_connected` gate is
    /// required here (consistent with the Task 37/44 mutation
    /// helpers): the mutation works on detached nodes too, and
    /// the JS binding decides separately whether that dirties
    /// the DOM. Never a panic (Task 47).
    pub fn set_text_node_value(&mut self, id: DomNodeId, text: &str) -> bool {
        let Some(node) = self.nodes.get_mut(id.0) else {
            return false;
        };
        let parent = node.parent;
        match &mut node.kind {
            NodeKind::Text(current) => {
                if current == text {
                    return false;
                }
                *current = text.to_string();
            }
            _ => return false,
        }
        // Keep the cached tab/snapshot title in sync when the
        // edited text node belongs to the document's current
        // <title> element (PR #45 review P2), mirroring
        // `set_text_content`: `document.title` reads the element
        // while `document.getTitle()` reads the cached field, so
        // both must agree after the edit. Detached or unrelated
        // text nodes never touch the cache — `title_element`
        // only returns a connected title.
        if let Some(parent) = parent {
            if self.is_current_title_element(parent) {
                self.title = self.inner_text(parent);
                self.title_materialized = true;
            }
        }
        true
    }

    /// Returns the `checked` status of node `id`, or `false` if the
    /// id is out-of-range or the node has no checked state
    /// (Task 33).
    pub fn node_checked(&self, id: DomNodeId) -> bool {
        self.nodes.get(id.0).and_then(|node| node.checked).unwrap_or(false)
    }

    /// Sets the `checked` status of node `id`. Returns `true` only
    /// if the status actually changed; `false` for out-of-range
    /// ids or a same-value write (an absent state counts as
    /// `false`). Never a panic (Task 33).
    pub fn set_node_checked(&mut self, id: DomNodeId, checked: bool) -> bool {
        let Some(node) = self.nodes.get_mut(id.0) else {
            return false;
        };
        if node.checked.unwrap_or(false) == checked {
            return false;
        }
        node.checked = Some(checked);
        true
    }

    /// Allocates a new element that is not attached to any parent: it
    /// lives only in the arena until `append_child` attaches it. The
    /// tag's semantic role is inferred as in `append_element`, and a
    /// fresh monotonic `AgentNodeId` is allocated (if the role is
    /// `Some`); detached nodes never reuse an id.
    pub fn create_detached_element(&mut self, tag: &str) -> DomNodeId {
        let tag_lower = tag.to_ascii_lowercase();
        let role = infer_semantic_role(&tag_lower, &HashMap::new());
        let agent_id = role.map(|_| {
            let aid = AgentNodeId(self.next_agent_id);
            self.next_agent_id += 1;
            aid
        });
        let checked = if matches!(role, Some(SemanticRole::Checkbox | SemanticRole::Radio)) {
            Some(false)
        } else {
            None
        };

        let id = DomNodeId(self.nodes.len());
        if let Some(aid) = agent_id {
            self.agent_index.insert(aid, id);
        }

        self.nodes.push(DomNode {
            id,
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Element {
                tag: tag_lower,
                attrs: HashMap::new(),
            },
            agent_id,
            role,
            value: None,
            checked,
            focused: false,
        });
        id
    }

    /// Allocates a new text node that is not attached to any parent:
    /// it lives only in the arena until `append_child` (or
    /// `insert_before` / `prepend` / `append`) attaches it. Follows
    /// the `create_detached_element` allocation pattern (arena
    /// push, fresh `DomNodeId`, `focused: false`) — but a text node
    /// has no tag to infer a semantic role from and no parent to
    /// condition a role on (contrast `append_text`, which assigns
    /// `SemanticRole::Text` only when the parent has no role and
    /// the text is non-empty), so it carries no `agent_id` and no
    /// `role`: it contributes to snapshots through its ancestors'
    /// `inner_text`, not as a standalone `SemanticNode`. Detached
    /// nodes never reuse an id.
    pub fn create_text_node(&mut self, text: &str) -> DomNodeId {
        let id = DomNodeId(self.nodes.len());
        self.nodes.push(DomNode {
            id,
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Text(text.to_string()),
            agent_id: None,
            role: None,
            value: None,
            checked: None,
            focused: false,
        });
        id
    }

    /// Attaches `child` under `parent`, detaching it from any previous
    /// parent first (a move, not a copy). Attaching the root, or a node
    /// to itself, is a safe no-op, as are out-of-range ids.
    pub fn append_child(&mut self, parent: DomNodeId, child: DomNodeId) {
        if child == self.root || child == parent {
            return;
        }
        if parent.0 >= self.nodes.len() || child.0 >= self.nodes.len() {
            return;
        }
        // Moving out of the connected tree into a detached
        // parent clears focus inside the moved subtree; a
        // connected-to-connected move keeps it (bug #48).
        let leaves_connected = self.is_connected(child) && !self.is_connected(parent);
        if let Some(old_parent) = self.nodes[child.0].parent {
            self.nodes[old_parent.0]
                .children
                .retain(|c| *c != child);
        }
        self.nodes[child.0].parent = Some(parent);
        self.nodes[parent.0].children.push(child);
        if leaves_connected {
            self.clear_focus_in_subtree(child);
        }
    }

    /// Detaches `id` from its parent (if any) and leaves it parentless
    /// in the arena. Returns `true` only when `id` was valid and
    /// previously had a parent; `false` for out-of-range ids, already
    /// detached nodes, and the root (which has no parent) — all safe
    /// no-ops, never a panic (Task 28). The node's `AgentNodeId` is
    /// never reused: `agent_index` keeps pointing at the detached
    /// node, so a later allocation is strictly greater.
    pub fn remove_node(&mut self, id: DomNodeId) -> bool {
        if id == self.root || id.0 >= self.nodes.len() {
            return false;
        }
        let Some(parent) = self.nodes[id.0].parent else {
            return false;
        };
        let was_connected = self.is_connected(id);
        if parent.0 < self.nodes.len() {
            self.nodes[parent.0].children.retain(|c| *c != id);
        }
        self.nodes[id.0].parent = None;
        if was_connected {
            // Focus inside the removed subtree dies here, so
            // reinsertion cannot resurrect it (bug #48).
            self.clear_focus_in_subtree(id);
        }
        true
    }

    /// Inserts `new_child` into `parent`'s children just before
    /// `ref_child` (or at the end when `ref_child` is `None`).
    /// Returns `false` without mutating when `parent` or `new_child`
    /// is out of range, `parent` is a text node, `new_child` is the
    /// root, `new_child == parent`, `new_child` is an ancestor of
    /// `parent` (cycle guard — the parent chain is walked capped at
    /// the arena size, so a corrupted parent cycle can never loop
    /// forever), or `ref_child` is `Some` but not currently a direct
    /// child of `parent`. Inserting a node before itself is a safe
    /// no-op returning `true` without removing it. A child that
    /// already has a parent (including the same parent at another
    /// position) is detached first and then inserted — a move, not a
    /// copy — and the reference index is computed after the detach,
    /// so a move within the same parent cannot shift the target
    /// (Task 28).
    pub fn insert_before(
        &mut self,
        parent: DomNodeId,
        new_child: DomNodeId,
        ref_child: Option<DomNodeId>,
    ) -> bool {
        if parent.0 >= self.nodes.len()
            || new_child.0 >= self.nodes.len()
            || new_child == self.root
        {
            return false;
        }
        if matches!(self.nodes[parent.0].kind, NodeKind::Text(_)) {
            return false;
        }
        if new_child == parent {
            return false;
        }
        let mut cur = parent;
        for _ in 0..=self.nodes.len() {
            if cur == new_child {
                return false;
            }
            match self.nodes[cur.0].parent {
                Some(next) => cur = next,
                None => break,
            }
        }
        if let Some(rc) = ref_child {
            if !self.nodes[parent.0].children.contains(&rc) {
                return false;
            }
            if new_child == rc {
                return true;
            }
        }
        let leaves_connected =
            self.is_connected(new_child) && !self.is_connected(parent);
        if let Some(old_parent) = self.nodes[new_child.0].parent {
            if old_parent.0 < self.nodes.len() {
                self.nodes[old_parent.0]
                    .children
                    .retain(|c| *c != new_child);
            }
        }
        let index = match ref_child {
            Some(rc) => self.nodes[parent.0]
                .children
                .iter()
                .position(|c| *c == rc)
                .unwrap_or_else(|| self.nodes[parent.0].children.len()),
            None => self.nodes[parent.0].children.len(),
        };
        self.nodes[parent.0].children.insert(index, new_child);
        self.nodes[new_child.0].parent = Some(parent);
        if leaves_connected {
            self.clear_focus_in_subtree(new_child);
        }
        true
    }

    /// Inserts `new_node` just before `target` under `target`'s
    /// parent. Returns `false` without mutating when `target` is
    /// out of range, `target` has no parent (detached or root),
    /// or `new_node == target` (a safe self no-op — unlike
    /// `insert_before`, whose before-itself path returns `true`).
    /// Otherwise delegates to `insert_before`, so the valid-index,
    /// non-root, cycle, and move guards all apply. (Task 38.)
    pub fn insert_before_sibling(
        &mut self,
        target: DomNodeId,
        new_node: DomNodeId,
    ) -> bool {
        if target.0 >= self.nodes.len() || new_node == target {
            return false;
        }
        let Some(parent) = self.nodes[target.0].parent else {
            return false;
        };
        self.insert_before(parent, new_node, Some(target))
    }

    /// Inserts `new_node` just after `target` under `target`'s
    /// parent. Returns `false` without mutating when `target` is
    /// out of range, `target` has no parent (detached or root),
    /// or `new_node == target` (a safe self no-op). The parent's
    /// range is checked first; the child directly after `target`
    /// is then looked up (`None` when `target` is the last child,
    /// which makes `insert_before` append at the end), and the
    /// call delegates to `insert_before`, so all its guards and
    /// move semantics apply. (Task 38.)
    pub fn insert_after_sibling(
        &mut self,
        target: DomNodeId,
        new_node: DomNodeId,
    ) -> bool {
        if target.0 >= self.nodes.len() || new_node == target {
            return false;
        }
        let Some(parent) = self.nodes[target.0].parent else {
            return false;
        };
        if parent.0 >= self.nodes.len() {
            return false;
        }
        let next_child = self.nodes[parent.0]
            .children
            .iter()
            .position(|c| *c == target)
            .and_then(|i| self.nodes[parent.0].children.get(i + 1).copied());
        self.insert_before(parent, new_node, next_child)
    }

    /// Inserts `new_node` adjacent to `target` at `position`,
    /// unifying the Tasks 38–40 insertion helpers under the
    /// standard DOM API. `position` is matched case-insensitively
    /// (ASCII): "beforebegin" delegates to
    /// `insert_before_sibling`, "afterbegin" to `prepend_child`,
    /// "beforeend" to `append_child_node`, and "afterend" to
    /// `insert_after_sibling`, so all their guards (valid index,
    /// parent range, self no-op, cycle guard, move semantics)
    /// apply automatically. Any other position (including an
    /// empty string) returns `false` without mutating and without
    /// panicking. (Task 41.)
    pub fn insert_adjacent_element(
        &mut self,
        target: DomNodeId,
        position: &str,
        new_node: DomNodeId,
    ) -> bool {
        match position.to_ascii_lowercase().as_str() {
            "beforebegin" => self.insert_before_sibling(target, new_node),
            "afterbegin" => self.prepend_child(target, new_node),
            "beforeend" => self.append_child_node(target, new_node),
            "afterend" => self.insert_after_sibling(target, new_node),
            _ => false,
        }
    }

    /// Inserts `new_child` as the first child of `parent`.
    /// Returns `false` without mutating when `parent` is out of
    /// range or a text node. When `new_child` is already the
    /// first child, it is a safe no-op returning `false` (no order
    /// change) — this check runs before delegating, because
    /// `insert_before`'s before-itself path would return `true`
    /// after detaching and reinserting it. Otherwise delegates
    /// to `insert_before`, so the valid-index, non-root, cycle,
    /// and move guards all apply. (Task 39.)
    pub fn prepend_child(&mut self, parent: DomNodeId, new_child: DomNodeId) -> bool {
        if parent.0 >= self.nodes.len() {
            return false;
        }
        if matches!(self.nodes[parent.0].kind, NodeKind::Text(_)) {
            return false;
        }
        let first_child = self.nodes[parent.0].children.first().copied();
        if first_child == Some(new_child) {
            return false;
        }
        self.insert_before(parent, new_child, first_child)
    }

    /// Inserts `new_child` as the last child of `parent`.
    /// Returns `false` without mutating when `parent` is out of
    /// range or a text node. When `new_child` is already the
    /// last child, it is a safe no-op returning `false` (no order
    /// change) — this check runs before delegating, because
    /// `insert_before`'s before-itself path would return `true`
    /// after detaching and reinserting it. Otherwise delegates
    /// to `insert_before` with a `None` reference (append at the
    /// end), so the valid-index, non-root, cycle, and move
    /// guards all apply. (Task 40.)
    pub fn append_child_node(&mut self, parent: DomNodeId, new_child: DomNodeId) -> bool {
        if parent.0 >= self.nodes.len() {
            return false;
        }
        if matches!(self.nodes[parent.0].kind, NodeKind::Text(_)) {
            return false;
        }
        if self.nodes[parent.0].children.last().copied() == Some(new_child) {
            return false;
        }
        self.insert_before(parent, new_child, None)
    }

    /// Copies one node (type + data, no children, no parent) into the
    /// arena and returns its new id. Returns `None` for an out-of-range
    /// id or the root. A source `AgentNodeId` is replaced by a fresh
    /// one, registered in `agent_index` (never duplicates or reuses an
    /// existing ID); a source without one stays without one. The clone
    /// copies kind (tag, attributes, text), role, value, and checked,
    /// but is never focused — a clone is not the focused element.
    fn clone_single(&mut self, id: DomNodeId) -> Option<DomNodeId> {
        if id == self.root || id.0 >= self.nodes.len() {
            return None;
        }
        let (kind, has_agent_id, role, value, checked) = {
            let src = &self.nodes[id.0];
            (
                src.kind.clone(),
                src.agent_id.is_some(),
                src.role,
                src.value.clone(),
                src.checked,
            )
        };
        let agent_id = if has_agent_id {
            let aid = AgentNodeId(self.next_agent_id);
            self.next_agent_id += 1;
            Some(aid)
        } else {
            None
        };
        let new_id = DomNodeId(self.nodes.len());
        if let Some(aid) = agent_id {
            self.agent_index.insert(aid, new_id);
        }
        self.nodes.push(DomNode {
            id: new_id,
            parent: None,
            children: Vec::new(),
            kind,
            agent_id,
            role,
            value,
            checked,
            focused: false,
        });
        Some(new_id)
    }

    /// Creates a detached copy of `id` (parent: `None`). Returns
    /// `None` when `id` is out of range or is the document root.
    /// `deep == false`: the clone has no children. `deep == true`:
    /// copies the entire subtree under `id` (both element and text
    /// nodes) in order and attaches them to the clone. The copy walk
    /// is bounded by the arena size captured before cloning, so a
    /// corrupted children cycle terminates with a partial clone
    /// instead of looping forever. May be called on connected or
    /// detached nodes; the clone result is always detached.
    /// Listeners are not copied (there are none at this layer).
    /// (Task 29.)
    pub fn clone_node(&mut self, id: DomNodeId, deep: bool) -> Option<DomNodeId> {
        if id == self.root || id.0 >= self.nodes.len() {
            return None;
        }
        let bound = self.nodes.len();
        let clone_id = self.clone_single(id)?;
        if !deep {
            return Some(clone_id);
        }
        // Depth-first copy of the subtree: a stack of (source,
        // clone) pairs. Source children are collected first and
        // their clones are attached in document order; the pairs
        // are then pushed reversed onto the stack separately, so
        // siblings stay ordered and each subtree is copied before
        // the next sibling starts (PR #8 review: attaching while
        // iterating in reverse reversed the cloned siblings). The
        // iteration count is capped at the pre-clone arena size: a
        // valid tree has fewer descendant edges than that, so the
        // cap only ever trips on a corrupted cycle.
        let mut stack = vec![(id, clone_id)];
        let mut iterations = 0usize;
        while let Some((src, clone_parent)) = stack.pop() {
            let children: Vec<DomNodeId> = self.nodes[src.0].children.clone();
            let mut pairs: Vec<(DomNodeId, DomNodeId)> = Vec::new();
            for &child in &children {
                iterations += 1;
                if iterations > bound {
                    return Some(clone_id);
                }
                let Some(child_clone) = self.clone_single(child) else {
                    continue;
                };
                self.nodes[child_clone.0].parent = Some(clone_parent);
                self.nodes[clone_parent.0].children.push(child_clone);
                pairs.push((child, child_clone));
            }
            stack.extend(pairs.into_iter().rev());
        }
        Some(clone_id)
    }

    /// Replaces `old_child` under `parent` with `new_child` at the
    /// same position. Returns `false` without mutating when `parent`,
    /// `new_child`, or `old_child` is out of range, `parent` is a
    /// text node, `new_child` is the root, `old_child` is not
    /// currently a direct child of `parent`, or the cycle guard
    /// rejects (`new_child == parent` or `new_child` is an ancestor
    /// of `parent` — the parent chain is walked capped at the arena
    /// size, as in `insert_before`). Replacing a node with itself is
    /// a safe no-op returning `true` (checked after the direct-child
    /// guard, mirroring `insert_before`'s before-itself rule). On
    /// success `new_child` is inserted just before `old_child`
    /// (detaching it from any old parent first, via `insert_before`)
    /// and `old_child` is detached from `parent`. (Task 29.)
    pub fn replace_child(
        &mut self,
        parent: DomNodeId,
        new_child: DomNodeId,
        old_child: DomNodeId,
    ) -> bool {
        if parent.0 >= self.nodes.len()
            || new_child.0 >= self.nodes.len()
            || old_child.0 >= self.nodes.len()
            || new_child == self.root
        {
            return false;
        }
        if matches!(self.nodes[parent.0].kind, NodeKind::Text(_)) {
            return false;
        }
        if !self.nodes[parent.0].children.contains(&old_child) {
            return false;
        }
        if new_child == old_child {
            return true;
        }
        if new_child == parent {
            return false;
        }
        let mut cur = parent;
        for _ in 0..=self.nodes.len() {
            if cur == new_child {
                return false;
            }
            match self.nodes[cur.0].parent {
                Some(next) => cur = next,
                None => break,
            }
        }
        // `insert_before` detaches `new_child` from its old parent
        // and inserts it just before `old_child`; its own cycle
        // guard re-checks the same conditions defensively. The
        // index is computed after the detach, so a move within the
        // same parent cannot shift the target (Task 28).
        if !self.insert_before(parent, new_child, Some(old_child)) {
            return false;
        }
        self.remove_node(old_child);
        true
    }

    /// Replaces `target` under its parent with `new_node`, so the
    /// caller needs no parent reference. Returns `false` without
    /// mutating when `target` is out of range, `target` has no
    /// parent (detached or root), or `new_node == target` (a safe
    /// self no-op). Otherwise delegates to `replace_child`, so
    /// the valid-index, non-root, cycle, and move guards all
    /// apply. (Task 39.)
    pub fn replace_with_node(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool {
        if target.0 >= self.nodes.len() || new_node == target {
            return false;
        }
        let Some(parent) = self.nodes[target.0].parent else {
            return false;
        };
        self.replace_child(parent, new_node, target)
    }

    /// Detaches every child of `parent` (each child's `parent`
    /// set to `None`) and clears the child list. Callers must
    /// have range-checked `parent` first; each child is itself
    /// range-checked before its `parent` is cleared, so a stale
    /// id in the list can never panic. (Task 40.)
    fn detach_all_children(&mut self, parent: DomNodeId) {
        let parent_connected = self.is_connected(parent);
        let children: Vec<DomNodeId> = std::mem::take(&mut self.nodes[parent.0].children);
        for child in children {
            if child.0 < self.nodes.len() {
                self.nodes[child.0].parent = None;
                if parent_connected {
                    self.clear_focus_in_subtree(child);
                }
            }
        }
    }

    /// Replaces all children of `parent` with `new_child`, or
    /// empties `parent` when `new_child` is `None`. Returns
    /// `false` without mutating when `parent` is out of range
    /// or a text node. With `None`: emptying an already-empty
    /// parent is a safe no-op returning `false`; otherwise every
    /// current child is detached and the child list is cleared,
    /// returning `true`. With `Some(nc)`: everything is
    /// validated before anything is mutated — `nc` must be in
    /// arena range, not the root, and not `parent` or an ancestor
    /// of `parent` (cycle guard, the parent chain walked capped
    /// at the arena size, as in `insert_before`); a failed check
    /// returns `false` without mutation. When `nc` is already
    /// the only child it is a safe no-op returning `false`.
    /// Otherwise `nc` is detached from its old parent first (via
    /// `remove_node`), the parent's remaining children are
    /// detached, and `nc` is attached as the parent's only
    /// child. The `[nc]` no-op check runs before the detach
    /// steps, so detaching the parent's children cannot remove
    /// `nc` itself. (Task 40.)
    pub fn replace_children(&mut self, parent: DomNodeId, new_child: Option<DomNodeId>) -> bool {
        if parent.0 >= self.nodes.len() {
            return false;
        }
        if matches!(self.nodes[parent.0].kind, NodeKind::Text(_)) {
            return false;
        }
        match new_child {
            None => {
                if self.nodes[parent.0].children.is_empty() {
                    return false;
                }
                self.detach_all_children(parent);
                true
            }
            Some(nc) => {
                if nc.0 >= self.nodes.len() || nc == self.root || nc == parent {
                    return false;
                }
                let mut cur = parent;
                for _ in 0..=self.nodes.len() {
                    if cur == nc {
                        return false;
                    }
                    match self.nodes[cur.0].parent {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
                if self.nodes[parent.0].children.as_slice() == [nc] {
                    return false;
                }
                self.remove_node(nc);
                self.detach_all_children(parent);
                self.nodes[parent.0].children.push(nc);
                self.nodes[nc.0].parent = Some(parent);
                true
            }
        }
    }

    /// True when the element's children already are exactly the
    /// plain-text form `set_text_content` would produce for
    /// `text`: no children for empty text, or a single text
    /// child holding `text`. Lets callers skip a same-value
    /// write only when no element children would be left
    /// behind (issue #49).
    pub fn is_plain_text_content(&self, id: DomNodeId, text: &str) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        match self.nodes[id.0].children.as_slice() {
            [] => text.is_empty(),
            [only] => {
                only.0 < self.nodes.len()
                    && matches!(&self.nodes[only.0].kind, NodeKind::Text(t) if t == text)
            }
            _ => false,
        }
    }

    /// True when the element has no element children (text
    /// children or none). Used by the `textContent` setter's
    /// same-value no-op for the current <title>, whose parsed
    /// text may live only in the title cache.
    pub fn has_no_element_children(&self, id: DomNodeId) -> bool {
        id.0 < self.nodes.len()
            && self.nodes[id.0]
                .children
                .iter()
                .all(|c| c.0 < self.nodes.len() && matches!(self.nodes[c.0].kind, NodeKind::Text(_)))
    }

    /// Replaces the element's text content: detaches ALL
    /// existing children — element children included (issue
    /// #49) — clearing each removed child's parent link so
    /// saved references report disconnected, then appends a
    /// single new text node, if `text` is non-empty.
    pub fn set_text_content(&mut self, id: DomNodeId, text: String) {
        self.detach_all_children(id);
        if !text.is_empty() {
            self.append_text(id, text.clone());
        }
        // Keep the cached tab/snapshot title in sync when the
        // edited element is the document's current <title>
        // (PR #33 review P2): clearing the title element's text
        // must clear the cache too. A detached title element must
        // not touch document-wide title state (PR #33 follow-up
        // review P2).
        if self.is_current_title_element(id) {
            self.title = text;
            self.title_materialized = true;
        }
    }

    pub fn append_element(
        &mut self,
        parent: DomNodeId,
        tag: &str,
        attrs: HashMap<String, String>,
    ) -> DomNodeId {
        let tag_lower = tag.to_ascii_lowercase();
        let role = infer_semantic_role(&tag_lower, &attrs);
        let agent_id = role.map(|_| {
            let aid = AgentNodeId(self.next_agent_id);
            self.next_agent_id += 1;
            aid
        });
        let value = attrs.get("value").cloned();
        let checked = if attrs.contains_key("checked") {
            Some(true)
        } else if matches!(role, Some(SemanticRole::Checkbox | SemanticRole::Radio)) {
            Some(false)
        } else {
            None
        };

        let id = DomNodeId(self.nodes.len());
        if let Some(aid) = agent_id {
            self.agent_index.insert(aid, id);
        }

        self.nodes.push(DomNode {
            id,
            parent: Some(parent),
            children: Vec::new(),
            kind: NodeKind::Element {
                tag: tag_lower,
                attrs,
            },
            agent_id,
            role,
            value,
            checked,
            focused: false,
        });
        self.nodes[parent.0].children.push(id);
        id
    }

    pub fn append_text(&mut self, parent: DomNodeId, text: impl Into<String>) -> DomNodeId {
        let text = text.into();
        let id = DomNodeId(self.nodes.len());
        let parent_has_role = self.nodes[parent.0].role.is_some();
        let (role, agent_id) = if !parent_has_role && !text.trim().is_empty() {
            let aid = AgentNodeId(self.next_agent_id);
            self.next_agent_id += 1;
            self.agent_index.insert(aid, id);
            (Some(SemanticRole::Text), Some(aid))
        } else {
            (None, None)
        };

        self.nodes.push(DomNode {
            id,
            parent: Some(parent),
            children: Vec::new(),
            kind: NodeKind::Text(text),
            agent_id,
            role,
            value: None,
            checked: None,
            focused: false,
        });
        self.nodes[parent.0].children.push(id);
        id
    }

    /// Collects visible descendant text for accessible name computation.
    pub fn inner_text(&self, id: DomNodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out.trim().to_string()
    }

    fn collect_text(&self, id: DomNodeId, out: &mut String) {
        match &self.nodes[id.0].kind {
            NodeKind::Text(t) => {
                if !out.is_empty() && !t.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(t.trim());
            }
            _ => {
                for &child in &self.nodes[id.0].children {
                    self.collect_text(child, out);
                }
            }
        }
    }

    /// Minimal lightweight HTML parser sufficient to build a live arena DOM for prototyping
    /// and integration tests; swap with a full WHATWG tokenizer/tree-builder as needed.
    pub fn parse_simple_html(url: impl Into<String>, html: &str) -> Self {
        let mut doc = Document::new(url);
        let mut stack = vec![doc.root];
        let bytes = html.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            if bytes[i] == b'<' {
                if let Some(close_rel) = find_tag_end(&html[i..]) {
                    let raw_tag = html[i + 1..i + close_rel].trim();
                    i += close_rel + 1;

                    if raw_tag.is_empty() || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
                        continue;
                    }
                    if let Some(closing) = raw_tag.strip_prefix('/') {
                        let closing_name = closing.trim().to_ascii_lowercase();
                        while stack.len() > 1 {
                            let top = *stack.last().unwrap();
                            stack.pop();
                            if matches!(&doc.get(top).kind, NodeKind::Element { tag, .. } if *tag == closing_name) {
                                break;
                            }
                        }
                        continue;
                    }

                    let self_closing = raw_tag.ends_with('/');
                    let cleaned = raw_tag.trim_end_matches('/').trim();
                    let (tag, attrs) = parse_tag_and_attrs(cleaned);
                    let parent = *stack.last().unwrap();
                    let new_id = doc.append_element(parent, &tag, attrs);

                    // Raw-text elements: a <script> / <style> body may
                    // contain '<' (e.g. `i < 3`), so scan directly to the
                    // matching case-insensitive closing tag instead of
                    // stopping at the first '<'. The body is never added
                    // as a visible DOM text node; <script> bodies are
                    // collected in `doc.scripts`, <style> bodies in
                    // `doc.stylesheets`. The element is not pushed on the
                    // stack: its raw body is consumed here and the
                    // closing tag with it.
                    if !self_closing && matches!(tag.as_str(), "script" | "style") {
                        let closing = format!("</{tag}>");
                        let rest_lower = html[i..].to_ascii_lowercase();
                        match rest_lower.find(&closing) {
                            Some(rel) => {
                                let body = &html[i..i + rel];
                                if !body.trim().is_empty() {
                                    if tag == "script" {
                                        doc.scripts.push(body.trim().to_string());
                                    } else {
                                        doc.stylesheets.push(body.trim().to_string());
                                    }
                                }
                                i += rel + closing.len();
                            }
                            None => {
                                let body = &html[i..];
                                if !body.trim().is_empty() {
                                    if tag == "script" {
                                        doc.scripts.push(body.trim().to_string());
                                    } else {
                                        doc.stylesheets.push(body.trim().to_string());
                                    }
                                }
                                i = html.len();
                            }
                        }
                        continue;
                    }

                    let is_void = matches!(
                        tag.as_str(),
                        "input" | "img" | "br" | "hr" | "meta" | "link"
                    );
                    if !self_closing && !is_void {
                        stack.push(new_id);
                    }
                    continue;
                }
            }

            let next_lt = html[i..].find('<').map(|p| i + p).unwrap_or(html.len());
            let text_chunk = &html[i..next_lt];
            i = next_lt;

            if !text_chunk.trim().is_empty() {
                let parent = *stack.last().unwrap();
                if matches!(&doc.get(parent).kind, NodeKind::Element { tag, .. } if tag == "title") {
                    doc.title = decode_character_references(text_chunk.trim());
                } else if matches!(&doc.get(parent).kind, NodeKind::Element { tag, .. } if tag == "script") {
                    // Inline script body: collected for the sandboxed JS runtime,
                    // never added as a visible DOM text node. Raw text:
                    // character references stay literal (bug #64).
                    doc.scripts.push(text_chunk.trim().to_string());
                } else if !matches!(&doc.get(parent).kind, NodeKind::Element { tag, .. } if tag == "style") {
                    doc.append_text(parent, decode_character_references(text_chunk.trim()));
                }
            }
        }

        doc
    }
}

/// Byte offset of the `>` closing the tag that starts at the
/// beginning of `input` (which starts with `<`), or `None` when
/// the tag is unterminated. A `>` inside a single- or
/// double-quoted attribute value does not close the tag
/// (bug #50), so `<div title="2 > 1" id="x">` scans to the
/// final `>`. Comments, declarations, processing instructions,
/// and closing tags carry no quoted attributes, so they keep
/// the plain first-`>` scan (a quote inside a comment must not
/// swallow the rest of the document).
fn find_tag_end(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    if matches!(bytes.get(1), Some(b'!') | Some(b'?') | Some(b'/')) {
        return input.find('>');
    }
    // Explicit attribute-value state machine (PR #67 reviews):
    // a quote only opens a quoted value as the first byte of
    // a value after `=`. Inside an already-started unquoted
    // value, quotes and `=` are part of the value per HTML
    // unquoted-value recovery (`title=O'Reilly`, `title=a='b`).
    #[derive(PartialEq)]
    enum Scan {
        InTag,
        BeforeValue,
        Quoted(u8),
        Unquoted,
    }
    let mut state = Scan::InTag;
    for (idx, &b) in bytes.iter().enumerate().skip(1) {
        match state {
            Scan::Quoted(q) => {
                if b == q {
                    state = Scan::InTag;
                }
            }
            Scan::Unquoted => {
                if b == b'>' {
                    return Some(idx);
                }
                if b.is_ascii_whitespace() {
                    state = Scan::InTag;
                }
            }
            Scan::BeforeValue => match b {
                b'"' | b'\'' => state = Scan::Quoted(b),
                b'>' => return Some(idx),
                _ if b.is_ascii_whitespace() => {}
                _ => state = Scan::Unquoted,
            },
            Scan::InTag => match b {
                b'=' => state = Scan::BeforeValue,
                b'>' => return Some(idx),
                _ => {}
            },
        }
    }
    None
}

enum SimpleSelector {
    Id(String),
    Class(String),
    Tag(String),
}

fn parse_simple_selector(selector: &str) -> Option<SimpleSelector> {
    let selector = selector.trim();
    if selector.is_empty() {
        return None;
    }
    // Reject anything with selector syntax beyond a single simple
    // token: whitespace, combinators, attribute brackets, commas,
    // pseudo-classes, or a second simple selector glued on.
    if selector
        .chars()
        .any(|c| c.is_ascii_whitespace() || matches!(c, '>' | '+' | '~' | ',' | '[' | ']' | ':' | '*'))
    {
        return None;
    }
    if let Some(id) = selector.strip_prefix('#') {
        if id.is_empty() || id.contains(['.', '#']) {
            return None;
        }
        return Some(SimpleSelector::Id(id.to_string()));
    }
    if let Some(class) = selector.strip_prefix('.') {
        if class.is_empty() || class.contains(['.', '#']) {
            return None;
        }
        return Some(SimpleSelector::Class(class.to_string()));
    }
    // Plain tag name: letters, digits, hyphens only.
    if !selector
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    Some(SimpleSelector::Tag(selector.to_ascii_lowercase()))
}

/// Whether `node` is an element matching a parsed simple selector.
/// Non-elements never match.
fn matches_simple_selector(node: &DomNode, selector: &SimpleSelector) -> bool {
    match (&node.kind, selector) {
        (NodeKind::Element { attrs, .. }, SimpleSelector::Id(id)) => {
            attrs.get("id").map(|v| v.as_str()) == Some(id.as_str())
        }
        (NodeKind::Element { attrs, .. }, SimpleSelector::Class(class)) => attrs
            .get("class")
            .map(|v| v.split_ascii_whitespace().any(|t| t == class))
            .unwrap_or(false),
        (NodeKind::Element { tag, .. }, SimpleSelector::Tag(tag_name)) => tag == tag_name,
        _ => false,
    }
}

fn infer_semantic_role(tag: &str, attrs: &HashMap<String, String>) -> Option<SemanticRole> {
    if let Some(aria_role) = attrs.get("role") {
        match aria_role.as_str() {
            "button" => return Some(SemanticRole::Button),
            "link" => return Some(SemanticRole::Link),
            "dialog" => return Some(SemanticRole::Dialog),
            "navigation" => return Some(SemanticRole::Navigation),
            _ => {}
        }
    }
    match tag {
        "button" => Some(SemanticRole::Button),
        "a" if attrs.contains_key("href") => Some(SemanticRole::Link),
        "input" => {
            let input_type = attrs.get("type").map(|s| s.as_str()).unwrap_or("text");
            match input_type {
                "password" => Some(SemanticRole::TextInput { is_password: true }),
                "checkbox" => Some(SemanticRole::Checkbox),
                "radio" => Some(SemanticRole::Radio),
                "submit" | "button" => Some(SemanticRole::Button),
                "hidden" => None,
                _ => Some(SemanticRole::TextInput { is_password: false }),
            }
        }
        "textarea" => Some(SemanticRole::TextArea),
        "select" => Some(SemanticRole::Select),
        "dialog" => Some(SemanticRole::Dialog),
        "nav" => Some(SemanticRole::Navigation),
        "img" => Some(SemanticRole::Image),
        "canvas" => Some(SemanticRole::Canvas),
        "h1" => Some(SemanticRole::Heading { level: 1 }),
        "h2" => Some(SemanticRole::Heading { level: 2 }),
        "h3" => Some(SemanticRole::Heading { level: 3 }),
        "p" | "span" | "li" | "label" => Some(SemanticRole::Text),
        _ => None,
    }
}

/// Decode HTML character references in `input` (bug #64):
/// common named references (`&amp;`, `&lt;`, …), decimal
/// (`&#169;`), and hex (`&#x201C;`) numeric references. Unknown
/// or malformed references stay literal, as does a bare `&`.
/// Applied to normal text, `<title>`, and attribute values —
/// never to raw `<script>` / `<style>` bodies. This is a
/// deliberately small table for a prototype parser, not the
/// full WHATWG named-reference list.
fn decode_character_references(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // A reference is `&` + up to 10 chars + `;`.
        let semi = after.find(';').filter(|&p| p <= 10);
        let decoded = semi.and_then(|p| {
            let body = &after[..p];
            let ch = if let Some(hex) =
                body.strip_prefix("#x").or_else(|| body.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = body.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                named_character_reference(body)
            };
            ch.map(|c| (c, p))
        });
        match decoded {
            Some((ch, p)) => {
                out.push(ch);
                rest = &after[p + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn named_character_reference(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "copy" => '\u{00A9}',
        "reg" => '\u{00AE}',
        "trade" => '\u{2122}',
        "hellip" => '\u{2026}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "laquo" => '\u{00AB}',
        "raquo" => '\u{00BB}',
        "times" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "plusmn" => '\u{00B1}',
        "deg" => '\u{00B0}',
        "micro" => '\u{00B5}',
        "para" => '\u{00B6}',
        "middot" => '\u{00B7}',
        "bull" => '\u{2022}',
        "dagger" => '\u{2020}',
        "permil" => '\u{2030}',
        "prime" => '\u{2032}',
        "Prime" => '\u{2033}',
        "larr" => '\u{2190}',
        "uarr" => '\u{2191}',
        "rarr" => '\u{2192}',
        "darr" => '\u{2193}',
        "harr" => '\u{2194}',
        "euro" => '\u{20AC}',
        "pound" => '\u{00A3}',
        "yen" => '\u{00A5}',
        "cent" => '\u{00A2}',
        "sect" => '\u{00A7}',
        "uml" => '\u{00A8}',
        "ordf" => '\u{00AA}',
        "ordm" => '\u{00BA}',
        "iexcl" => '\u{00A1}',
        "iquest" => '\u{00BF}',
        "szlig" => '\u{00DF}',
        "agrave" => '\u{00E0}',
        "aacute" => '\u{00E1}',
        "eacute" => '\u{00E9}',
        "ccedil" => '\u{00E7}',
        "ntilde" => '\u{00F1}',
        "ouml" => '\u{00F6}',
        "uuml" => '\u{00FC}',
        _ => return None,
    })
}

fn parse_tag_and_attrs(input: &str) -> (String, HashMap<String, String>) {
    let mut chars = input.chars().peekable();
    let mut tag = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            break;
        }
        tag.push(c.to_ascii_lowercase());
        chars.next();
    }

    let mut attrs = HashMap::new();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key.push(c.to_ascii_lowercase());
            chars.next();
        }
        if key.is_empty() {
            break;
        }

        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }

        let value = if chars.peek() == Some(&'=') {
            chars.next();
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            let quote = match chars.peek().copied() {
                Some('"') | Some('\'') => chars.next(),
                _ => None,
            };
            let mut val = String::new();
            while let Some(c) = chars.next() {
                if let Some(q) = quote {
                    if c == q {
                        break;
                    }
                } else if c.is_whitespace() {
                    break;
                }
                val.push(c);
            }
            val
        } else {
            String::new()
        };

        attrs.insert(key, decode_character_references(&value));
    }

    (tag, attrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_with_less_than_operator_parses_intact() {
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><head><script>for (let i = 0; i < 3; i++) { total += i; }</script></head>\
             <body><p id=\"status\">Pending</p>\
             <SCRIPT>var x = 1 < 2;</SCRIPT></body></html>",
        );
        assert_eq!(
            doc.scripts.len(),
            2,
            "both scripts must be collected, got {:?}",
            doc.scripts
        );
        assert_eq!(
            doc.scripts[0],
            "for (let i = 0; i < 3; i++) { total += i; }"
        );
        assert_eq!(doc.scripts[1], "var x = 1 < 2;");
        // Script bodies are never visible DOM text, and elements after a
        // script still parse (the naive '<' scan used to swallow them).
        assert!(
            !doc.inner_text(doc.root).contains("for (let i"),
            "script body must not appear as visible text"
        );
        assert!(
            doc.get_element_by_id("status").is_some(),
            "element after <script> must still parse"
        );
    }

    #[test]
    fn style_body_ignored_and_following_content_parses() {
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><head><style>p { color: red; } a < b { font-weight: bold; }</style></head>\
             <body><p>Hi</p></body></html>",
        );
        assert!(doc.scripts.is_empty(), "style must not be collected as a script");
        assert_eq!(doc.inner_text(doc.root), "Hi");
    }

    #[test]
    fn style_blocks_collected_in_stylesheets_not_dom_text() {
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><head><style>.a { color: red; }</style></head>\
             <body><p>Hi</p></body></html>",
        );
        assert_eq!(
            doc.stylesheets,
            vec![".a { color: red; }".to_string()],
            "the <style> body must be collected in doc.stylesheets, got {:?}",
            doc.stylesheets
        );
        assert!(
            !doc.inner_text(doc.root).contains(".a"),
            "style text must never appear as visible DOM text, got {:?}",
            doc.inner_text(doc.root)
        );
        assert!(
            !doc.inner_text(doc.root).contains("color: red"),
            "style declarations must never appear as visible DOM text, got {:?}",
            doc.inner_text(doc.root)
        );
        assert!(doc.scripts.is_empty(), "style must not be collected as a script");
    }

    #[test]
    fn create_append_and_remove_node_updates_tree_without_reusing_agent_ids() {
        let mut doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><p>Hi</p></body></html>",
        );
        // Detached creation: parentless, but already has an agent id.
        let btn = doc.create_detached_element("button");
        assert_eq!(
            doc.get(btn).parent,
            None,
            "a freshly created element must start detached"
        );
        let first_agent = doc
            .get(btn)
            .agent_id
            .expect("a <button> must get an AgentNodeId on creation");

        // Append: visible under the root.
        doc.append_child(doc.root, btn);
        assert_eq!(doc.get(btn).parent, Some(doc.root));
        assert!(
            doc.get(doc.root).children.contains(&btn),
            "appended button must be in the root's children"
        );

        // Remove: detached again, agent id kept (never reused).
        doc.remove_node(btn);
        assert_eq!(doc.get(btn).parent, None, "removed node must be detached");
        assert!(
            !doc.get(doc.root).children.contains(&btn),
            "removed button must leave the root's children"
        );

        // A second creation allocates a strictly greater agent id.
        let btn2 = doc.create_detached_element("button");
        let second_agent = doc
            .get(btn2)
            .agent_id
            .expect("a second <button> must get an AgentNodeId");
        assert!(
            second_agent.0 > first_agent.0,
            "AgentNodeIds must be monotonic and never reused: first {first_agent:?}, second {second_agent:?}"
        );

        // Root removal and self-append are safe no-ops.
        let root_children_before = doc.get(doc.root).children.clone();
        doc.remove_node(doc.root);
        assert_eq!(doc.get(doc.root).parent, None, "root stays parentless");
        assert_eq!(
            doc.get(doc.root).children, root_children_before,
            "remove_node(root) must not touch the root's children"
        );
        doc.append_child(doc.root, doc.root);
        assert_eq!(
            doc.get(doc.root).children, root_children_before,
            "append_child(root, root) must be a safe no-op"
        );
        doc.append_child(btn2, btn2);
        assert_eq!(
            doc.get(btn2).parent, None,
            "append_child(node, node) must be a safe no-op"
        );
    }

    #[test]
    fn get_element_by_id_ignores_detached_nodes_and_query_selector_finds_connected() {
        let mut doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><div id=\"card\" class=\"card\">Box</div>\
             <p id=\"target\" class=\"note\">First</p>\
             <span class=\"note\">Second</span></body></html>",
        );
        let target = doc
            .get_element_by_id("target")
            .expect("connected #target must be found");
        assert_eq!(
            doc.query_selector("#target"),
            Some(target),
            "querySelector('#target') must find the connected node"
        );
        assert_eq!(
            doc.query_selector(".note"),
            Some(target),
            "querySelector('.note') must find the first .note in document order"
        );
        let card = doc.get_element_by_id("card").expect("connected #card");
        assert_eq!(
            doc.query_selector(".card"),
            Some(card),
            "querySelector('.card') must find #card"
        );
        assert_eq!(
            doc.query_selector("p"),
            Some(target),
            "querySelector('p') must find the <p>"
        );
        assert_eq!(
            doc.query_selector("P"),
            Some(target),
            "tag matching must be case-insensitive"
        );

        // Detached nodes are invisible to both queries: remove #target.
        doc.remove_node(target);
        assert_eq!(
            doc.get_element_by_id("target"),
            None,
            "get_element_by_id must not return a removed node (Task 17 quirk)"
        );
        assert_eq!(
            doc.query_selector("#target"),
            None,
            "querySelector('#target') must not return a removed node"
        );
        assert_eq!(
            doc.query_selector("p"),
            None,
            "querySelector('p') must not return a removed <p>"
        );
        let span = doc
            .query_selector(".note")
            .expect("the still-connected <span class=\"note\"> must be found");
        assert_ne!(span, target, "the remaining .note must be the <span>, not #target");

        // A freshly created detached element is invisible until appended.
        let dyn_btn = doc.create_detached_element("button");
        doc.set_attribute(dyn_btn, "id".to_string(), "dyn".to_string());
        assert_eq!(
            doc.get_element_by_id("dyn"),
            None,
            "a detached element must not be found by id"
        );
        assert_eq!(
            doc.query_selector("#dyn"),
            None,
            "a detached element must not be found by querySelector"
        );
        doc.append_child(doc.root, dyn_btn);
        assert_eq!(
            doc.get_element_by_id("dyn"),
            Some(dyn_btn),
            "an appended element must become findable"
        );
        assert_eq!(
            doc.query_selector("#dyn"),
            Some(dyn_btn),
            "an appended element must become findable by querySelector"
        );

        // Empty and unsupported complex selectors return None cleanly.
        for bad in ["", "#", ".", "div.card", "div p", "div > p", "p.note", "[id=card]", "p:first-child", "*"] {
            assert_eq!(
                doc.query_selector(bad),
                None,
                "unsupported selector {bad:?} must return None"
            );
        }
        assert_eq!(
            doc.query_selector("#missing"),
            None,
            "a missing id must return None"
        );
        assert_eq!(
            doc.query_selector(".missing"),
            None,
            "a missing class must return None"
        );
        assert_eq!(
            doc.query_selector("table"),
            None,
            "a missing tag must return None"
        );
    }

    #[test]
    fn quoted_greater_than_in_attribute_does_not_truncate_tag() {
        // Bug #50: the start-tag scanner must find the closing '>'
        // outside quoted attribute values, for both quote styles,
        // and keep attributes that follow the quoted value.
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body>\
             <div title=\"2 > 1\" id=\"result\">Pass</div>\
             <p title='a > b' id='single'>Single</p>\
             </body></html>",
        );
        let result = doc
            .get_element_by_id("result")
            .expect("id after a double-quoted '>' must survive parsing");
        assert_eq!(
            doc.get_attribute(result, "title").as_deref(),
            Some("2 > 1"),
            "double-quoted attribute value must keep its '>'"
        );
        assert_eq!(doc.inner_text(result), "Pass");
        let single = doc
            .get_element_by_id("single")
            .expect("id after a single-quoted '>' must survive parsing");
        assert_eq!(
            doc.get_attribute(single, "title").as_deref(),
            Some("a > b"),
            "single-quoted attribute value must keep its '>'"
        );
        assert_eq!(doc.inner_text(single), "Single");
        // An apostrophe inside an unquoted value is part of the
        // value, not a quote opener (PR #67 review P2): the tag
        // must still end at its real '>' and the sibling parse.
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><p id=\"name\" title=O'Reilly>Name</p>\
             <p id=\"after\">After</p></body></html>",
        );
        let name = doc
            .get_element_by_id("name")
            .expect("element with unquoted apostrophe value must parse");
        assert_eq!(
            doc.get_attribute(name, "title").as_deref(),
            Some("O'Reilly"),
            "unquoted value must keep its apostrophe"
        );
        assert!(
            doc.get_element_by_id("after").is_some(),
            "sibling after unquoted apostrophe value must survive"
        );
        // An '=' inside an unquoted value is also part of the
        // value; a quote after it must not open quote mode
        // either (PR #67 follow-up review).
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><p id=\"eq\" title=a='b>Eq</p>\
             <p id=\"after2\">After</p></body></html>",
        );
        let eq = doc
            .get_element_by_id("eq")
            .expect("element with '=' in unquoted value must parse");
        assert_eq!(
            doc.get_attribute(eq, "title").as_deref(),
            Some("a='b"),
            "unquoted value must keep its '=' and apostrophe"
        );
        assert!(
            doc.get_element_by_id("after2").is_some(),
            "sibling after '='-in-unquoted-value must survive"
        );
    }

    #[test]
    fn character_references_decode_in_text_and_attributes_not_raw_text() {
        // Bug #64: named + numeric references decode in normal
        // text, title, and quoted attributes; script/style raw
        // bodies stay literal; unknown references stay literal.
        let doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><head><title>Tea &amp; Coffee</title>\
             <style>.x::after { content: \"&amp;\"; }</style>\
             <script>var s = \"&amp;\";</script></head>\
             <body><p id=\"label\" title=\"Fish &amp; Chips &#8212; &#x201C;best&#x201D;\">\
             Tea &amp; Coffee &lt;3 &#169; &unknown;</p></body></html>",
        );
        assert_eq!(doc.title, "Tea & Coffee", "title references must decode");
        let label = doc.get_element_by_id("label").expect("#label must parse");
        assert_eq!(
            doc.get_attribute(label, "title").as_deref(),
            Some("Fish & Chips \u{2014} \u{201C}best\u{201D}"),
            "quoted attribute references (named, decimal, hex) must decode"
        );
        assert_eq!(
            doc.inner_text(label),
            "Tea & Coffee <3 \u{00A9} &unknown;",
            "text references must decode; unknown ones stay literal"
        );
        assert!(
            doc.scripts.iter().any(|s| s.contains("\"&amp;\"")),
            "script raw text must not decode, got {:?}",
            doc.scripts
        );
        assert!(
            doc.stylesheets.iter().any(|s| s.contains("\"&amp;\"")),
            "style raw text must not decode, got {:?}",
            doc.stylesheets
        );
    }

    #[test]
    fn nonbreaking_space_class_token_consistent_across_readers_and_writers() {
        // Bug #51: classList tokenizes on ASCII whitespace only
        // (PR #44), so "a\u{a0}b" is ONE token. Class-name
        // queries, selector matching, and legacy class edits
        // must agree instead of splitting on Unicode whitespace.
        let mut doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><div id=\"box\">Box</div></body></html>",
        );
        let box_id = doc.get_element_by_id("box").expect("#box must parse");
        assert!(doc.class_list_add(box_id, "a\u{a0}b"));
        assert!(doc.class_list_contains(box_id, "a\u{a0}b"));
        assert!(
            doc.get_elements_by_class_name(doc.root, "a").is_empty(),
            "half of an NBSP token must not match a class-name query"
        );
        assert_eq!(
            doc.get_elements_by_class_name(doc.root, "a\u{a0}b"),
            vec![box_id],
            "the whole NBSP token must match a class-name query"
        );
        assert_eq!(
            doc.query_selector(".a"),
            None,
            "half of an NBSP token must not match a class selector"
        );
        // An unrelated legacy edit must not split the token.
        doc.add_class(box_id, "other");
        assert!(
            doc.class_list_contains(box_id, "a\u{a0}b"),
            "legacy add_class must preserve the NBSP token, class={:?}",
            doc.get_attribute(box_id, "class")
        );
        assert!(doc.class_list_contains(box_id, "other"));
        doc.remove_class(box_id, "other");
        assert!(
            doc.class_list_contains(box_id, "a\u{a0}b"),
            "legacy remove_class must preserve the NBSP token, class={:?}",
            doc.get_attribute(box_id, "class")
        );
        assert!(!doc.class_list_contains(box_id, "other"));
    }

    #[test]
    fn scoped_query_selector_stops_at_first_match_in_document_order() {
        // Bug #53: find_within must stop at the first match
        // instead of materializing the whole subtree first.
        // Document order is preserved (nested earlier match wins
        // over a later sibling), and a corrupted cycle after the
        // match is never walked.
        let mut doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><div id=\"scope\">\
             <section><span class=\"hit\" id=\"nested\">N</span></section>\
             <span class=\"hit\" id=\"later\">L</span>\
             <div id=\"loopy\"></div>\
             </div></body></html>",
        );
        let scope = doc.get_element_by_id("scope").expect("#scope");
        let nested = doc.get_element_by_id("nested").expect("#nested");
        assert_eq!(
            doc.query_selector_within(scope, ".hit"),
            Some(nested),
            "first match in document order must win"
        );
        // Corrupt the tree: #loopy becomes its own child. A
        // whole-subtree walk would never terminate; an
        // early-exit search returns before reaching it.
        let loopy = doc.get_element_by_id("loopy").expect("#loopy");
        doc.nodes[loopy.0].children.push(loopy);
        assert_eq!(
            doc.query_selector_within(scope, ".hit"),
            Some(nested),
            "search must return at the first match without walking the rest"
        );
        assert_eq!(
            doc.query_selector_within(scope, ".missing"),
            None,
            "no-match search must terminate even on a corrupted cycle"
        );
    }

    #[test]
    fn removing_focused_element_clears_focus_before_reinsertion() {
        // Bug #48: removal (of the element or an ancestor) must
        // clear focus, so reinsertion without an explicit focus
        // call does not resurrect it. Ordinary connected moves
        // keep focus.
        let mut doc = Document::parse_simple_html(
            "https://example.test/",
            "<html><body><div id=\"wrap\"><input id=\"field\" type=\"text\"></div>\
             <div id=\"elsewhere\"></div></body></html>",
        );
        let field = doc.get_element_by_id("field").expect("#field");
        let wrap = doc.get_element_by_id("wrap").expect("#wrap");
        let elsewhere = doc.get_element_by_id("elsewhere").expect("#elsewhere");
        let body = doc.body_element().expect("body");

        assert!(doc.focus_element(field));
        assert_eq!(doc.active_element(), Some(field));
        // Connected move: focus survives.
        doc.append_child(elsewhere, field);
        assert_eq!(
            doc.active_element(),
            Some(field),
            "moving within the connected tree must keep focus"
        );
        // Remove an ancestor of the focused element.
        doc.append_child(wrap, field);
        assert!(doc.remove_node(wrap));
        assert_eq!(
            doc.active_element(),
            Some(body),
            "removing a focused element's ancestor must clear focus"
        );
        // Reinsert without focus(): must stay unfocused.
        doc.append_child(body, wrap);
        assert_eq!(
            doc.active_element(),
            Some(body),
            "reinsertion must not restore old focus"
        );
        assert!(!doc.get(field).focused, "focused flag must be cleared");
        // Explicit focus works again; direct removal clears too.
        assert!(doc.focus_element(field));
        assert!(doc.remove_node(field));
        doc.append_child(body, field);
        assert_eq!(
            doc.active_element(),
            Some(body),
            "direct removal + reinsertion must not restore focus"
        );
        // Connected -> detached move clears focus too.
        assert!(doc.focus_element(field));
        let detached_parent = doc.create_detached_element("div");
        doc.append_child(detached_parent, field);
        doc.append_child(body, field);
        assert_eq!(
            doc.active_element(),
            Some(body),
            "connected-to-detached move must clear focus"
        );
        // detach_all_children path (replaceChildren) clears focus.
        assert!(doc.focus_element(field));
        assert!(doc.replace_children(body, None));
        doc.append_child(body, field);
        assert_eq!(
            doc.active_element(),
            Some(body),
            "replaceChildren detaching the focused element must clear focus"
        );
    }
}
