//! Arena-backed DOM storage: node types, the `Document` arena,
//! and tree mutation (create/append/remove/clone/replace).

use ipc_proto::types::{AgentNodeId, SemanticRole};
use std::collections::HashMap;

use crate::semantic::infer_semantic_role;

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
    /// Selected option node for `<select>` (#109):
    /// stable identity of the chosen option when
    /// duplicate values exist, surviving insertion /
    /// removal / reorder of earlier options. `None` =
    /// derive from stored value / `selected` / first.
    pub selected_option: Option<DomNodeId>,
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
    pub(crate) title_materialized: bool,
    pub root: DomNodeId,
    pub nodes: Vec<DomNode>,
    /// Inline `<script>` bodies collected during parsing, in document order.
    /// Script text is never added as visible DOM text nodes.
    pub scripts: Vec<String>,
    /// `<style>` bodies collected during parsing, in document order.
    /// Style text is never added as visible DOM text nodes; the layout
    /// cascade (`crate::style_parser::Stylesheet`) parses them instead.
    pub stylesheets: Vec<String>,
    pub(crate) next_agent_id: u32,
    pub(crate) agent_index: HashMap<AgentNodeId, DomNodeId>,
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
            selected_option: None,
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

    /// Allocates a detached element with attributes, for the
    /// HTML parser's TreeSink (PR #71). Unlike
    /// `create_detached_element` / `append_element`, the tag is
    /// stored verbatim: html5ever already lowercases HTML tag
    /// names, and foreign (SVG/MathML) names keep their spec
    /// case (e.g. `foreignObject`). Role, `AgentNodeId`, form
    /// `value`, and `checked` are derived from the attributes
    /// exactly as in `append_element`.
    pub(crate) fn create_detached_element_with_attrs(
        &mut self,
        tag: String,
        attrs: HashMap<String, String>,
    ) -> DomNodeId {
        let role = infer_semantic_role(&tag, &attrs);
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
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Element { tag, attrs },
            agent_id,
            role,
            value,
            checked,
            selected_option: None,
            focused: false,
        });
        id
    }

    /// Re-derives role / `AgentNodeId` / form `value` /
    /// `checked` after attributes were merged into an existing
    /// element (the parser's `add_attrs_if_missing`, e.g. a
    /// second `<body>` tag). Only fills in what is missing;
    /// an existing role/agent id is never replaced.
    pub(crate) fn refresh_element_state(&mut self, id: DomNodeId) {
        let (tag, attrs) = match &self.nodes[id.0].kind {
            NodeKind::Element { tag, attrs } => (tag.clone(), attrs.clone()),
            _ => return,
        };
        if self.nodes[id.0].role.is_none() {
            if let Some(role) = infer_semantic_role(&tag, &attrs) {
                let aid = AgentNodeId(self.next_agent_id);
                self.next_agent_id += 1;
                self.agent_index.insert(aid, id);
                self.nodes[id.0].role = Some(role);
                self.nodes[id.0].agent_id = Some(aid);
            }
        }
        if self.nodes[id.0].value.is_none() {
            self.nodes[id.0].value = attrs.get("value").cloned();
        }
        if self.nodes[id.0].checked.is_none() {
            self.nodes[id.0].checked = if attrs.contains_key("checked") {
                Some(true)
            } else if matches!(
                self.nodes[id.0].role,
                Some(SemanticRole::Checkbox | SemanticRole::Radio)
            ) {
                Some(false)
            } else {
                None
            };
        }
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
            selected_option: None,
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
            selected_option: None,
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
            self.nodes[old_parent.0].children.retain(|c| *c != child);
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
        if parent.0 >= self.nodes.len() || new_child.0 >= self.nodes.len() || new_child == self.root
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
        let leaves_connected = self.is_connected(new_child) && !self.is_connected(parent);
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
    pub fn insert_before_sibling(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool {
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
    pub fn insert_after_sibling(&mut self, target: DomNodeId, new_node: DomNodeId) -> bool {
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
            selected_option: None,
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
            && self.nodes[id.0].children.iter().all(|c| {
                c.0 < self.nodes.len() && matches!(self.nodes[c.0].kind, NodeKind::Text(_))
            })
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
            selected_option: None,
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
            selected_option: None,
            focused: false,
        });
        self.nodes[parent.0].children.push(id);
        id
    }
}
