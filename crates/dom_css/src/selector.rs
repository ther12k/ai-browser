//! The one simple-selector grammar for the whole browser
//! (PR #71): a tag name, a `.class`, or an `#id`. This replaces
//! the two near-duplicate parsers that used to exist —
//! `dom_css`'s private `SimpleSelector` (for
//! `querySelector`/`matches`/`closest`) and `layout`'s
//! `CssSelector` (for the stylesheet cascade) — which disagreed
//! on edge cases (e.g. `_` in tag names, digit-led tags, and
//! punctuation in id/class names).
//!
//! Unified grammar: the selector is trimmed; `#name` / `.name`
//! and bare tag names must be a "simple name" — non-empty,
//! ASCII alphanumeric, `-`, `_`, or any non-ASCII character
//! (CSS ident code points >= U+0080, e.g. `#café`, `.日本語`,
//! NBSP inside a class token). Tag names are stored
//! lowercased and matched ASCII-case-insensitively. Anything
//! else (empty, whitespace, combinators, attribute selectors,
//! pseudo-classes, compound selectors like `tag.class`, `*`)
//! parses to `None` and matches nothing, exactly as both old
//! parsers behaved for those inputs. The one deliberate
//! tightening versus the old `dom_css` grammar: id/class names
//! containing other punctuation (e.g. `#a$b`) no longer parse,
//! matching the old stylesheet grammar and valid CSS idents.

use crate::arena::{DomNode, NodeKind};

/// One simple CSS selector: a tag name, a `.class`, or an `#id`.
/// Specificity follows the usual weights: tag 1, `.class` 10,
/// `#id` 100.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CssSelector {
    Tag(String),
    Class(String),
    Id(String),
}

fn is_simple_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || (c as u32) >= 0x80)
}

impl CssSelector {
    /// Parse one simple selector, or `None` for anything
    /// unsupported (complex selectors, `@`-rules, empty
    /// selectors). See the module docs for the exact grammar.
    pub fn parse(raw: &str) -> Option<CssSelector> {
        let sel = raw.trim();
        if let Some(name) = sel.strip_prefix('.') {
            if is_simple_name(name) {
                return Some(CssSelector::Class(name.to_string()));
            }
            return None;
        }
        if let Some(name) = sel.strip_prefix('#') {
            if is_simple_name(name) {
                return Some(CssSelector::Id(name.to_string()));
            }
            return None;
        }
        if is_simple_name(sel) {
            return Some(CssSelector::Tag(sel.to_ascii_lowercase()));
        }
        None
    }

    pub fn specificity(&self) -> u32 {
        match self {
            CssSelector::Tag(_) => 1,
            CssSelector::Class(_) => 10,
            CssSelector::Id(_) => 100,
        }
    }

    /// Does this selector match an element with the given tag,
    /// whitespace-separated class tokens, and `id` attribute?
    /// Tag comparison is ASCII-case-insensitive; class and id
    /// comparisons are exact.
    pub fn matches(&self, tag: &str, classes: &[&str], id: Option<&str>) -> bool {
        match self {
            CssSelector::Tag(t) => t.eq_ignore_ascii_case(tag),
            CssSelector::Class(c) => classes.iter().any(|cls| cls == c),
            CssSelector::Id(i) => id == Some(i.as_str()),
        }
    }

    /// Whether `node` is an element matching this selector.
    /// Non-elements never match.
    pub(crate) fn matches_node(&self, node: &DomNode) -> bool {
        match &node.kind {
            NodeKind::Element { tag, attrs } => {
                let classes: Vec<&str> = attrs
                    .get("class")
                    .map(|c| c.split_ascii_whitespace().collect())
                    .unwrap_or_default();
                self.matches(tag, &classes, attrs.get("id").map(|v| v.as_str()))
            }
            _ => false,
        }
    }
}
