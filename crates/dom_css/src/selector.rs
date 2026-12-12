//! The one selector grammar for the whole browser (PR #71,
//! extended in PR #72): a tag name, a `.class`, an `#id`, or a
//! compound of those (`tag.class`, `tag#id`, `.a.b`,
//! `tag#id.class`). `querySelector`/`matches`/`closest` and the
//! stylesheet cascade share this module; there is no second
//! selector parser anywhere else.
//!
//! Grammar: the selector is trimmed, then an optional tag name
//! followed by any number of `.class` / `#id` components. Names
//! are "simple names" — non-empty, ASCII alphanumeric, `-`,
//! `_`, or any non-ASCII character (CSS ident code points
//! >= U+0080, e.g. `#café`, `.日本語`, NBSP inside a class
//! > token) — or CSS escape sequences (`\:` , `\63 `), which are
//! > decoded before matching, so an escaped punctuation
//! > character can be part of a name. Tag names are stored
//! > lowercased and matched ASCII-case-insensitively. Anything
//! > else (empty, whitespace/combinators, attribute selectors,
//! > other pseudo-classes, `*`) parses to `None` and matches
//! > nothing. The two link pseudo-classes are supported
//! > (mailbox review of the PR #72 prep spec): `:link` matches
//! > an `<a>` with an `href`, `:visited` is recognised but
//! > never matches (visited-state styling would leak history
//! > into the agent snapshot) — so example.com's
//! > `a:link, a:visited { … }` styles links with zero
//! > diagnostics.
//! > Combinators (descendant/child) are deliberately deferred
//! > (ADR-0064); the cascade does not need them yet and a wrong
//! > combinator implementation would silently mis-style pages.

use crate::arena::{DomNode, NodeKind};

/// One CSS selector in the unified grammar. The single-
/// component forms keep their own variants; anything with two
/// or more components is `Compound` and matches only when
/// *every* component matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CssSelector {
    Tag(String),
    Class(String),
    Id(String),
    Compound {
        tag: Option<String>,
        classes: Vec<String>,
        ids: Vec<String>,
        /// `:link` component: requires `<a href>`.
        link: bool,
        /// `:visited` component: recognised, never matches.
        visited: bool,
    },
}

/// Read one name (tag/class/id) starting at byte `start` in
/// `sel`, decoding CSS escapes. Returns the decoded name and
/// the byte index just past it, or `None` if no valid name
/// starts there. Unescaped characters must be simple-name
/// characters; an escaped character is taken literally (hex
/// escapes `\63 ` and single-character escapes `\:`).
fn read_name(sel: &str, start: usize) -> Option<(String, usize)> {
    let bytes = sel.as_bytes();
    let mut i = start;
    let mut name = String::new();
    while i < bytes.len() {
        let ch = sel[i..].chars().next()?;
        if ch == '\\' {
            // CSS escape: 1-6 hex digits + optional whitespace,
            // or one literal character. A backslash before a
            // newline or at EOF is not a valid escape.
            let rest = &sel[i + 1..];
            let mut hex_len = 0;
            for c in rest.chars() {
                if c.is_ascii_hexdigit() && hex_len < 6 {
                    hex_len += c.len_utf8();
                } else {
                    break;
                }
            }
            if hex_len > 0 {
                let code = u32::from_str_radix(&rest[..hex_len], 16).ok()?;
                let decoded = char::from_u32(code).unwrap_or('\u{FFFD}');
                name.push(decoded);
                i += 1 + hex_len;
                // One whitespace terminator after a hex escape
                // is consumed (CRLF counts as one).
                if sel[i..].starts_with("\r\n") {
                    i += 2;
                } else if sel[i..].starts_with([' ', '\t', '\n', '\r', '\x0C']) {
                    i += 1;
                }
            } else {
                let escaped = rest.chars().next()?;
                if escaped == '\n' || escaped == '\r' || escaped == '\x0C' {
                    return None;
                }
                name.push(escaped);
                i += 1 + escaped.len_utf8();
            }
        } else if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || (ch as u32) >= 0x80 {
            name.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if name.is_empty() {
        None
    } else {
        Some((name, i))
    }
}

impl CssSelector {
    /// Parse one selector in the unified grammar, or `None`
    /// for anything unsupported (combinators, pseudo-classes,
    /// attribute selectors, empty selectors). See the module
    /// docs for the exact grammar.
    pub fn parse(raw: &str) -> Option<CssSelector> {
        let sel = raw.trim();
        if sel.is_empty() {
            return None;
        }
        let bytes = sel.as_bytes();
        let mut i = 0usize;
        let mut tag: Option<String> = None;
        let mut classes: Vec<String> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        // Optional leading tag name.
        if bytes[0] != b'.' && bytes[0] != b'#' && bytes[0] != b':' {
            let (name, next) = read_name(sel, 0)?;
            tag = Some(name.to_ascii_lowercase());
            i = next;
        }
        let mut link = false;
        let mut visited = false;
        while i < bytes.len() {
            let marker = bytes[i];
            if marker == b':' {
                let (name, next) = read_name(sel, i + 1)?;
                match name.to_ascii_lowercase().as_str() {
                    "link" => link = true,
                    "visited" => visited = true,
                    _ => return None,
                }
                i = next;
                continue;
            }
            if marker != b'.' && marker != b'#' {
                return None;
            }
            let (name, next) = read_name(sel, i + 1)?;
            if marker == b'.' {
                classes.push(name);
            } else {
                ids.push(name);
            }
            i = next;
        }
        CssSelector::from_parts(tag, classes, ids, link, visited)
    }

    /// Build a selector from already-decoded components (the
    /// cssparser prelude path, where ident tokens arrive
    /// escape-decoded). `None` when there are no components.
    pub(crate) fn from_parts(
        tag: Option<String>,
        classes: Vec<String>,
        ids: Vec<String>,
        link: bool,
        visited: bool,
    ) -> Option<CssSelector> {
        let components =
            tag.is_some() as usize + classes.len() + ids.len() + link as usize + visited as usize;
        if components == 0 {
            return None;
        }
        if components == 1 && !link && !visited {
            if let Some(t) = tag {
                return Some(CssSelector::Tag(t));
            }
            if let Some(c) = classes.into_iter().next() {
                return Some(CssSelector::Class(c));
            }
            if let Some(id) = ids.into_iter().next() {
                return Some(CssSelector::Id(id));
            }
            return None;
        }
        Some(CssSelector::Compound {
            tag,
            classes,
            ids,
            link,
            visited,
        })
    }

    /// Specificity as the CSS lexicographic tuple
    /// `(ids, classes, tags)` (PR #72; replaces the old
    /// 1/10/100 weights, which ordered the simple grammar the
    /// same way but break for compounds: eleven classes must
    /// not beat one id).
    pub fn specificity(&self) -> (u32, u32, u32) {
        match self {
            CssSelector::Tag(_) => (0, 0, 1),
            CssSelector::Class(_) => (0, 1, 0),
            CssSelector::Id(_) => (1, 0, 0),
            CssSelector::Compound {
                tag,
                classes,
                ids,
                link,
                visited,
            } => (
                ids.len() as u32,
                // Pseudo-classes count at class level.
                classes.len() as u32 + *link as u32 + *visited as u32,
                tag.is_some() as u32,
            ),
        }
    }

    /// Does this selector match an element with the given tag,
    /// whitespace-separated class tokens, and `id` attribute?
    /// Tag comparison is ASCII-case-insensitive; class and id
    /// comparisons are exact. A compound matches only when
    /// every component matches.
    pub fn matches(&self, tag: &str, classes: &[&str], id: Option<&str>) -> bool {
        self.matches_element(tag, classes, id, false)
    }

    /// [`CssSelector::matches`] with `href` presence, which
    /// `:link` needs. The cascade and `matches_node` use this;
    /// plain `matches` assumes no `href`.
    pub fn matches_element(
        &self,
        tag: &str,
        classes: &[&str],
        id: Option<&str>,
        has_href: bool,
    ) -> bool {
        match self {
            CssSelector::Tag(t) => t.eq_ignore_ascii_case(tag),
            CssSelector::Class(c) => classes.iter().any(|cls| cls == c),
            CssSelector::Id(i) => id == Some(i.as_str()),
            CssSelector::Compound {
                tag: want_tag,
                classes: want_classes,
                ids: want_ids,
                link,
                visited,
            } => {
                if *visited {
                    return false;
                }
                if *link && !(tag.eq_ignore_ascii_case("a") && has_href) {
                    return false;
                }
                if let Some(t) = want_tag {
                    if !t.eq_ignore_ascii_case(tag) {
                        return false;
                    }
                }
                if !want_classes
                    .iter()
                    .all(|c| classes.iter().any(|cls| cls == c))
                {
                    return false;
                }
                want_ids.iter().all(|i| id == Some(i.as_str()))
            }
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
                self.matches_element(
                    tag,
                    &classes,
                    attrs.get("id").map(|v| v.as_str()),
                    attrs.contains_key("href"),
                )
            }
            _ => false,
        }
    }
}
