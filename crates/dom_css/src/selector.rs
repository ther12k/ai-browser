//! Simple-selector grammar (`#id`, `.class`, tag) shared by
//! `querySelector`/`matches`/`closest`.

use crate::arena::{DomNode, NodeKind};

pub(crate) enum SimpleSelector {
    Id(String),
    Class(String),
    Tag(String),
}

pub(crate) fn parse_simple_selector(selector: &str) -> Option<SimpleSelector> {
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
pub(crate) fn matches_simple_selector(node: &DomNode, selector: &SimpleSelector) -> bool {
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

