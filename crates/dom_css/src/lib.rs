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

    /// Finds the first element whose `id` attribute equals `id`.
    pub fn get_element_by_id(&self, id: &str) -> Option<DomNodeId> {
        self.nodes.iter().find_map(|n| match &n.kind {
            NodeKind::Element { attrs, .. } if attrs.get("id").map(|v| v.as_str()) == Some(id) => {
                Some(n.id)
            }
            _ => None,
        })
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
        if let Some(old_parent) = self.nodes[child.0].parent {
            self.nodes[old_parent.0]
                .children
                .retain(|c| *c != child);
        }
        self.nodes[child.0].parent = Some(parent);
        self.nodes[parent.0].children.push(child);
    }

    /// Detaches `id` from its parent (if any) and leaves it parentless
    /// in the arena. Removing the root is a safe no-op. The node's
    /// `AgentNodeId` is never reused: `agent_index` keeps pointing at
    /// the detached node, so a later allocation is strictly greater.
    pub fn remove_node(&mut self, id: DomNodeId) {
        if id == self.root || id.0 >= self.nodes.len() {
            return;
        }
        if let Some(parent) = self.nodes[id.0].parent {
            self.nodes[parent.0].children.retain(|c| *c != id);
        }
        self.nodes[id.0].parent = None;
    }

    /// Replaces the element's text content: detaches existing child text
    /// nodes (they stay orphaned in the arena, unreachable from the tree)
    /// and appends a single new text node, if `text` is non-empty.
    pub fn set_text_content(&mut self, id: DomNodeId, text: String) {
        let non_text_children: Vec<DomNodeId> = self.nodes[id.0]
            .children
            .iter()
            .copied()
            .filter(|c| !matches!(self.nodes[c.0].kind, NodeKind::Text(_)))
            .collect();
        self.nodes[id.0].children = non_text_children;
        if !text.is_empty() {
            self.append_text(id, text);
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
                if let Some(close_rel) = html[i..].find('>') {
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
                    doc.title = text_chunk.trim().to_string();
                } else if matches!(&doc.get(parent).kind, NodeKind::Element { tag, .. } if tag == "script") {
                    // Inline script body: collected for the sandboxed JS runtime,
                    // never added as a visible DOM text node.
                    doc.scripts.push(text_chunk.trim().to_string());
                } else if !matches!(&doc.get(parent).kind, NodeKind::Element { tag, .. } if tag == "style") {
                    doc.append_text(parent, text_chunk.trim());
                }
            }
        }

        doc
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

        attrs.insert(key, value);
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
}
