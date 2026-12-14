//! Connected-tree queries and traversal: `querySelector`,
//! element/sibling accessors, `documentElement`/`head`/`body`/
//! `title`, and visible-text collection.

use crate::arena::{Document, DomNode, DomNodeId, NodeKind};
use crate::selector::CssSelector;

impl Document {
    /// Finds the first element whose `id` attribute equals `id`,
    /// traversing depth-first from `self.root` only. Detached or
    /// removed nodes live on in the arena but are unreachable from
    /// the root, so they are never returned (the Task 17 quirk where
    /// the old arena scan still found removed nodes).
    pub fn get_element_by_id(&self, id: &str) -> Option<DomNodeId> {
        self.find_connected(|n| match &n.kind {
            NodeKind::Element { attrs, .. } => attrs.get("id").map(|v| v.as_str()) == Some(id),
            _ => false,
        })
    }

    /// Finds the first connected `<a>` with an exact `name` match in document order.
    pub fn get_anchor_by_name(&self, name: &str) -> Option<DomNodeId> {
        self.find_connected(|n| match &n.kind {
            NodeKind::Element { tag, attrs, .. } => {
                tag == "a" && attrs.get("name").map(|v| v.as_str()) == Some(name)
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
        let parsed = CssSelector::parse(selector)?;
        self.find_connected(|n| parsed.matches_node(n))
    }

    /// All connected nodes matching `selector`, in document tree order
    /// (pre-order traversal from the root). Returns an empty vec for
    /// empty/invalid selectors and when nothing matches — never an
    /// error. Detached nodes are never returned: the walk starts at
    /// the root, so only connected nodes are visited (Task 25).
    pub fn query_selector_all(&self, selector: &str) -> Vec<DomNodeId> {
        let Some(parsed) = CssSelector::parse(selector) else {
            return Vec::new();
        };
        self.collect_connected(|n| parsed.matches_node(n))
    }

    /// First descendant of `root` matching `selector`, in document
    /// order. The root itself is never matched (subtree-scoped
    /// `element.querySelector`, Task 25). Returns `None` for an
    /// out-of-range root, empty/invalid selectors, and no match.
    pub fn query_selector_within(&self, root: DomNodeId, selector: &str) -> Option<DomNodeId> {
        let parsed = CssSelector::parse(selector)?;
        self.find_within(root, |n| parsed.matches_node(n))
    }

    /// All descendants of `root` matching `selector`, in document
    /// order (the root itself excluded). Empty vec for out-of-range
    /// roots, empty/invalid selectors, and no match (Task 25).
    pub fn query_selector_all_within(&self, root: DomNodeId, selector: &str) -> Vec<DomNodeId> {
        let Some(parsed) = CssSelector::parse(selector) else {
            return Vec::new();
        };
        self.collect_within(root, |n| parsed.matches_node(n))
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
    pub fn get_elements_by_class_name(&self, root: DomNodeId, class_names: &str) -> Vec<DomNodeId> {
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
    /// `CssSelector` grammar (`#id`, `.class`, tag). Returns
    /// `false` for invalid/empty selectors, out-of-range ids, and
    /// disconnected nodes (Task 26). Reuses `CssSelector::parse` /
    /// `CssSelector::matches_node`; the grammar is not expanded.
    pub fn matches_selector(&self, id: DomNodeId, selector: &str) -> bool {
        let Some(parsed) = CssSelector::parse(selector) else {
            return false;
        };
        if !self.is_connected(id) {
            return false;
        }
        parsed.matches_node(&self.nodes[id.0])
    }

    /// First node on `id`'s own ancestor chain (starting at `id`
    /// itself) matching `selector`, or `None` when nothing matches,
    /// `id` is disconnected/out-of-range, or the selector is
    /// empty/invalid (Task 26). The walk is capped at the arena
    /// size, so a corrupted parent cycle can never loop forever.
    pub fn closest(&self, id: DomNodeId, selector: &str) -> Option<DomNodeId> {
        let parsed = CssSelector::parse(selector)?;
        if !self.is_connected(id) {
            return None;
        }
        let mut cur = id;
        for _ in 0..=self.nodes.len() {
            if parsed.matches_node(&self.nodes[cur.0]) {
                return Some(cur);
            }
            {
                let parent = self.nodes[cur.0].parent?;
                cur = parent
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
    fn find_within<F: Fn(&DomNode) -> bool>(&self, root: DomNodeId, pred: F) -> Option<DomNodeId> {
        if root.0 >= self.nodes.len() {
            return None;
        }
        let mut stack: Vec<DomNodeId> = self.nodes[root.0].children.iter().rev().copied().collect();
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
    fn collect_within<F: Fn(&DomNode) -> bool>(&self, root: DomNodeId, pred: F) -> Vec<DomNodeId> {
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
        let mut stack: Vec<DomNodeId> = self.nodes[root.0].children.iter().rev().copied().collect();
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

    /// Collects visible descendant text for accessible name computation.
    pub fn inner_text(&self, id: DomNodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out.trim().to_string()
    }

    fn collect_text(&self, id: DomNodeId, out: &mut String) {
        match &self.nodes[id.0].kind {
            NodeKind::Text(t) => {
                // One space between text chunks; boundary
                // spaces preserved for layout are trimmed
                // here, so always separate non-empty output.
                if !out.is_empty() && !out.ends_with(' ') {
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
}
