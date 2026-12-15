//! Element-level accessors: class list, attributes, dataset,
//! tag name, focus, and form-control value/checked state.

use std::collections::HashMap;

use crate::arena::{Document, DomNodeId, NodeKind};

/// `dataset[prop]` write with an invalid property name
/// (e.g. `-` followed by a lowercase letter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDatasetName;

/// One entry of a form's submitted data set
/// (Dot #105 loop3 P2): the single shared collector
/// below feeds both GET submission serialization and
/// the renderer's authorization fingerprint, so the
/// two can never disagree about what would be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormDataEntry {
    pub node: DomNodeId,
    pub name: String,
    pub value: String,
}

/// `application/x-www-form-urlencoded` component
/// encoding, byte-identical to
/// `url::form_urlencoded::Serializer` (space -> `+`,
/// alphanumerics and `* - . _` literal, everything
/// else `%XX` uppercase) so the shared submission URL
/// needs no `url` dependency in this crate.
fn form_urlencode(component: &str) -> String {
    let mut out = String::with_capacity(component.len());
    for byte in component.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Encoded length of one component under
/// [`form_urlencode`], without building the string:
/// policy and the body cap measure exact sizes of
/// values they must not copy around.
fn form_urlencode_len(component: &str) -> usize {
    component
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' | b' ' => 1,
            _ => 3,
        })
        .sum()
}

/// How a form submits (ADR-0085). `method=dialog`
/// and unsupported POST enctypes never reach this
/// enum: they produce no submission at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMethod {
    Get,
    Post,
}

/// The exact submission a form would make right
/// now (ADR-0085): the ONE builder policy
/// evaluates, layout exposes in the sidecars, and
/// `js_runtime` reports for the renderer to send,
/// so the three can never disagree. For GET,
/// `destination` is the final URL with the encoded
/// fields in its query and `body` is `None`. For
/// POST, `destination` is the bare `action`,
/// `body_len` is the exact encoded body length,
/// and `body` carries the encoded
/// `application/x-www-form-urlencoded` payload —
/// or `None` when it exceeds
/// `ipc_proto::types::MAX_FORM_POST_BODY_BYTES`,
/// in which case nothing may be sent (the length
/// still rides so policy can hard-deny by name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSubmission {
    pub destination: String,
    pub method: FormMethod,
    pub body: Option<String>,
    pub body_len: usize,
}

/// Which submitter a submission carries, resolved
/// by [`Document::effective_submitter`] (Dot #114
/// loop2 P2). The three cases must stay distinct:
/// a form with NO submit control still submits
/// implicitly with no submitter entry, but a form
/// whose default button (first submit control) is
/// disabled must NOT submit on implicit Enter at
/// all — neither intent-less nor by falling
/// through to a later enabled button. An explicit
/// activation of a disabled submit control is
/// likewise blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveSubmitter {
    /// The activated submitter: the target control
    /// itself, or the enabled default button for
    /// implicit submission. The only submit control
    /// serialized.
    Activated(DomNodeId),
    /// No submit control in the form: implicit
    /// submission proceeds with no submitter entry.
    NoDefaultButton,
    /// The would-be submitter (default button for
    /// implicit submission, or the explicitly
    /// targeted control) is disabled: no submission
    /// may be built, exposed to policy, or sent.
    DisabledSubmitter(DomNodeId),
}

impl EffectiveSubmitter {
    /// The submitter to serialize, if any. `None`
    /// for both no-default-button (submit without
    /// one) and disabled (do not submit) — callers
    /// that build or expose a submission must match
    /// on the enum, not just this, so the disabled
    /// case cannot silently submit intent-less.
    pub fn submitter(self) -> Option<DomNodeId> {
        match self {
            Self::Activated(id) => Some(id),
            Self::NoDefaultButton | Self::DisabledSubmitter(_) => None,
        }
    }
}

/// Per-snapshot accessible-name index (Dot #126 r2):
/// id lookup + resolved label associations, built in
/// one tree walk and never retained across mutations.
struct AccessibleNameIndex {
    by_id: HashMap<String, DomNodeId>,
    labels_for: HashMap<DomNodeId, Vec<DomNodeId>>,
}

impl Document {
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

    /// The ONE accessible-name computation (ADR-0090),
    /// shared by the semantic snapshot (layout) and the
    /// renderer's activation identity, so the name the
    /// agent observes is exactly the name policy
    /// approval binds to. Bounded simplified accName:
    /// `aria-labelledby` (max 16 connected refs, no
    /// recursion into a ref's own labelledby, so cycles
    /// terminate), then non-empty `aria-label` > associated
    /// `<label for>` / wrapping `<label>` (labelable
    /// controls; nested control subtrees excluded so a
    /// wrapped select's options never pollute the name)
    /// then `alt` (img / input[type=image]) > `value`
    /// (input submit/reset/button), then descendant text
    /// (never for input/select/textarea, whose text is
    /// value/options), then `placeholder`, then `title`.
    /// Whitespace is collapsed. Empty when nothing names
    /// the element; never a panic.
    pub fn accessible_name(&self, id: DomNodeId) -> String {
        // Single-node path (renderer identity): build
        // the index once for this call; never cached
        // across DOM mutations.
        let index = self.accessible_name_index();
        self.accessible_name_indexed(id, &index)
    }

    /// All accessible names by arena index, computed
    /// with ONE id/label index for the whole snapshot
    /// (Dot #126 r2 P2: per-node root walks made this
    /// controls x labels x nodes). The index is built
    /// fresh per call and dropped with it, so it can
    /// never go stale across a DOM mutation.
    pub fn accessible_names(&self) -> Vec<String> {
        let index = self.accessible_name_index();
        (0..self.nodes.len())
            .map(|i| self.accessible_name_indexed(DomNodeId(i), &index))
            .collect()
    }

    fn accessible_name_index(&self) -> AccessibleNameIndex {
        fn is_labelable(doc: &Document, cand: DomNodeId) -> bool {
            match &doc.nodes[cand.0].kind {
                NodeKind::Element { tag: t, attrs: a } => {
                    matches!(t.as_str(), "button" | "select" | "textarea")
                        || (t == "input"
                            && !a
                                .get("type")
                                .is_some_and(|v| v.trim().eq_ignore_ascii_case("hidden")))
                }
                _ => false,
            }
        }
        let mut by_id: HashMap<String, DomNodeId> = HashMap::new();
        let mut labels: Vec<DomNodeId> = Vec::new();
        let mut implicit: HashMap<DomNodeId, DomNodeId> = HashMap::new();
        // One preorder walk with exit markers: id index
        // (first in tree order wins), label list in tree
        // order, and each implicit label's first
        // labelable descendant (innermost open label
        // only, so nested-label controls never leak to
        // an outer label).
        let mut open_labels: Vec<DomNodeId> = Vec::new();
        let mut stack: Vec<(DomNodeId, bool)> = vec![(self.root, false)];
        let mut seen = vec![false; self.nodes.len()];
        while let Some((cur, exiting)) = stack.pop() {
            if cur.0 >= self.nodes.len() {
                continue;
            }
            if exiting {
                if open_labels.last() == Some(&cur) {
                    open_labels.pop();
                }
                continue;
            }
            if seen[cur.0] {
                continue;
            }
            seen[cur.0] = true;
            let cur_node = &self.nodes[cur.0];
            stack.push((cur, true));
            for child in cur_node.children.iter().rev() {
                stack.push((*child, false));
            }
            let NodeKind::Element { tag: t, attrs: a } = &cur_node.kind else {
                continue;
            };
            if let Some(id_attr) = a.get("id").filter(|v| !v.is_empty()) {
                by_id.entry(id_attr.clone()).or_insert(cur);
            }
            if t == "label" {
                labels.push(cur);
                if !a.contains_key("for") {
                    open_labels.push(cur);
                }
            } else if is_labelable(self, cur) {
                if let Some(label) = open_labels.last() {
                    implicit.entry(*label).or_insert(cur);
                }
            }
        }
        let mut labels_for: HashMap<DomNodeId, Vec<DomNodeId>> = HashMap::new();
        for label in labels {
            let NodeKind::Element { attrs: a, .. } = &self.nodes[label.0].kind else {
                continue;
            };
            let labeled = if let Some(for_id) = a.get("for") {
                if for_id.is_empty() {
                    None
                } else {
                    by_id
                        .get(for_id)
                        .copied()
                        .filter(|target| is_labelable(self, *target))
                }
            } else {
                implicit.get(&label).copied()
            };
            if let Some(target) = labeled {
                labels_for.entry(target).or_default().push(label);
            }
        }
        AccessibleNameIndex { by_id, labels_for }
    }

    fn accessible_name_indexed(&self, id: DomNodeId, index: &AccessibleNameIndex) -> String {
        fn norm(raw: &str) -> String {
            raw.split_whitespace().collect::<Vec<_>>().join(" ")
        }
        let Some(node) = self.nodes.get(id.0) else {
            return String::new();
        };
        let NodeKind::Element { tag, attrs } = &node.kind else {
            return String::new();
        };
        if let Some(refs) = attrs.get("aria-labelledby") {
            let mut parts: Vec<String> = Vec::new();
            for ref_id in refs.split_whitespace().take(16) {
                if let Some(target) = index.by_id.get(ref_id).copied() {
                    if target == id {
                        continue;
                    }
                    let text = self
                        .get_attribute(target, "aria-label")
                        .map(|v| norm(&v))
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| norm(&self.inner_text(target)));
                    if !text.is_empty() {
                        parts.push(text);
                    }
                }
            }
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
        if let Some(label) = attrs.get("aria-label") {
            let label = norm(label);
            if !label.is_empty() {
                return label;
            }
        }
        let input_type = attrs
            .get("type")
            .map(|t| t.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let labelable = matches!(tag.as_str(), "button" | "select" | "textarea")
            || (tag == "input" && input_type != "hidden");
        if labelable {
            // Labels resolved once in the index (tree
            // order, explicit+implicit, wrap+for once).
            let label_ids: &[DomNodeId] =
                index.labels_for.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let mut parts: Vec<String> = Vec::new();
            for label_id in label_ids.iter().copied() {
                // Label text excluding nested control
                // subtrees (options/value are not name).
                let mut text = String::new();
                let mut stack: Vec<DomNodeId> = self.nodes[label_id.0]
                    .children
                    .iter()
                    .rev()
                    .copied()
                    .collect();
                let mut steps = 0usize;
                while let Some(cur) = stack.pop() {
                    steps += 1;
                    if steps > self.nodes.len() {
                        break;
                    }
                    let Some(cur_node) = self.nodes.get(cur.0) else {
                        continue;
                    };
                    match &cur_node.kind {
                        NodeKind::Text(t) => {
                            let t = norm(t);
                            if !t.is_empty() {
                                if !text.is_empty() {
                                    text.push(' ');
                                }
                                text.push_str(&t);
                            }
                        }
                        NodeKind::Element { tag: t, .. }
                            if matches!(
                                t.as_str(),
                                "input" | "select" | "textarea" | "button" | "script" | "style"
                            ) => {}
                        _ => {
                            for child in cur_node.children.iter().rev() {
                                stack.push(*child);
                            }
                        }
                    }
                }
                if !text.is_empty() {
                    parts.push(text);
                }
            }
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
        if tag == "img" || (tag == "input" && input_type == "image") {
            if let Some(alt) = attrs.get("alt") {
                let alt = norm(alt);
                if !alt.is_empty() {
                    return alt;
                }
            }
        }
        if tag == "input" && matches!(input_type.as_str(), "submit" | "reset" | "button") {
            if let Some(value) = attrs.get("value") {
                let value = norm(value);
                if !value.is_empty() {
                    return value;
                }
            }
        }
        if !matches!(tag.as_str(), "input" | "select" | "textarea") {
            let text = norm(&self.inner_text(id));
            if !text.is_empty() {
                return text;
            }
        }
        for attr in ["placeholder", "title"] {
            if let Some(value) = attrs.get(attr) {
                let value = norm(value);
                if !value.is_empty() {
                    return value;
                }
            }
        }
        String::new()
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
            if ch == '-' && chars.peek().is_some_and(|next| next.is_ascii_lowercase()) {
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
    /// `Err(InvalidDatasetName)` for an invalid property name
    /// (the JS binding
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
    ) -> Result<bool, InvalidDatasetName> {
        let attr = Self::dataset_attr_name(prop).ok_or(InvalidDatasetName)?;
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
                        Self::dataset_prop_name(name).map(|prop| (prop, value.clone()))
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

    /// Effective disabled state (ADR-0073): the element's
    /// own `disabled` attribute, `aria-disabled="true"`,
    /// or — for form controls (`button`/`input`/
    /// `textarea`/`select`) — a `fieldset[disabled]`
    /// ancestor, with the HTML exception that descendants
    /// of that fieldset's first `legend` element child
    /// stay enabled (per fieldset: an outer disabled
    /// fieldset still disables them). This is the one
    /// definition layout snapshot/actionability, policy
    /// (via the snapshot), and the renderer share; form
    /// serialization uses the narrower
    /// [`Document::is_html_disabled`] (#91). The ancestor
    /// walk is bounded by the arena size so a corrupted
    /// parent cycle terminates.
    pub fn is_disabled(&self, id: DomNodeId) -> bool {
        let aria_disabled = matches!(
            self.nodes.get(id.0).map(|n| &n.kind),
            Some(NodeKind::Element { attrs, .. })
                if attrs
                    .get("aria-disabled")
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        );
        aria_disabled || self.is_html_disabled(id)
    }

    /// HTML-disabled state for form entry-list
    /// construction (#91): the element's own `disabled`
    /// attribute, or — for form controls — a
    /// `fieldset[disabled]` ancestor (first-`legend`
    /// exception as in [`Document::is_disabled`]).
    /// `aria-disabled` alone does NOT make a control
    /// unsuccessful: it is an accessibility state, so an
    /// aria-disabled-only named field still submits,
    /// while interaction stays refused via
    /// [`Document::is_disabled`].
    pub fn is_html_disabled(&self, id: DomNodeId) -> bool {
        let Some(node) = self.nodes.get(id.0) else {
            return false;
        };
        let NodeKind::Element { tag, attrs } = &node.kind else {
            return false;
        };
        if attrs.contains_key("disabled") {
            return true;
        }
        if !matches!(tag.as_str(), "button" | "input" | "textarea" | "select") {
            return false;
        }
        // Walk ancestors, remembering the child of each
        // ancestor we came through (for the legend rule).
        let mut child_on_path = id;
        let mut cursor = node.parent;
        for _ in 0..=self.nodes.len() {
            let Some(ancestor_id) = cursor else {
                return false;
            };
            let Some(ancestor) = self.nodes.get(ancestor_id.0) else {
                return false;
            };
            if let NodeKind::Element { tag, attrs } = &ancestor.kind {
                if tag == "fieldset" && attrs.contains_key("disabled") {
                    // First `legend` element child of this
                    // fieldset: its descendants are exempt
                    // from *this* fieldset only.
                    let first_legend = ancestor.children.iter().copied().find(|child| {
                        matches!(
                            self.nodes.get(child.0).map(|n| &n.kind),
                            Some(NodeKind::Element { tag, .. }) if tag == "legend"
                        )
                    });
                    if first_legend != Some(child_on_path) {
                        return true;
                    }
                }
            }
            child_on_path = ancestor_id;
            cursor = ancestor.parent;
        }
        false
    }

    /// Effective readonly state (ADR-0073): `readonly`
    /// applies to `input`/`textarea` only. A readonly
    /// control stays focusable/clickable; typing into it
    /// is refused (`NodeReadOnly` at dispatch, hard-deny
    /// in policy).
    pub fn is_readonly(&self, id: DomNodeId) -> bool {
        let Some(node) = self.nodes.get(id.0) else {
            return false;
        };
        matches!(
            &node.kind,
            NodeKind::Element { tag, attrs }
                if matches!(tag.as_str(), "input" | "textarea")
                    && attrs.contains_key("readonly")
        )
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
    pub(crate) fn clear_focus_in_subtree(&mut self, root: DomNodeId) {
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
        if id.0 >= self.nodes.len() {
            return false;
        }
        // #109: a programmatic value write on a `<select>`
        // selects the FIRST enabled option with that value
        // (identity reset), even when the value string is
        // unchanged but a duplicate later option was chosen.
        let is_select = matches!(
            &self.nodes[id.0].kind,
            NodeKind::Element { tag, .. } if tag == "select"
        );
        let new_option = if is_select {
            self.select_option_entries(id)
                .iter()
                .find(|(_, v, _, d, _)| *v == value && !d)
                .map(|(oid, _, _, _, _)| *oid)
        } else {
            None
        };
        let node = &mut self.nodes[id.0];
        let value_changed = node.value.as_deref().unwrap_or("") != value;
        let index_changed = is_select && node.selected_option != new_option;
        if !value_changed && !index_changed {
            return false;
        }
        node.value = Some(value);
        if is_select {
            node.selected_option = new_option;
        }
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

    /// Options of a `<select>` in document order
    /// (ADR-0081): `(value, label, disabled, selected)`.
    /// Value defaults to the option text; an option is
    /// disabled by its own `disabled` or a disabled
    /// `<optgroup>` ancestor. Bounded walk.
    pub fn select_options(&self, id: DomNodeId) -> Vec<(String, String, bool, bool)> {
        self.select_option_entries(id)
            .into_iter()
            .map(|(_, v, l, d, s)| (v, l, d, s))
            .collect()
    }

    /// Options with their node identities (#109), one
    /// bounded walk: `(node, value, label, disabled,
    /// selected)`.
    fn select_option_entries(&self, id: DomNodeId) -> Vec<(DomNodeId, String, String, bool, bool)> {
        let mut out = Vec::new();
        if id.0 >= self.nodes.len()
            || !matches!(&self.nodes[id.0].kind, NodeKind::Element { tag, .. } if tag == "select")
        {
            return out;
        }
        let mut stack: Vec<(DomNodeId, bool)> = self.nodes[id.0]
            .children
            .iter()
            .rev()
            .map(|c| (*c, false))
            .collect();
        let mut steps = 0usize;
        while let Some((cur, group_disabled)) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() || cur.0 >= self.nodes.len() {
                continue;
            }
            let node = &self.nodes[cur.0];
            if let NodeKind::Element { tag, attrs } = &node.kind {
                if tag == "option" {
                    let label = self.inner_text(cur);
                    let value = attrs.get("value").cloned().unwrap_or_else(|| label.clone());
                    out.push((
                        cur,
                        value,
                        label,
                        group_disabled || attrs.contains_key("disabled"),
                        attrs.contains_key("selected"),
                    ));
                    continue;
                }
                let disabled =
                    group_disabled || (tag == "optgroup" && attrs.contains_key("disabled"));
                stack.extend(node.children.iter().rev().map(|c| (*c, disabled)));
            }
        }
        out
    }

    /// Resolve the selected entry position from ONE
    /// already-walked option list (#109): the stored
    /// option NODE identity when that node is still an
    /// enabled option of this select — membership +
    /// enabled state are authoritative, its CURRENT
    /// value is derived even if app code changed it
    /// (survives insertion / removal / reorder of
    /// earlier options), else —
    /// only when that node was removed or disabled —
    /// the first enabled option matching the stored
    /// value, else the `selected` option, else the
    /// first enabled option.
    fn resolve_selected(
        &self,
        id: DomNodeId,
        entries: &[(DomNodeId, String, String, bool, bool)],
    ) -> Option<usize> {
        let node = self.nodes.get(id.0)?;
        if let Some(chosen) = node.selected_option {
            if let Some(idx) = entries
                .iter()
                .position(|(oid, _, _, d, _)| *oid == chosen && !d)
            {
                return Some(idx);
            }
        }
        if let Some(stored) = &node.value {
            if let Some(idx) = entries.iter().position(|(_, v, _, d, _)| v == stored && !d) {
                return Some(idx);
            }
        }
        entries
            .iter()
            .position(|(_, _, _, d, sel)| *sel && !d)
            .or_else(|| entries.iter().position(|(_, _, _, d, _)| !d))
    }

    /// Position of the currently selected `<select>`
    /// option in document order (#109); see
    /// `resolve_selected` for the identity rules.
    pub fn selected_option_index(&self, id: DomNodeId) -> Option<usize> {
        let entries = self.select_option_entries(id);
        self.resolve_selected(id, &entries)
    }

    /// Select the first enabled option with `value`
    /// (#109), recording its node identity. False when
    /// no enabled option carries that value.
    pub fn select_option_by_value(&mut self, id: DomNodeId, value: &str) -> bool {
        let Some(oid) = self
            .select_option_entries(id)
            .iter()
            .find(|(_, v, _, d, _)| v == value && !d)
            .map(|(oid, _, _, _, _)| *oid)
        else {
            return false;
        };
        if let Some(node) = self.nodes.get_mut(id.0) {
            node.selected_option = Some(oid);
            node.value = Some(value.to_string());
            true
        } else {
            false
        }
    }

    /// Advance a `<select>` to the next enabled option
    /// after the currently selected identity, wrapping
    /// at the end (#109, ADR-0081). One option walk.
    /// Records the new node identity and value; returns
    /// the new value, or `None` when none is enabled.
    pub fn advance_select(&mut self, id: DomNodeId) -> Option<String> {
        let entries = self.select_option_entries(id);
        let enabled: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, (_, _, _, d, _))| !d)
            .map(|(i, _)| i)
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let current = self.resolve_selected(id, &entries);
        let next_idx = match current.and_then(|c| enabled.iter().position(|i| *i == c)) {
            Some(pos) => enabled[(pos + 1) % enabled.len()],
            None => enabled[0],
        };
        let (oid, value) = (entries[next_idx].0, entries[next_idx].1.clone());
        if let Some(node) = self.nodes.get_mut(id.0) {
            node.selected_option = Some(oid);
            node.value = Some(value.clone());
        }
        Some(value)
    }

    /// Current `<select>` value (ADR-0081): the selected
    /// option identity's value, else empty. One walk.
    /// A stale/disabled stored value never surfaces.
    pub fn select_value(&self, id: DomNodeId) -> String {
        let entries = self.select_option_entries(id);
        self.resolve_selected(id, &entries)
            .and_then(|idx| entries.get(idx))
            .map(|(_, v, _, _, _)| v.clone())
            .unwrap_or_default()
    }

    /// Label painted for the currently selected option
    /// identity (#109) — duplicate values with different
    /// labels paint the chosen option's label. One walk.
    pub fn select_label(&self, id: DomNodeId) -> String {
        let entries = self.select_option_entries(id);
        self.resolve_selected(id, &entries)
            .and_then(|idx| entries.into_iter().nth(idx))
            .map(|(_, _, label, _, _)| label)
            .unwrap_or_default()
    }

    /// True for a submit control: `input[type=submit]`,
    /// or a `button` whose type is absent/invalid/
    /// `submit` (the HTML default).
    pub fn is_submit_control(&self, id: DomNodeId) -> bool {
        if id.0 >= self.nodes.len() {
            return false;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Element { tag, attrs } => {
                let control_type = attrs.get("type").map(|t| t.trim().to_ascii_lowercase());
                match tag.as_str() {
                    "input" => control_type.as_deref() == Some("submit"),
                    "button" => !matches!(control_type.as_deref(), Some("button") | Some("reset")),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// The submitter a submission activated by
    /// `target` carries (Dot #114 loop1/loop2 P2):
    /// the target itself when it is a submit
    /// control, otherwise — implicit submission
    /// from a text field/textarea — the form's
    /// default button (first submit control in
    /// document order), per HTML. A disabled
    /// would-be submitter resolves to
    /// [`EffectiveSubmitter::DisabledSubmitter`]:
    /// implicit Enter then submits nothing (never
    /// intent-less, never via a later button),
    /// while a form with no submit control at all
    /// resolves to
    /// [`EffectiveSubmitter::NoDefaultButton`] and
    /// still submits without a submitter entry.
    /// Disabled means the shared
    /// [`Document::is_disabled`] (own attribute,
    /// `aria-disabled`, or `fieldset[disabled]`).
    /// Policy sidecars, the Submit dispatch, and
    /// the renderer fingerprint all resolve through
    /// this ONE function so the approved entry list
    /// is the dispatched one.
    pub fn effective_submitter(&self, form_id: DomNodeId, target: DomNodeId) -> EffectiveSubmitter {
        if self.is_submit_control(target) {
            return if self.is_disabled(target) {
                EffectiveSubmitter::DisabledSubmitter(target)
            } else {
                EffectiveSubmitter::Activated(target)
            };
        }
        if form_id.0 >= self.nodes.len() {
            return EffectiveSubmitter::NoDefaultButton;
        }
        let mut stack: Vec<DomNodeId> = self.nodes[form_id.0]
            .children
            .iter()
            .rev()
            .copied()
            .collect();
        let mut steps = 0usize;
        while let Some(id) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() || id.0 >= self.nodes.len() {
                continue;
            }
            if self.is_submit_control(id) {
                return if self.is_disabled(id) {
                    EffectiveSubmitter::DisabledSubmitter(id)
                } else {
                    EffectiveSubmitter::Activated(id)
                };
            }
            let children = self.nodes[id.0].children.clone();
            stack.extend(children.iter().rev().copied());
        }
        EffectiveSubmitter::NoDefaultButton
    }

    /// The form's submitted data set with no
    /// submitter (see
    /// [`Document::form_data_entries_with_submitter`]).
    pub fn form_data_entries(&self, form_id: DomNodeId) -> Vec<FormDataEntry> {
        self.form_data_entries_with_submitter(form_id, None)
    }

    /// The form's submitted data set, in document
    /// order (Dot #105 loop3 P2 — ONE shared collector
    /// for submission and authorization fingerprinting).
    /// Rules: descendant input/textarea/select with a
    /// non-empty name; HTML-disabled (incl. fieldset,
    /// but NOT `aria-disabled` alone, #91) and
    /// unchecked checkbox/radio excluded; password
    /// inputs NEVER included (any case spelling);
    /// select submits its derived value and contributes
    /// NO entry when it has no enabled option (an
    /// enabled empty-value option submits `name=`);
    /// textarea falls back to its text content when no
    /// live value is stored. Submit controls are
    /// successful ONLY as the activated `submitter`
    /// (Dot #114 loop1 P2): a named Save-draft/Publish
    /// pair sends exactly the chosen one's name=value
    /// — for `<button>` and `<input type=submit>`
    /// alike — and button/reset/image inputs never
    /// contribute.
    pub fn form_data_entries_with_submitter(
        &self,
        form_id: DomNodeId,
        submitter: Option<DomNodeId>,
    ) -> Vec<FormDataEntry> {
        let mut entries = Vec::new();
        if form_id.0 >= self.nodes.len() {
            return entries;
        }
        let mut stack: Vec<DomNodeId> = self.nodes[form_id.0]
            .children
            .iter()
            .rev()
            .copied()
            .collect();
        let mut steps = 0usize;
        while let Some(id) = stack.pop() {
            steps += 1;
            if steps > self.nodes.len() || id.0 >= self.nodes.len() {
                continue;
            }
            let children = self.nodes[id.0].children.clone();
            if let NodeKind::Element { tag, attrs } = &self.nodes[id.0].kind {
                if matches!(tag.as_str(), "input" | "textarea" | "select" | "button") {
                    let control_type = attrs.get("type").map(|t| t.trim().to_ascii_lowercase());
                    let is_password = control_type.as_deref() == Some("password");
                    let unchecked_toggle = tag == "input"
                        && matches!(control_type.as_deref(), Some("checkbox" | "radio"))
                        && self.nodes[id.0].checked != Some(true);
                    let no_enabled_option = tag == "select"
                        && !self
                            .select_options(id)
                            .iter()
                            .any(|(_, _, disabled, _)| !disabled);
                    // Only the activated submitter among
                    // submit controls is successful;
                    // button/reset/image inputs never are.
                    let inactive_button = (tag == "button" && submitter != Some(id))
                        || (tag == "input"
                            && matches!(
                                control_type.as_deref(),
                                Some("button") | Some("reset") | Some("image")
                            ))
                        || (tag == "input"
                            && control_type.as_deref() == Some("submit")
                            && submitter != Some(id));
                    if !is_password
                        && !unchecked_toggle
                        && !no_enabled_option
                        && !inactive_button
                        && !self.is_html_disabled(id)
                    {
                        if let Some(name) = attrs.get("name").filter(|n| !n.is_empty()) {
                            let value = if tag == "select" {
                                self.select_value(id)
                            } else {
                                self.nodes[id.0].value.clone().unwrap_or_else(|| {
                                    if tag == "textarea" {
                                        self.inner_text(id)
                                    } else {
                                        String::new()
                                    }
                                })
                            };
                            entries.push(FormDataEntry {
                                node: id,
                                name: name.clone(),
                                value,
                            });
                        }
                    }
                }
            }
            stack.extend(children.iter().rev().copied());
        }
        entries
    }

    /// True when a submitter carries any HTML form
    /// override attribute (`formaction`, `formmethod`,
    /// `formenctype`, `formtarget`). Overrides are
    /// unsupported (ADR-0085, Dot #114 loop1 P2):
    /// every submission path — policy sidecar
    /// extraction and the Submit dispatch — refuses
    /// fail-safe through this ONE shared check, so a
    /// `formenctype="multipart/form-data"` button can
    /// never silently send the form's urlencoded
    /// body instead.
    pub fn has_submitter_overrides(&self, id: DomNodeId) -> bool {
        ["formaction", "formmethod", "formenctype", "formtarget"]
            .iter()
            .any(|attr| self.has_attribute(id, attr))
    }

    /// Encoded length of `node_id`'s own submitted
    /// value within `form_id`'s data set, or `None`
    /// when the node contributes no entry (unnamed,
    /// disabled, password, unchecked toggle). Policy
    /// uses it to size a `TypeText`+Enter POST body
    /// exactly: the final body replaces (clear-first)
    /// or extends (append) precisely this many
    /// encoded bytes (Dot #114 loop1 P2). Length
    /// only — the value itself never leaves here.
    pub fn submitted_value_encoded_len(
        &self,
        form_id: DomNodeId,
        node_id: DomNodeId,
        submitter: Option<DomNodeId>,
    ) -> Option<usize> {
        self.form_data_entries_with_submitter(form_id, submitter)
            .iter()
            .find(|entry| entry.node == node_id)
            .map(|entry| form_urlencode_len(&entry.value))
    }

    /// The exact submission for a form (ADR-0085),
    /// from the ONE shared collector. `None` — the
    /// form does not submit at all, fail-safe — for:
    /// no `action` (does not navigate in this
    /// codebase), `method=dialog`, and POST with an
    /// enctype other than absent/empty/
    /// `application/x-www-form-urlencoded`
    /// (multipart and text/plain are unsupported and
    /// must never be sent in the wrong format; an
    /// unknown enctype spelling is likewise refused
    /// rather than guessed). Method spellings other
    /// than post/dialog submit as GET, per HTML.
    /// An over-cap POST body still returns `Some`
    /// with `body: None` and the exact `body_len`,
    /// so policy can hard-deny it by name and the
    /// renderer can refuse before sending. The
    /// activated `submitter` (see
    /// [`Document::effective_submitter`]) is the
    /// only submit control serialized (Dot #114
    /// loop1 P2).
    pub fn form_submission(&self, form_id: DomNodeId) -> Option<FormSubmission> {
        self.form_submission_with_submitter(form_id, None)
    }

    /// [`Document::form_submission`] with the
    /// effective submitter threaded into the shared
    /// collector, so approval and dispatch serialize
    /// the same entry list.
    pub fn form_submission_with_submitter(
        &self,
        form_id: DomNodeId,
        submitter: Option<DomNodeId>,
    ) -> Option<FormSubmission> {
        let action = self.get_attribute(form_id, "action")?;
        let method_attr = self
            .get_attribute(form_id, "method")
            .map(|m| m.trim().to_ascii_lowercase());
        let entries = self.form_data_entries_with_submitter(form_id, submitter);
        match method_attr.as_deref() {
            Some("dialog") => None,
            Some("post") => {
                let enctype = self
                    .get_attribute(form_id, "enctype")
                    .map(|e| e.trim().to_ascii_lowercase());
                match enctype.as_deref() {
                    None | Some("") | Some("application/x-www-form-urlencoded") => {}
                    Some(_) => return None,
                }
                let body_len = entries
                    .iter()
                    .map(|e| form_urlencode_len(&e.name) + 1 + form_urlencode_len(&e.value))
                    .sum::<usize>()
                    + entries.len().saturating_sub(1);
                let body = (body_len <= ipc_proto::types::MAX_FORM_POST_BODY_BYTES).then(|| {
                    entries
                        .iter()
                        .map(|e| {
                            format!("{}={}", form_urlencode(&e.name), form_urlencode(&e.value))
                        })
                        .collect::<Vec<_>>()
                        .join("&")
                });
                Some(FormSubmission {
                    destination: action,
                    method: FormMethod::Post,
                    body,
                    body_len,
                })
            }
            _ => {
                let query = entries
                    .iter()
                    .map(|e| format!("{}={}", form_urlencode(&e.name), form_urlencode(&e.value)))
                    .collect::<Vec<_>>()
                    .join("&");
                if query.is_empty() {
                    return Some(FormSubmission {
                        destination: action,
                        method: FormMethod::Get,
                        body: None,
                        body_len: 0,
                    });
                }
                // Fields go in the query component, before any
                // fragment (bug #55).
                let (base, fragment) = match action.split_once('#') {
                    Some((base, frag)) => (base.to_string(), format!("#{frag}")),
                    None => (action, String::new()),
                };
                // Separator from the existing query component
                // (PR #68 reviews): no query -> `?`; empty query
                // or trailing `&` -> none; otherwise `&`. A
                // `?`/`&` in the path or inside a query value is
                // not a separator.
                let sep = match base.split_once('?') {
                    None => "?",
                    Some((_, q)) if q.is_empty() || q.ends_with('&') => "",
                    Some(_) => "&",
                };
                Some(FormSubmission {
                    destination: format!("{base}{sep}{query}{fragment}"),
                    method: FormMethod::Get,
                    body: None,
                    body_len: 0,
                })
            }
        }
    }

    /// The exact GET submission destination for a
    /// form (Dot #107 loop1 P2), or `None` when the
    /// form does not submit as GET. Kept for the
    /// GET-only callers/tests; new code uses
    /// [`Document::form_submission`].
    pub fn form_submission_url(&self, form_id: DomNodeId) -> Option<String> {
        match self.form_submission(form_id) {
            Some(submission) if submission.method == FormMethod::Get => {
                Some(submission.destination)
            }
            _ => None,
        }
    }

    /// Returns the `checked` status of node `id`, or `false` if the
    /// id is out-of-range or the node has no checked state
    /// (Task 33).
    pub fn node_checked(&self, id: DomNodeId) -> bool {
        self.nodes
            .get(id.0)
            .and_then(|node| node.checked)
            .unwrap_or(false)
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
}
