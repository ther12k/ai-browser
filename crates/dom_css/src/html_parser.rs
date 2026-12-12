//! HTML parsing into the arena `Document`.

use std::collections::HashMap;

use crate::arena::{Document, NodeKind};

impl Document {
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

