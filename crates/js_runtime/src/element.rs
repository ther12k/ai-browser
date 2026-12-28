//! Element handles (`build_element_object`) plus the shared
//! argument/array/child-handle helpers the document and dataset
//! bindings also use. Split out of `lib.rs` (PR #70); no behavior
//! change.

use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{
    js_string, Context, JsArgs, JsObject, JsResult, JsString, JsValue, NativeFunction,
};
use dom_css::DomNodeId;

use boa_engine::Source;

use crate::backend::check_script_size;
use crate::bridge::{attr_hash, HandlerSlot, HostBridge};
use crate::dataset::build_dataset_getter;
use crate::MAX_LISTENERS;

/// Reads argument `index` as a string (coercing via Boa's `ToString`).
/// Missing arguments read as an empty string.
pub(crate) fn arg_string(
    args: &[JsValue],
    index: usize,
    context: &mut Context,
) -> JsResult<String> {
    match args.get(index) {
        Some(value) => Ok(value.to_string(context)?.to_std_string_lossy()),
        None => Ok(String::new()),
    }
}

/// Reads argument `index` as a string only when it is actually a JS
/// string. Non-string arguments (numbers, objects, `undefined`) and
/// missing arguments read as `None` — unlike `arg_string`, which
/// coerces via `ToString`. `querySelectorAll` (Task 25) returns an
/// empty array for a non-string selector instead of coercing it.
pub(crate) fn arg_string_strict(args: &[JsValue], index: usize) -> Option<String> {
    args.get(index)
        .and_then(|v| v.as_string())
        .map(|s| s.to_std_string_lossy())
}

/// Builds a JS Array (`JsArray`) of element handles for `ids`, in
/// order — the return type of `querySelectorAll` (Task 25). A static
/// snapshot: later DOM mutations do not change the array's contents,
/// and each handle is a fresh wrapper around the same `DomNodeId`.
pub(crate) fn build_js_array(
    context: &mut Context,
    bridge: *const HostBridge,
    ids: &[DomNodeId],
) -> JsValue {
    // Collect first: the lazy iterator would hold `context` while
    // `from_iter` also needs it mutably.
    let handles: Vec<JsValue> = ids
        .iter()
        .map(|&id| JsValue::from(build_element_object(context, bridge, id)))
        .collect();
    JsValue::from(JsArray::from_iter(handles, context))
}

/// Reads a child element handle's stored `DomNodeId`, or `None` when
/// the value is not a valid element handle object (null, a plain
/// object, a primitive, or a stale/out-of-range id).
pub(crate) fn child_node_id(value: &JsValue, context: &mut Context) -> Option<DomNodeId> {
    let obj = value.as_object()?;
    let raw = obj.get(js_string!("__dom_node_id"), context).ok()?;
    let n = raw.as_number()?;
    if n < 0.0 || n.fract() != 0.0 {
        return None;
    }
    Some(DomNodeId(n as usize))
}

/// Parse a `style` attribute into `(property, value)`
/// declarations: property lower-cased and trimmed, value
/// trimmed, malformed chunks dropped. Order preserved;
/// duplicate properties keep every occurrence here and the
/// setters below collapse the one they write.
///
/// A solid-colour `background` shorthand canonicalizes to
/// `background-color` (the only background layer this
/// engine paints, and what the cascade resolves it to):
/// without this, `style="background:#123456"` read back
/// empty through `style.background`, clearing it removed
/// nothing, and the shorthand resurfaced after a
/// `backgroundColor` set/clear cycle (Dot #240 R1 P2).
/// Non-colour `background` values (images, positions —
/// unpainted here) keep their authored name and position.
/// Split a declaration block on top-level `;` only:
/// semicolons inside parentheses (`url(data:image/png;base64,…)`
/// — the data-URI case Neon #242 flagged), quoted strings,
/// and comments do not separate declarations. A naive
/// `split(';')` corrupted every declaration after a data
/// URI and reserialized the fragments as garbage.
/// Is the `(` at byte `i` a `url(` token opener? Byte
/// comparison only — slicing `text[i - 3..i]` panics when
/// `i - 3` lands mid-codepoint after multibyte text
/// (Dot #242 R6).
fn is_url_paren(bytes: &[u8], i: usize) -> bool {
    i >= 3
        && bytes[i - 3].eq_ignore_ascii_case(&b'u')
        && bytes[i - 2].eq_ignore_ascii_case(&b'r')
        && bytes[i - 1].eq_ignore_ascii_case(&b'l')
        && (i == 3
            || !matches!(bytes[i - 4], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_'))
}

fn split_declarations(attr: &str) -> Vec<&str> {
    let bytes = attr.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    // Paren stack (`true` = url(): comments are
    // recognised everywhere EXCEPT inside an unquoted
    // URL token, so parens/quotes/semicolons inside a
    // legal calc()/var() comment stay trivia (Dot R6).
    let mut parens: Vec<bool> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut comment = false;
    let mut i = 0;
    while i < bytes.len() {
        if comment {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                comment = false;
                i += 1;
            }
            i += 1;
            continue;
        }
        match quote {
            Some(q) => {
                if bytes[i] == b'\\' {
                    i += 1;
                } else if bytes[i] == q {
                    quote = None;
                }
            }
            None => match bytes[i] {
                b'/' if !parens.iter().any(|is_url| *is_url) && bytes.get(i + 1) == Some(&b'*') => {
                    comment = true;
                    i += 1;
                }
                b'"' | b'\'' => quote = Some(bytes[i]),
                b'(' => parens.push(is_url_paren(bytes, i)),
                b')' => {
                    parens.pop();
                }
                b';' if parens.is_empty() => {
                    parts.push(&attr[start..i]);
                    start = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    parts.push(&attr[start..]);
    parts
}

/// Strip a trailing `!important` (CSS allows whitespace
/// between `!` and `important`, case-insensitive),
/// returning `(value, was_important)`.
fn strip_important(value: &str) -> (&str, bool) {
    let trimmed = value.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(head) = lower.strip_suffix("important") {
        let head = head.trim_end();
        if let Some(head) = head.strip_suffix('!') {
            return (trimmed[..head.len()].trim_end(), true);
        }
    }
    (trimmed, false)
}

/// Remove `/* … */` comments (outside quoted strings)
/// for declaration identity: `/* note */ background: red`
/// is the `background` declaration (Dot #242 R4), and a
/// comment inside a value must not defeat colour parsing
/// or resurrect after a clear. Comments are trivia, not
/// preserved through CSSOM reserialization.
fn strip_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<u8> = None;
    // Paren stack: `true` for a `url(` paren. Inside an
    // unquoted URL token `/* … */` is path text, not a
    // comment (Dot #242 R5): `url(/assets/a/*b*/c.png)`
    // must survive reserialization byte-identical.
    let mut parens: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let in_url = parens.iter().any(|is_url| *is_url);
        match quote {
            Some(q) => {
                let ch_len = text[i..].chars().next().map_or(1, |c| c.len_utf8());
                out.push_str(&text[i..i + ch_len]);
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    let ch_len = text[i..].chars().next().map_or(1, |c| c.len_utf8());
                    out.push_str(&text[i..i + ch_len]);
                    i += ch_len - 1;
                } else if bytes[i] == q {
                    quote = None;
                }
                i += ch_len - 1;
            }
            None => {
                if !in_url && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    i += 2;
                    while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/'))
                    {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                    out.push(' ');
                    continue;
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    quote = Some(bytes[i]);
                } else if bytes[i] == b'(' {
                    parens.push(is_url_paren(bytes, i));
                } else if bytes[i] == b')' {
                    parens.pop();
                }
                // Push the full UTF-8 char, not the byte.
                let ch_len = text[i..].chars().next().map_or(1, |c| c.len_utf8());
                out.push_str(&text[i..i + ch_len]);
                i += ch_len;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn style_declarations(attr: &str) -> Vec<(String, String)> {
    split_declarations(attr)
        .into_iter()
        .filter_map(|chunk| {
            // First top-level ':' separates property from
            // value; colons inside url(...)/quotes belong
            // to the value (data URIs carry `data:`).
            let bytes = chunk.as_bytes();
            let mut parens: Vec<bool> = Vec::new();
            let mut quote: Option<u8> = None;
            let mut comment = false;
            let mut colon = None;
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if comment {
                    if b == b'*' && bytes.get(i) == Some(&b'/') {
                        comment = false;
                        i += 1;
                    }
                    continue;
                }
                match quote {
                    Some(q) => {
                        if b == q {
                            quote = None;
                        }
                    }
                    None => match b {
                        b'/' if !parens.iter().any(|is_url| *is_url)
                            && bytes.get(i) == Some(&b'*') =>
                        {
                            comment = true;
                            i += 1;
                        }
                        b'"' | b'\'' => quote = Some(b),
                        b'(' => parens.push(is_url_paren(bytes, i - 1)),
                        b')' => {
                            parens.pop();
                        }
                        b':' if parens.is_empty() => {
                            colon = Some(i - 1);
                            break;
                        }
                        _ => {}
                    },
                }
            }
            let colon = colon?;
            let mut prop = strip_comments(&chunk[..colon]).trim().to_ascii_lowercase();
            let value = strip_comments(&chunk[colon + 1..]).trim().to_string();
            if prop.is_empty() || value.is_empty() {
                return None;
            }
            if prop == "background" {
                // `background: red !important` canonicalizes
                // too (Neon #242): the priority suffix is
                // preserved on the canonical declaration so
                // the cascade tier is unchanged, instead of
                // the shorthand hiding from style.background
                // reads/clears and resurfacing later.
                let (colour, important) = strip_important(&value);
                if dom_css::style_parser::parse_color(colour).is_some() {
                    prop = "background-color".to_string();
                    let value = if important {
                        format!("{colour} !important")
                    } else {
                        colour.to_string()
                    };
                    return Some((prop, value));
                }
            }
            Some((prop, value))
        })
        .collect()
}

fn serialize_style_declarations(decls: &[(String, String)]) -> String {
    decls
        .iter()
        .map(|(prop, value)| format!("{prop}: {value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Read one declaration from the element's live `style`
/// attribute (`""` when absent, out of range, or no active
/// document — the CSSOM getter contract).
fn read_style_declaration(bridge: &HostBridge, id: DomNodeId, prop: &str) -> String {
    let Some(doc) = bridge.active_doc() else {
        return String::new();
    };
    let doc = unsafe { &*doc };
    if id.0 >= doc.nodes.len() {
        return String::new();
    }
    let attr = doc.get_attribute(id, "style").unwrap_or_default();
    style_declarations(&attr)
        .into_iter()
        .rev()
        .find(|(name, _)| name == prop)
        .map(|(_, value)| value)
        .unwrap_or_default()
}

/// Write (`Some`) or remove (`None`) one declaration in the
/// element's `style` attribute, preserving every other
/// declaration. Marks the DOM dirty only for a real change
/// on a connected element, like the Task 32 setters.
fn write_style_declaration(bridge: &HostBridge, id: DomNodeId, prop: &str, value: Option<&str>) {
    let Some(doc) = bridge.active_doc() else {
        return;
    };
    if id.0 >= unsafe { (*doc).nodes.len() } {
        return;
    }
    let connected = unsafe { (*doc).is_connected(id) };
    let previous = unsafe { (*doc).get_attribute(id, "style") }.unwrap_or_default();
    let mut decls: Vec<(String, String)> = style_declarations(&previous)
        .into_iter()
        .filter(|(name, _)| name != prop)
        .collect();
    if let Some(value) = value {
        decls.push((prop.to_string(), value.to_string()));
    }
    let next = serialize_style_declarations(&decls);
    // Compare semantically: a same-value write through a
    // differently formatted attribute is still a no-op.
    if style_declarations(&previous) == style_declarations(&next) {
        return;
    }
    unsafe {
        (*doc).set_attribute(id, "style".to_string(), next);
    }
    if connected {
        bridge.mutated.set(true);
    }
}

/// Compile an inline handler body (`onclick="…"`) into a
/// callable `(function (event) { … })`, or `None` when it
/// exceeds the script-size cap or does not parse (a broken
/// inline handler is a null handler, never a crash).
pub(crate) fn compile_inline_handler(context: &mut Context, code: &str) -> Option<JsObject> {
    check_script_size(code).ok()?;
    // Newline before the closing brace: a trailing `//`
    // comment in the attribute must not comment it out.
    let wrapped = format!("(function (event) {{ {code}\n}})");
    let value = context.eval(Source::from_bytes(wrapped.as_bytes())).ok()?;
    value.as_callable().cloned()
}

/// Current `onclick` content attribute for `id`, if a
/// document is active.
fn onclick_attr(bridge: &HostBridge, id: DomNodeId) -> Option<String> {
    let doc = bridge.active_doc()?;
    let doc = unsafe { &*doc };
    if id.0 >= doc.nodes.len() {
        return None;
    }
    doc.get_attribute(id, "onclick")
}

/// Write the handler slot for (id, "click"): `callback`
/// replaces the slot's registration IN PLACE when one
/// exists (position among `addEventListener` listeners is
/// preserved, Neon #242), appends when the slot was null,
/// and `None` clears it. `attr_snapshot` records the
/// content attribute reconciled by this write. Returns
/// false only when a fresh append would exceed
/// `MAX_LISTENERS`.
fn write_handler_slot(
    bridge: &HostBridge,
    id: DomNodeId,
    callback: Option<JsObject>,
    attr_snapshot: Option<u64>,
) -> bool {
    let key = (id, "click".to_string());
    let existing = bridge
        .property_handlers
        .borrow()
        .get(&key)
        .and_then(|slot| slot.registration_id);
    match callback {
        Some(callback) => {
            let mut listeners = bridge.listeners.borrow_mut();
            let list = listeners.entry(key.clone()).or_default();
            if let Some(old) = existing {
                if let Some(entry) = list.iter_mut().find(|(rid, _)| *rid == old) {
                    // Stable slot identity (Dot #242 R3
                    // P2): keep the registration ID, swap
                    // only the callback, so a dispatch
                    // snapshot still recognises the slot
                    // and runs the live callback even when
                    // an earlier listener reassigned it.
                    entry.1 = callback;
                    let registration_id = old;
                    drop(listeners);
                    bridge.property_handlers.borrow_mut().insert(
                        key,
                        HandlerSlot {
                            registration_id: Some(registration_id),
                            attr_snapshot,
                        },
                    );
                    return true;
                }
            }
            if bridge.listener_count.get() >= MAX_LISTENERS {
                return false;
            }
            let registration_id = bridge.next_listener_id.get();
            bridge.next_listener_id.set(registration_id + 1);
            list.push((registration_id, callback));
            bridge.listener_count.set(bridge.listener_count.get() + 1);
            drop(listeners);
            bridge.property_handlers.borrow_mut().insert(
                key,
                HandlerSlot {
                    registration_id: Some(registration_id),
                    attr_snapshot,
                },
            );
            true
        }
        None => {
            if let Some(old) = existing {
                let mut listeners = bridge.listeners.borrow_mut();
                if let Some(list) = listeners.get_mut(&key) {
                    let before = list.len();
                    list.retain(|(rid, _)| *rid != old);
                    let removed = before - list.len();
                    bridge
                        .listener_count
                        .set(bridge.listener_count.get().saturating_sub(removed));
                }
            }
            bridge.property_handlers.borrow_mut().insert(
                key,
                HandlerSlot {
                    registration_id: None,
                    attr_snapshot,
                },
            );
            true
        }
    }
}

/// Reconcile the slot with the current `onclick` content
/// attribute: if the attribute changed since the slot last
/// saw it, the attribute wins (compile + replace in
/// place, or clear when removed) — the inline attribute
/// and the IDL property are one handler (Neon #242). An
/// unchanged attribute leaves an IDL assignment/clear
/// untouched. First materialization of a parse-time
/// attribute inserts at the FRONT of the listener list:
/// the attribute predates every script-registered
/// listener, matching the old inline-first dispatch.
pub(crate) fn reconcile_onclick_slot(bridge: &HostBridge, context: &mut Context, id: DomNodeId) {
    let attr = onclick_attr(bridge, id);
    let attr_hash_now = attr.as_deref().map(attr_hash);
    let key = (id, "click".to_string());
    let slot = bridge.property_handlers.borrow().get(&key).copied();
    match slot {
        Some(slot) if slot.attr_snapshot == attr_hash_now => {}
        Some(_) => {
            let callback = attr
                .as_deref()
                .and_then(|code| compile_inline_handler(context, code));
            write_handler_slot(bridge, id, callback, attr_hash_now);
        }
        None => {
            let Some(code) = attr.as_deref() else {
                return;
            };
            let Some(callback) = compile_inline_handler(context, code) else {
                // Broken inline handler: record the snapshot
                // so dispatch does not recompile every click.
                bridge.property_handlers.borrow_mut().insert(
                    key,
                    HandlerSlot {
                        registration_id: None,
                        attr_snapshot: attr_hash_now,
                    },
                );
                return;
            };
            if bridge.listener_count.get() >= MAX_LISTENERS {
                return;
            }
            let registration_id = bridge.next_listener_id.get();
            bridge.next_listener_id.set(registration_id + 1);
            bridge
                .listeners
                .borrow_mut()
                .entry(key.clone())
                .or_default()
                .insert(0, (registration_id, callback));
            bridge.listener_count.set(bridge.listener_count.get() + 1);
            bridge.property_handlers.borrow_mut().insert(
                key,
                HandlerSlot {
                    registration_id: Some(registration_id),
                    attr_snapshot: attr_hash_now,
                },
            );
        }
    }
}

/// Explicit content-attribute write (`setAttribute` /
/// `removeAttribute` of `onclick`): always activates the
/// attribute as the handler, even when its text is
/// identical to the snapshot an IDL assignment/clear last
/// reconciled (Dot #242 R3 P2), and a first handler added
/// this way appends after earlier listeners instead of
/// taking the parse-time front position.
fn apply_onclick_attribute(bridge: &HostBridge, context: &mut Context, id: DomNodeId) {
    let attr = onclick_attr(bridge, id);
    let attr_snapshot = attr.as_deref().map(attr_hash);
    let callback = attr
        .as_deref()
        .and_then(|code| compile_inline_handler(context, code));
    write_handler_slot(bridge, id, callback, attr_snapshot);
}

/// Element handle returned by `document.getElementById`,
/// `document.querySelector`, and `document.createElement`: `setText`,
/// `getText`, `setAttribute`, `getAttribute`, `appendChild`, `remove`,
/// `addClass`, `removeClass`, `toggleClass`, plus subtree-scoped
/// `querySelector` / `querySelectorAll` (Task 25) and `matches` /
/// `closest` (Task 26), plus `cloneNode` / `replaceChild`
/// (Task 29), plus `hasAttribute` / `removeAttribute` and the
/// live read-only `tagName` accessor (Task 30), plus `contains`
/// and the live read-only `firstElementChild` /
/// `lastElementChild` accessors (Task 31), plus live read-only
/// `parentElement` / `children` / `nextElementSibling` /
/// `previousElementSibling` accessors (Task 27), plus
/// `insertBefore` / `remove` (Task 28), and the live
/// read/write `id` / `className` / `textContent` accessors
/// (Task 32), and the live read/write `value` / `checked`
/// accessors (Task 33), and the live read-only
/// `childElementCount` accessor (Task 34), and the
/// subtree-scoped `getElementsByTagName` /
/// `getElementsByClassName` (Task 36), plus
/// `toggleAttribute` / `getAttributeNames` (Task 37), plus
/// `before` / `after` (Task 38), plus
/// `prepend` / `replaceWith` (Task 39), plus
/// `append` / `replaceChildren` (Task 40),
/// plus `insertAdjacentElement` / `hasAttributes` (Task 41),
/// plus the live read-only `isConnected` / `nodeType` /
/// `nodeName` accessors (Task 42),
/// plus `focus` / `blur` (Task 43),
/// plus the live read-only `classList` accessor with
/// `add` / `remove` / `toggle` / `contains` (Task 44),
/// plus the live read-only `firstChild` / `lastChild` /
/// `nextSibling` / `previousSibling` accessors, including text
/// nodes (Task 45),
/// plus the live read/write `nodeValue` accessor — a string for
/// text nodes, `null` for elements / the document (Task 47),
/// plus the live read-only `dataset` accessor — a Proxy over
/// the element's `data-*` attributes (Task 48).
///
/// The handle stores its node's `DomNodeId` as the internal numeric
/// property `__dom_node_id`, so host methods can identify child
/// handles passed back from JS.
pub(crate) fn build_element_object(
    context: &mut Context,
    bridge: *const HostBridge,
    id: DomNodeId,
) -> JsObject {
    // The four traversal getters are built before the
    // `ObjectInitializer` borrows `context` mutably: each needs
    // `context.realm()` to build a `JsFunction` from its native
    // closure (same constraint as the Task 22 `defaultPrevented`
    // getter in `build_event_object`). Each reads the live DOM at
    // access time, so a listener that mutates the tree and then
    // reads `this.parentElement` observes the new tree; a snapshot
    // captured at build time would go stale. The accessors have no
    // setters, so the properties are read-only. No active document
    // or a detached element reads as `null` / `[]`, never a panic
    // (Task 27).
    let get_parent_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.parent_element(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get parentElement"))
    .length(0)
    .constructor(false)
    .build();
    let get_children = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            let ids = doc.element_children(id);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
    )
    .name(js_string!("get children"))
    .length(0)
    .constructor(false)
    .build();
    let get_next_element_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.next_element_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get nextElementSibling"))
    .length(0)
    .constructor(false)
    .build();
    let get_previous_element_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.previous_element_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get previousElementSibling"))
    .length(0)
    .constructor(false)
    .build();
    // The `tagName` getter (Task 30) is built here with the
    // traversal getters for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It reads the live DOM at access time and
    // returns the ASCII-uppercase tag name, or `null` with no active
    // document / for a non-element — never a panic.
    let get_tag_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.tag_name(id) {
                None => Ok(JsValue::null()),
                Some(tag) => Ok(JsValue::from(JsString::from(tag))),
            }
        }),
    )
    .name(js_string!("get tagName"))
    .length(0)
    .constructor(false)
    .build();
    // The `firstElementChild` / `lastElementChild` getters (Task
    // 31) are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each reads the
    // live DOM at access time and returns the boundary element
    // child, or `null` with no active document / when there is no
    // element child / when this element is detached — never a
    // panic.
    let get_first_element_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.first_element_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get firstElementChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_last_element_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.last_element_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get lastElementChild"))
    .length(0)
    .constructor(false)
    .build();
    // The `id` / `className` / `textContent` accessors (Task 32)
    // are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each is a live
    // read/write accessor: the getter reads the live DOM at access
    // time (a missing attribute, an out-of-range id, or no active
    // document reads as `""` per the DOM spec), and the setter
    // writes through the matching `dom_css` helper only when the
    // value actually changes, marking the DOM dirty only for
    // connected elements. All of them work on detached elements,
    // consistent with `getAttribute` / `setAttribute` / `getText` /
    // `setText` — only the dirty marking is gated on
    // connectedness. Every access range-checks the arena index
    // first, because `get_attribute` / `set_attribute` /
    // `set_text_content` / `inner_text` index `nodes` directly
    // (Task 30 noted the same for the attribute helpers).
    let get_id = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.get_attribute(id, "id").unwrap_or_default()
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(value)))
        }),
    )
    .name(js_string!("get id"))
    .length(0)
    .constructor(false)
    .build();
    let set_id = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.id = val` (Task 32): a non-string value is a
            // safe no-op (`arg_string_strict`, no `ToString`
            // coercion). A same-value write is a no-op too, so
            // assigning the current id never marks the DOM dirty.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            let previous = unsafe { (*doc).get_attribute(id, "id") };
            if previous.as_deref() == Some(val.as_str()) {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_attribute(id, "id".to_string(), val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set id"))
    .length(1)
    .constructor(false)
    .build();
    let get_class_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.get_attribute(id, "class").unwrap_or_default()
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(value)))
        }),
    )
    .name(js_string!("get className"))
    .length(0)
    .constructor(false)
    .build();
    let set_class_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.className = val` (Task 32): same rules as
            // the `id` setter — non-string is a no-op, a
            // same-value write is a no-op, and the DOM is marked
            // dirty only for a real change on a connected element.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            let previous = unsafe { (*doc).get_attribute(id, "class") };
            if previous.as_deref() == Some(val.as_str()) {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_attribute(id, "class".to_string(), val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set className"))
    .length(1)
    .constructor(false)
    .build();
    let get_text_content = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let text = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    if id.0 >= doc.nodes.len() {
                        String::new()
                    } else {
                        doc.inner_text(id)
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
    )
    .name(js_string!("get textContent"))
    .length(0)
    .constructor(false)
    .build();
    let set_text_content = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.textContent = val` (Task 32): same rules as
            // the `id` setter, with the current text read through
            // `inner_text` (the same helper as `getText`) and the
            // write through `set_text_content`.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            let connected = unsafe { (*doc).is_connected(id) };
            // For the current <title> element, compare against the
            // effective title: an untouched parsed title has empty
            // inner_text (its text lives in the parser cache), so
            // comparing inner_text alone would make clearing it a
            // no-op (PR #33 follow-up review 2 P2).
            let previous = unsafe {
                if (*doc).is_current_title_element(id) {
                    (*doc).document_title()
                } else {
                    (*doc).inner_text(id)
                }
            };
            // Same-value write is a no-op only when the children
            // already are plain text (issue #49): nested element
            // children must still be replaced even when the
            // resulting text is unchanged. The current <title>
            // may hold its parsed text only in the cache, so
            // text-only children suffice there.
            let already_plain = unsafe {
                (*doc).is_plain_text_content(id, &val)
                    || ((*doc).is_current_title_element(id) && (*doc).has_no_element_children(id))
            };
            if previous == val && already_plain {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).set_text_content(id, val);
            }
            if connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set textContent"))
    .length(1)
    .constructor(false)
    .build();
    // The `onclick` event-handler IDL property and the
    // `style` accessor (2026-12-25 laptop real-display
    // test): the fixture registered its handler the way
    // most pages do — `element.onclick = function () {…}`
    // — and mutated `document.body.style.background`.
    // Neither existed, so the assignment landed as a plain
    // JS property dispatch never invoked and the click
    // silently did nothing. `onclick` registers into the
    // same listener registry as `addEventListener`, in
    // the ONE handler slot it shares with the inline
    // `onclick` content attribute (bridge
    // `property_handlers`; Neon #242): whichever was set
    // last is the handler, reassignment preserves the
    // slot's position, `null`/non-callable clears it,
    // and returning `false` cancels the default action.
    let get_onclick = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // The getter reads the one handler slot: an
            // inline-only handler materializes and reads
            // back as a function, an IDL assignment reads
            // back as itself, a cleared slot reads null.
            reconcile_onclick_slot(bridge, ctx, id);
            let handler = bridge
                .property_handlers
                .borrow()
                .get(&(id, "click".to_string()))
                .and_then(|slot| slot.registration_id)
                .and_then(|registration_id| {
                    bridge
                        .listeners
                        .borrow()
                        .get(&(id, "click".to_string()))
                        .and_then(|list| {
                            list.iter()
                                .find(|(rid, _)| *rid == registration_id)
                                .map(|(_, callback)| callback.clone())
                        })
                });
            Ok(match handler {
                Some(callback) => JsValue::from(callback),
                None => JsValue::null(),
            })
        }),
    )
    .name(js_string!("get onclick"))
    .length(0)
    .constructor(false)
    .build();
    let set_onclick = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Reconcile first so replacing an inline
            // handler keeps the slot's original position;
            // then the IDL write wins until the content
            // attribute itself changes. `null` /
            // non-callable clears (DOM converts to null);
            // it never throws, and an unchanged attribute
            // does not resurrect the handler afterwards.
            reconcile_onclick_slot(bridge, ctx, id);
            let attr_snapshot = onclick_attr(bridge, id).as_deref().map(attr_hash);
            let callback = args.first().and_then(|value| value.as_callable()).cloned();
            write_handler_slot(bridge, id, callback, attr_snapshot);
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set onclick"))
    .length(1)
    .constructor(false)
    .build();
    // `element.style`: a fresh CSSStyleDeclaration-shaped
    // object per access, backed live by the `style`
    // attribute (the dataset/classList pattern). Only the
    // colour properties the paint pipeline consumes are
    // exposed — `background`, `backgroundColor`, `color`,
    // plus `cssText` — each validated with the same
    // `parse_color` the cascade uses: an invalid value is
    // a CSSOM no-op, an empty string removes the
    // declaration. `background` reads/writes the
    // `background-color` declaration (the only background
    // layer this engine paints).
    let get_style = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge_ptr = bridge;
            // Build every accessor function before the
            // ObjectInitializer borrows `ctx` mutably
            // (`ctx.realm()` needs it immutably).
            let mut accessors = Vec::new();
            for (js_name, prop) in [
                ("background", "background-color"),
                ("backgroundColor", "background-color"),
                ("color", "color"),
            ] {
                let getter = FunctionObjectBuilder::new(
                    ctx.realm(),
                    NativeFunction::from_copy_closure(move |_, _, _| {
                        // SAFETY: see above.
                        let bridge = unsafe { &*bridge_ptr };
                        Ok(JsValue::from(JsString::from(read_style_declaration(
                            bridge, id, prop,
                        ))))
                    }),
                )
                .name(JsString::from(format!("get {js_name}")))
                .length(0)
                .constructor(false)
                .build();
                let setter = FunctionObjectBuilder::new(
                    ctx.realm(),
                    NativeFunction::from_copy_closure(move |_, args, _| {
                        // SAFETY: see above.
                        let bridge = unsafe { &*bridge_ptr };
                        let Some(val) = arg_string_strict(args, 0) else {
                            return Ok(JsValue::undefined());
                        };
                        let val = val.trim();
                        if val.is_empty() {
                            write_style_declaration(bridge, id, prop, None);
                        } else if dom_css::style_parser::parse_color(val).is_some() {
                            write_style_declaration(bridge, id, prop, Some(val));
                        }
                        // Invalid colour: CSSOM drops the
                        // declaration, keeping the old value.
                        Ok(JsValue::undefined())
                    }),
                )
                .name(JsString::from(format!("set {js_name}")))
                .length(1)
                .constructor(false)
                .build();
                accessors.push((js_name, getter, setter));
            }
            let get_css_text = FunctionObjectBuilder::new(
                ctx.realm(),
                NativeFunction::from_copy_closure(move |_, _, _| {
                    // SAFETY: see above.
                    let bridge = unsafe { &*bridge_ptr };
                    let text = match bridge.active_doc() {
                        Some(doc) => {
                            let doc = unsafe { &*doc };
                            if id.0 >= doc.nodes.len() {
                                String::new()
                            } else {
                                serialize_style_declarations(&style_declarations(
                                    &doc.get_attribute(id, "style").unwrap_or_default(),
                                ))
                            }
                        }
                        None => String::new(),
                    };
                    Ok(JsValue::from(JsString::from(text)))
                }),
            )
            .name(js_string!("get cssText"))
            .length(0)
            .constructor(false)
            .build();
            let set_css_text = FunctionObjectBuilder::new(
                ctx.realm(),
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // SAFETY: see above.
                    let bridge = unsafe { &*bridge_ptr };
                    let Some(val) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::undefined());
                    };
                    // Replace the whole declaration block;
                    // the cascade validates each declaration
                    // at resolve time, exactly as for a
                    // parsed `style` attribute.
                    let Some(doc) = bridge.active_doc() else {
                        return Ok(JsValue::undefined());
                    };
                    if id.0 >= unsafe { (*doc).nodes.len() } {
                        return Ok(JsValue::undefined());
                    }
                    let connected = unsafe { (*doc).is_connected(id) };
                    let previous = unsafe { (*doc).get_attribute(id, "style") }.unwrap_or_default();
                    let next = serialize_style_declarations(&style_declarations(&val));
                    if style_declarations(&previous) != style_declarations(&next) {
                        unsafe {
                            (*doc).set_attribute(id, "style".to_string(), next);
                        }
                        if connected {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::undefined())
                }),
            )
            .name(js_string!("set cssText"))
            .length(1)
            .constructor(false)
            .build();
            let mut decl = ObjectInitializer::new(ctx);
            for (js_name, getter, setter) in accessors {
                decl.accessor(
                    JsString::from(js_name),
                    Some(getter),
                    Some(setter),
                    Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
                );
            }
            decl.accessor(
                js_string!("cssText"),
                Some(get_css_text),
                Some(set_css_text),
                Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
            );
            Ok(JsValue::from(decl.build()))
        }),
    )
    .name(js_string!("get style"))
    .length(0)
    .constructor(false)
    .build();
    // The `value` / `checked` accessors (Task 33) are built here
    // with the Task 32 accessors for the same reason: they need
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. Each is a live read/write accessor: the
    // getter reads the live DOM at access time, and the setter
    // writes through the matching `dom_css` helper, which returns
    // `true` only when the value actually changes, so a
    // same-value write never marks the DOM dirty. All of them
    // work on detached elements — only the dirty marking is gated
    // on connectedness. The `dom_css` helpers range-check the
    // arena index themselves (`node_value` / `set_node_value` /
    // `node_checked` / `set_node_checked`, plus `is_connected`),
    // so a stale handle can never panic — unlike the Task 32
    // accessors, no explicit range-check is needed here.
    let get_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    // Select value derives from options
                    // (ADR-0081); other controls read the
                    // stored field.
                    let is_select = matches!(
                        doc.nodes.get(id.0).map(|n| &n.kind),
                        Some(dom_css::NodeKind::Element { tag, .. }) if tag == "select"
                    );
                    if is_select {
                        doc.select_value(id)
                    } else {
                        doc.node_value(id).unwrap_or("").to_string()
                    }
                }
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(value.as_str())))
        }),
    )
    .name(js_string!("get value"))
    .length(0)
    .constructor(false)
    .build();
    let set_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.value = val` (Task 33): a non-string value is
            // a safe no-op (`arg_string_strict`, no `ToString`
            // coercion). The `dom_css` helper reports whether the
            // value actually changed, so the DOM is marked dirty
            // only for a real change on a connected element.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_node_value(id, val) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set value"))
    .length(1)
    .constructor(false)
    .build();
    let get_checked = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let checked = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    doc.node_checked(id)
                }
                None => false,
            };
            Ok(JsValue::from(checked))
        }),
    )
    .name(js_string!("get checked"))
    .length(0)
    .constructor(false)
    .build();
    let set_checked = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.checked = val` (Task 33): only a real
            // boolean is accepted (`as_boolean()` on the first
            // argument); numbers, strings, `null`, and other
            // non-boolean values are safe no-ops without coercion
            // and without panic. The `dom_css` helper reports
            // whether the status actually changed, so the DOM is
            // marked dirty only for a real change on a connected
            // element.
            let Some(checked) = args.get_or_undefined(0).as_boolean() else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_node_checked(id, checked) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set checked"))
    .length(1)
    .constructor(false)
    .build();
    // The `childElementCount` getter (Task 34) is built here with
    // the traversal getters for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It reads the live DOM at access time and
    // returns the count of direct element children as a JS number,
    // or `0` with no active document / when this element is
    // detached — never a panic. The `is_connected` guard lives in
    // `child_element_count` (Task 27 contract).
    let get_child_element_count = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let count = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).child_element_count(id) },
                None => 0,
            };
            Ok(JsValue::from(count as u32))
        }),
    )
    .name(js_string!("get childElementCount"))
    .length(0)
    .constructor(false)
    .build();
    // The `isConnected` / `nodeType` / `nodeName` getters (Task
    // 42) are built here with the traversal getters for the same
    // reason: they need `context.realm()` before the
    // `ObjectInitializer` borrows `context` mutably. Each reads
    // the live DOM at access time and never marks it dirty, so
    // they track connect/disconnect mutations without causing
    // them. `isConnected` reuses `is_connected` (Task 27),
    // `nodeType` the new `node_type` helper, and `nodeName`
    // `tag_name` (Task 30), which already returns the tag in
    // ASCII uppercase — no second conversion. With no active
    // document they read as `false` / `0` / `""`, never a panic.
    let get_is_connected = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let connected = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).is_connected(id) },
                None => false,
            };
            Ok(JsValue::from(connected))
        }),
    )
    .name(js_string!("get isConnected"))
    .length(0)
    .constructor(false)
    .build();
    let get_node_type = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let code = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).node_type(id) },
                None => 0,
            };
            Ok(JsValue::from(u32::from(code)))
        }),
    )
    .name(js_string!("get nodeType"))
    .length(0)
    .constructor(false)
    .build();
    let get_node_name = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsString::from("")));
            };
            let doc = unsafe { &*doc };
            match doc.tag_name(id) {
                None => Ok(JsValue::from(JsString::from(""))),
                Some(tag) => Ok(JsValue::from(JsString::from(tag))),
            }
        }),
    )
    .name(js_string!("get nodeName"))
    .length(0)
    .constructor(false)
    .build();
    // The `classList` getter (Task 44) is built here with the
    // other live read-only accessors for the same reason: it
    // needs `context.realm()` before the `ObjectInitializer`
    // borrows `context` mutably. Each access builds a FRESH
    // classList object (no identity is promised across accesses),
    // but every method on it closes over the same `(bridge,
    // element id)` and reads the live arena at call time, so the
    // object behaves like the standard live `DOMTokenList` for
    // our purposes. The methods use the exact closure mechanism
    // as the element methods: `NativeFunction::from_copy_closure`
    // with a `move` closure capturing `bridge` (a `*const
    // HostBridge`) and `id` (a `DomNodeId`) — both `Copy`, so the
    // closure itself is `Copy` — and the `ObjectInitializer`
    // inside the getter builds the four methods with `ctx`, the
    // `&mut Context` the getter receives. No new handle type is
    // needed: the classList object is a plain JS object whose
    // methods capture the element id directly.
    let get_class_list = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let mut init = ObjectInitializer::new(ctx);
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.add(class)` (Task 44): a
                    // non-string, missing, or empty argument is
                    // a safe no-op returning `undefined` (the
                    // helper also rejects invalid tokens). The
                    // DOM is marked dirty only when the class
                    // attribute actually changed on a connected
                    // element.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::undefined());
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    if let Some(doc) = bridge.active_doc() {
                        let changed = unsafe { (*doc).class_list_add(id, &token) };
                        if changed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::undefined())
                }),
                js_string!("add"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.remove(class)` (Task 44): same
                    // shape as `add`, delegating to
                    // `class_list_remove`.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::undefined());
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    if let Some(doc) = bridge.active_doc() {
                        let changed = unsafe { (*doc).class_list_remove(id, &token) };
                        if changed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::undefined())
                }),
                js_string!("remove"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.toggle(class)` (Task 44): returns
                    // a JS boolean `present_after` (`false` for
                    // an invalid token or no active document).
                    // The DOM is marked dirty only when the class
                    // attribute actually changed on a connected
                    // element.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::from(false));
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    let present_after = match bridge.active_doc() {
                        Some(doc) => {
                            let (present_after, mutated) =
                                unsafe { (*doc).class_list_toggle(id, &token) };
                            if mutated && unsafe { (*doc).is_connected(id) } {
                                bridge.mutated.set(true);
                            }
                            present_after
                        }
                        None => false,
                    };
                    Ok(JsValue::from(present_after))
                }),
                js_string!("toggle"),
                1,
            );
            init.function(
                NativeFunction::from_copy_closure(move |_, args, _| {
                    // `classList.contains(class)` (Task 44):
                    // read-only, never marks the DOM dirty; a
                    // non-string or missing argument reads as
                    // `false`, like the helper for an invalid
                    // token.
                    let Some(token) = arg_string_strict(args, 0) else {
                        return Ok(JsValue::from(false));
                    };
                    // `bridge` is the `&HostBridge` captured from
                    // the `classList` getter scope above (dereferenced
                    // once from the raw pointer there); no second
                    // deref is needed here.
                    let found = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).class_list_contains(id, &token) },
                        None => false,
                    };
                    Ok(JsValue::from(found))
                }),
                js_string!("contains"),
                1,
            );
            Ok(init.build().into())
        }),
    )
    .name(js_string!("get classList"))
    .length(0)
    .constructor(false)
    .build();
    let get_dataset = build_dataset_getter(context, bridge, id);
    // The `firstChild` / `lastChild` / `nextSibling` /
    // `previousSibling` getters (Task 45) are built here with the
    // traversal getters for the same reason: they need
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. Unlike `firstElementChild` /
    // `lastElementChild` (Task 31) and `nextElementSibling` /
    // `previousElementSibling` (Task 27), they read the RAW
    // children list and so return text nodes as well as elements
    // — a text node reads as a handle built by
    // `build_element_object`, which is safe for text ids (every
    // getter range-checks, the dom helpers no-op for
    // non-elements, `nodeType` is 3, `nodeName` is `""`). Each
    // reads the live DOM at access time and returns the node, or
    // `null` with no active document / when there is no such node
    // / when this element is detached — never a panic.
    let get_first_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.first_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get firstChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_last_child = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.last_child(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get lastChild"))
    .length(0)
    .constructor(false)
    .build();
    let get_next_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.next_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get nextSibling"))
    .length(0)
    .constructor(false)
    .build();
    let get_previous_sibling = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.previous_sibling(id) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get previousSibling"))
    .length(0)
    .constructor(false)
    .build();
    // The `nodeValue` accessor (Task 47) is built here with the
    // Task 32/33 accessors for the same reason: it needs
    // `context.realm()` before the `ObjectInitializer` borrows
    // `context` mutably. It is a live read/write accessor (getter
    // + setter), NOT read-only — following the Task 33
    // `value` / `checked` pattern, not the Task 42 read-only
    // pattern. The getter reads the live DOM at access time and
    // returns the text of a text node, or `null` for elements /
    // the document / no active document (standard DOM: `nodeValue`
    // is a string for text nodes and `null` for elements).
    // The setter writes through the matching `dom_css` helper,
    // which returns `true` only when the text actually changed,
    // so a same-value write never marks the DOM dirty; setting
    // on an element or the document is a safe no-op (the helper
    // returns `false`). Both work on detached nodes — only the
    // dirty marking is gated on connectedness. The `dom_css`
    // helpers range-check the arena index themselves
    // (`text_node_value` / `set_text_node_value`, plus
    // `is_connected`), so a stale handle can never panic.
    let get_node_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => {
                    let doc = unsafe { &*doc };
                    doc.text_node_value(id)
                }
                None => None,
            };
            match value {
                Some(text) => Ok(JsValue::from(JsString::from(text))),
                None => Ok(JsValue::null()),
            }
        }),
    )
    .name(js_string!("get nodeValue"))
    .length(0)
    .constructor(false)
    .build();
    let set_node_value = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `node.nodeValue = val` (Task 47): a non-string value
            // is a safe no-op (`arg_string_strict`, no `ToString`
            // coercion). The `dom_css` helper reports whether the
            // text actually changed, so the DOM is marked dirty
            // only for a real change on a connected node.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let changed = unsafe { (*doc).set_text_node_value(id, &val) };
            if changed && connected {
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set nodeValue"))
    .length(1)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.property(
        js_string!("__dom_node_id"),
        JsValue::from(id.0 as f64),
        Attribute::all(),
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let text = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).set_text_content(id, text);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setText"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let text = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).inner_text(id) },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
        js_string!("getText"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Direct alias of `getText()`: returns the exact same value
            // via `doc.inner_text(id)`. Deliberately NOT coupled to
            // layout CSS visibility (display: none) — `js_runtime`
            // depends only on `dom_css` and `boa_engine`, never on
            // `layout` — so a hidden node's text reads identically here;
            // visibility-aware innerText is a follow-up task.
            let text = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).inner_text(id) },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(text)))
        }),
        js_string!("getInnerText"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let name = arg_string(args, 0, ctx)?;
            let value = arg_string(args, 1, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                let is_onclick = name.eq_ignore_ascii_case("onclick");
                if is_onclick {
                    // Materialize a parse-time handler at
                    // its front position before the write,
                    // so replacing it keeps that position
                    // instead of appending (Dot #242 R4).
                    reconcile_onclick_slot(bridge, ctx, id);
                }
                unsafe {
                    (*doc).set_attribute(id, name, value);
                }
                bridge.mutated.set(true);
                if is_onclick {
                    apply_onclick_attribute(bridge, ctx, id);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setAttribute"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let name = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let value = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).get_attribute(id, &name) },
                None => None,
            };
            match value {
                Some(value) => Ok(JsValue::from(JsString::from(value))),
                None => Ok(JsValue::null()),
            }
        }),
        js_string!("getAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.hasAttribute(name)` (Task 30): whether this
            // element has the attribute. A non-string, missing, or
            // empty argument is `false` without panic and without
            // `ToString` coercion (`arg_string_strict`). Works on
            // connected and detached elements, consistent with
            // `getAttribute`; no active document is `false`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            if name.is_empty() {
                return Ok(JsValue::from(false));
            }
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.has_attribute(id, &name)))
        }),
        js_string!("hasAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.removeAttribute(name)` (Task 30): removes the
            // attribute and returns `undefined`. A non-string,
            // missing, or empty argument is a safe no-op. The DOM is
            // marked dirty only when a connected element actually
            // lost an attribute (`is_connected(id) &&
            // remove_attribute(id, name)`, the Task 28 `remove()`
            // pattern), so removing a non-existent attribute or
            // removing one on a detached element never raises
            // `DomEpoch`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            if name.is_empty() {
                return Ok(JsValue::undefined());
            }
            if let Some(doc) = bridge.active_doc() {
                let connected = unsafe { (*doc).is_connected(id) };
                if name.eq_ignore_ascii_case("onclick") {
                    reconcile_onclick_slot(bridge, ctx, id);
                }
                let removed = unsafe { (*doc).remove_attribute(id, &name) };
                if connected && removed {
                    bridge.mutated.set(true);
                }
                if removed && name.eq_ignore_ascii_case("onclick") {
                    apply_onclick_attribute(bridge, ctx, id);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.toggleAttribute(name, force)` (Task 37):
            // toggles the attribute and returns whether it is
            // present afterwards. A non-string, missing, or empty
            // name is `false` without mutation and without
            // `ToString` coercion (`arg_string_strict`). The
            // optional 2nd argument is `force`: `undefined` (or
            // missing) means flip, otherwise it is evaluated with
            // `to_boolean()` — so `0` / `null` coerce to `false`
            // and `'yes'` to `true`. The brief specifies this
            // coercion deliberately, unlike the Task 33 `checked`
            // setter, which used strict `as_boolean()`. The DOM
            // is marked dirty only when a connected element
            // actually gained or lost the attribute (`mutated &&
            // is_connected(id)`), so force no-ops and toggles on
            // detached elements never raise `DomEpoch`. No active
            // document is `false`.
            let Some(name) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            if name.is_empty() {
                return Ok(JsValue::from(false));
            }
            let force_arg = args.get_or_undefined(1);
            let force = if force_arg.is_undefined() {
                None
            } else {
                Some(force_arg.to_boolean())
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let connected = unsafe { (*doc).is_connected(id) };
            let (present, mutated) = unsafe { (*doc).toggle_attribute(id, &name, force) };
            if connected && mutated {
                bridge.mutated.set(true);
            }
            Ok(JsValue::from(present))
        }),
        js_string!("toggleAttribute"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.getAttributeNames()` (Task 37): the
            // lexicographically sorted list of this element's
            // attribute names. Works on connected and detached
            // elements, consistent with `getAttribute` /
            // `hasAttribute` / `tagName` (no `is_connected`
            // gate, unlike the Task 27/36 query APIs).
            // Read-only: never marks the DOM dirty. No active
            // document is `[]`.
            let names = match bridge.active_doc() {
                Some(doc) => unsafe { &*doc }.attribute_names(id),
                None => Vec::new(),
            };
            Ok(JsValue::from(JsArray::from_iter(
                names.into_iter().map(|n| JsValue::from(JsString::from(n))),
                ctx,
            )))
        }),
        js_string!("getAttributeNames"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.hasAttributes()` (Task 41): `true` when
            // this element owns at least one attribute. Works on
            // connected and detached elements, consistent with
            // `getAttribute` / `hasAttribute` /
            // `getAttributeNames` (no `is_connected` gate).
            // Read-only: never marks the DOM dirty. No active
            // document is `false`.
            let has = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).has_attributes(id) },
                None => false,
            };
            Ok(JsValue::from(has))
        }),
        js_string!("hasAttributes"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                // Not a valid element handle: safely return undefined
                // without panicking or touching the DOM.
                return Ok(JsValue::undefined());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::undefined());
            };
            if child_id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::undefined());
            }
            unsafe {
                (*doc).append_child(id, child_id);
            }
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("appendChild"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.insertBefore(newNode, referenceNode)` (Task
            // 28): inserts `newNode` into this element's children
            // just before `referenceNode` — or at the end when it
            // is null / undefined / missing. A non-handle newNode,
            // an invalid referenceNode, no active document, or an
            // `insert_before` failure (cycle, or the reference is
            // not a child of this element) returns `null` without
            // mutating the DOM and without panicking. On success
            // the DOM is marked dirty like `appendChild` and the
            // handle for the inserted child is returned.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let ref_id = match args.get(1) {
                None => None,
                Some(v) if v.is_null_or_undefined() => None,
                Some(v) => match child_node_id(v, ctx) {
                    Some(ref_id) => Some(ref_id),
                    None => return Ok(JsValue::null()),
                },
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            if child_id.0 >= unsafe { (*doc).nodes.len() } {
                return Ok(JsValue::null());
            }
            let inserted = unsafe { (*doc).insert_before(id, child_id, ref_id) };
            if !inserted {
                return Ok(JsValue::null());
            }
            // Inserting a node before itself is a successful no-op
            // in `insert_before`; it must not mark the DOM dirty or
            // advance the DomEpoch (PR #8 review).
            if ref_id != Some(child_id) {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("insertBefore"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                // The DOM is marked dirty only when a connected node
                // was actually detached, so `tab_renderer` raises
                // `DomEpoch` for visible changes only — removing an
                // already-detached element (or the root) is a safe
                // no-op that leaves the epoch alone (Task 28).
                let connected = unsafe { (*doc).is_connected(id) };
                let detached = unsafe { (*doc).remove_node(id) };
                if connected && detached {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("remove"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.before(node)` (Task 38): inserts `node`
            // just before this element under its parent. A missing
            // or non-handle argument, no active document, or a
            // helper failure (detached target, self, cycle) is a
            // safe no-op returning `undefined` without panicking.
            // The DOM is marked dirty only when the move affects
            // the live tree (connected target or connected
            // incoming node), so detached-to-detached moves never
            // raise `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                // Dirty when either side affects the live tree:
                // moving a connected node into a detached subtree
                // still changes the live tree (PR #43 review).
                let affects_live =
                    unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).insert_before_sibling(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("before"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.after(node)` (Task 38): the exact same
            // pattern as `before`, inserting `node` just after
            // this element under its parent. Same no-op and
            // dirty rules; returns `undefined`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live =
                    unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).insert_after_sibling(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("after"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.prepend(node)` (Task 39): inserts `node`
            // as this element's first child. A missing or
            // non-handle argument, no active document, or a
            // helper failure (out-of-range parent, text parent,
            // cycle, or already-first no-op) is a safe no-op
            // returning `undefined` without panicking. The DOM
            // is marked dirty only when the move affects the
            // live tree (connected parent or connected incoming
            // node), so detached-to-detached moves never raise
            // `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live =
                    unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
                let inserted = unsafe { (*doc).prepend_child(id, child_id) };
                if affects_live && inserted {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("prepend"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceWith(node)` (Task 39): replaces
            // this element under its parent with `node`. A
            // missing or non-handle argument, no active
            // document, or a helper failure (detached target,
            // self, cycle) is a safe no-op returning
            // `undefined` without panicking. Connectivity is
            // captured BEFORE the replacement, because the
            // replaced element is detached afterwards and
            // checking then would always read false; the DOM
            // is marked dirty only when the move affects the
            // live tree (connected target or connected incoming
            // node).
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live =
                    unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
                let replaced = unsafe { (*doc).replace_with_node(id, child_id) };
                if affects_live && replaced {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("replaceWith"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.append(node)` (Task 40): inserts `node`
            // as this element's last child. A missing or
            // non-handle argument, no active document, or a
            // helper failure (out-of-range parent, text parent,
            // cycle, or already-last no-op) is a safe no-op
            // returning `undefined` without panicking. The DOM
            // is marked dirty only when the move affects the
            // live tree (connected parent or connected incoming
            // node), so detached-to-detached moves never raise
            // `DomEpoch`.
            let Some(child_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live =
                    unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
                let appended = unsafe { (*doc).append_child_node(id, child_id) };
                if affects_live && appended {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("append"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceChildren(node)` (Task 40):
            // replaces all of this element's children with
            // `node`, or empties the element when called with
            // no argument. A missing first argument (undefined)
            // means `None`; any other non-handle value (null,
            // a number, a string) is a safe no-op returning
            // `undefined` without mutating the DOM. No active
            // document, or a helper failure (out-of-range
            // parent, text parent, cycle, or no-op), is likewise
            // a safe no-op. The DOM is marked dirty only when
            // the change affects the live tree (connected parent
            // or connected incoming node), so clearing a
            // detached subtree never raises `DomEpoch`.
            let new_child = if args.get_or_undefined(0).is_undefined() {
                None
            } else {
                match child_node_id(args.get_or_undefined(0), ctx) {
                    Some(child_id) => Some(child_id),
                    None => return Ok(JsValue::undefined()),
                }
            };
            if let Some(doc) = bridge.active_doc() {
                let affects_live = unsafe { (*doc).is_connected(id) }
                    || new_child.is_some_and(|nc| unsafe { (*doc).is_connected(nc) });
                let mutated = unsafe { (*doc).replace_children(id, new_child) };
                if affects_live && mutated {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("replaceChildren"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.insertAdjacentElement(position, element)`
            // (Task 41): unifies the Tasks 38–40 insertion
            // helpers under the standard DOM API. A non-string,
            // missing, or empty position, a missing or non-handle
            // element, no active document, or a helper failure
            // (invalid position, detached target for
            // beforebegin/afterend, self, cycle) returns `null`
            // without mutating the DOM and without panicking. On
            // success the DOM is marked dirty only when a
            // connected element was actually changed, and the
            // handle for the inserted element is returned (the
            // first binding in the loop to return a handle on
            // success instead of `undefined`).
            let Some(pos) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            if pos.is_empty() {
                return Ok(JsValue::null());
            }
            let Some(child_id) = child_node_id(args.get_or_undefined(1), ctx) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let affects_live =
                unsafe { (*doc).is_connected(id) } || unsafe { (*doc).is_connected(child_id) };
            let inserted = unsafe { (*doc).insert_adjacent_element(id, &pos, child_id) };
            if !inserted {
                return Ok(JsValue::null());
            }
            if affects_live {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, child_id).into())
        }),
        js_string!("insertAdjacentElement"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _args, _ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.focus()` (Task 43): moves focus to this
            // element. No active document, or a helper failure
            // (out-of-range, detached, non-element, or an
            // already-focused no-op) is a safe no-op returning
            // `undefined` without panicking. The DOM is marked
            // dirty only when focus actually moved — and the
            // helper only moves focus to a connected element,
            // so a dirty mark always means a connected focus
            // change (which raises `DomEpoch`).
            if let Some(doc) = bridge.active_doc() {
                let moved = unsafe { (*doc).focus_element(id) };
                if moved {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("focus"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _args, _ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.blur()` (Task 43): removes focus from
            // this element. No active document, or a helper
            // failure (out-of-range or not-focused no-op) is a
            // safe no-op returning `undefined` without
            // panicking. The DOM is marked dirty only when a
            // connected element actually lost focus. Removal
            // already clears focus (bug #48), so blurring a
            // detached node is a no-op.
            if let Some(doc) = bridge.active_doc() {
                let blurred = unsafe { (*doc).blur_element(id) };
                if blurred && unsafe { (*doc).is_connected(id) } {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
        js_string!("blur"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).add_class(id, &class);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("addClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    (*doc).remove_class(id, &class);
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let class = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let now_present = match bridge.active_doc() {
                Some(doc) => {
                    let present = unsafe { (*doc).toggle_class(id, &class) };
                    bridge.mutated.set(true);
                    present
                }
                None => false,
            };
            Ok(JsValue::from(now_present))
        }),
        js_string!("toggleClass"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let event_type = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Validate first: an empty event type or a non-callable
            // second argument is a safe no-op — never a panic, and
            // nothing is registered. `JsValue::as_callable` is the
            // verified Boa 0.20 API (the Canvas sketch's
            // `arg.as_object().and_then(|o| o.as_callable()...)` does
            // not exist on `JsObject`).
            if event_type.is_empty() {
                return Ok(JsValue::undefined());
            }
            let Some(callback) = args.get(1).and_then(|value| value.as_callable()).cloned() else {
                return Ok(JsValue::undefined());
            };
            // Registry cap: past MAX_LISTENERS live registrations
            // the new one is dropped — the same safe no-op as a
            // non-callable callback above, never a panic. Checked
            // before consuming a registration ID.
            if bridge.listener_count.get() >= MAX_LISTENERS {
                return Ok(JsValue::undefined());
            }
            // Each registration gets a fresh, monotonically
            // increasing ID (Review 2/3 P2, PR #6): the ID — not
            // the callback — is what `invoke_listeners` checks
            // for liveness, so a callback removed and then
            // re-registered during a dispatch is a NEW
            // registration and is skipped in that dispatch.
            let registration_id = bridge.next_listener_id.get();
            bridge.next_listener_id.set(registration_id + 1);
            bridge
                .listeners
                .borrow_mut()
                .entry((id, event_type))
                .or_default()
                .push((registration_id, callback));
            bridge.listener_count.set(bridge.listener_count.get() + 1);
            Ok(JsValue::undefined())
        }),
        js_string!("addEventListener"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let event_type = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Validate first, mirroring `addEventListener`: an empty
            // event type or a non-callable second argument is a safe
            // no-op — never a panic, and nothing is removed.
            if event_type.is_empty() {
                return Ok(JsValue::undefined());
            }
            let Some(callback) = args.get(1).and_then(|value| value.as_callable()) else {
                return Ok(JsValue::undefined());
            };
            // Remove every matching `addEventListener`
            // registration for (node, event type) by JS
            // object identity: `JsObject::equals` is
            // GC-pointer identity (verified against the Boa
            // 0.20 source, `object/jsobject.rs`), so the same
            // function object registered earlier is found,
            // while a fresh `function(){}` — a different
            // object — is not. An unregistered callback
            // simply removes nothing.
            //
            // The event-handler IDL property registration
            // (`element.onclick = fn`) is exempt even when
            // it holds the same function: in DOM terms it is
            // a distinct listener whose removal is owned by
            // the property setter, so
            // `b.onclick = fn; b.addEventListener('click', fn);
            // b.removeEventListener('click', fn)` leaves the
            // property handler live and readable (Dot #240
            // R1 P2). Exemption is by registration ID, so
            // `listener_count` accounting stays exact.
            let property_registration = bridge
                .property_handlers
                .borrow()
                .get(&(id, event_type.clone()))
                .and_then(|slot| slot.registration_id);
            let mut listeners = bridge.listeners.borrow_mut();
            if let Some(list) = listeners.get_mut(&(id, event_type)) {
                let before = list.len();
                list.retain(|(registration_id, registered)| {
                    Some(*registration_id) == property_registration
                        || !JsObject::equals(registered, callback)
                });
                let removed = before - list.len();
                bridge
                    .listener_count
                    .set(bridge.listener_count.get().saturating_sub(removed));
            }
            Ok(JsValue::undefined())
        }),
        js_string!("removeEventListener"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.querySelector` (Task 25):
            // first matching descendant only — the element itself is
            // never matched. A non-string selector, no active
            // document, or a detached element is `null`, never a
            // panic.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::null());
            }
            match doc.query_selector_within(id, &selector) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("querySelector"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.querySelectorAll` (Task 25):
            // all matching descendants in document order, as a static
            // `JsArray` snapshot. A non-string selector, no active
            // document, or a detached element is an empty array.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.query_selector_all_within(id, &selector);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("querySelectorAll"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.getElementsByTagName`
            // (Task 36): all descendant elements matching the tag,
            // in document order — the element itself is never
            // included. A non-string, missing, or empty tag, no
            // active document, or a detached element is an empty
            // array. Read-only: never marks the DOM dirty.
            let Some(tag) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.get_elements_by_tag_name(id, &tag);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByTagName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // Subtree-scoped `element.getElementsByClassName`
            // (Task 36): all descendant elements whose `class`
            // attribute contains every whitespace-split token, in
            // document order — the element itself is never included.
            // A non-string, missing, or empty/whitespace-only
            // argument, no active document, or a detached element
            // is an empty array. Read-only: never marks the DOM
            // dirty.
            let Some(class_names) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let doc = unsafe { &*doc };
            if !doc.is_connected(id) {
                return Ok(JsValue::from(JsArray::new(ctx)));
            }
            let ids = doc.get_elements_by_class_name(id, &class_names);
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByClassName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.matches` (Task 26): whether this element
            // matches a simple selector. A non-string or missing
            // selector, no active document, or a detached element
            // is `false` — never a panic, and never `ToString`
            // coercion (`arg_string_strict`).
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(false));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.matches_selector(id, &selector)))
        }),
        js_string!("matches"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.closest` (Task 26): the nearest ancestor
            // (or the element itself) matching a simple selector,
            // as a fresh element handle — or `null` when nothing
            // matches. A non-string or missing selector, no active
            // document, or a detached element is `null`, never a
            // panic.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.closest(id, &selector) {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("closest"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.cloneNode(deep)` (Task 29): a detached copy
            // of this element. `deep` is optional and defaults to
            // false; when given it is evaluated with `to_boolean()`.
            // The DOM is NOT marked dirty — the clone is detached,
            // so the visible tree is unchanged and `tab_renderer`
            // must not raise `DomEpoch`. Listeners are not copied.
            // No active document or a failed clone is `null`, never
            // a panic.
            let deep = args.first().map(|v| v.to_boolean()).unwrap_or(false);
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            match unsafe { (*doc).clone_node(id, deep) } {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("cloneNode"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.replaceChild(newChild, oldChild)` (Task 29):
            // replaces `oldChild` under this element with `newChild`
            // at the same position and returns the replaced node
            // (per the DOM standard). Invalid handles, no active
            // document, or a `replace_child` failure (cycle, or
            // `oldChild` is not a child of this element) returns
            // `null` without mutating the DOM and without panicking.
            // On success the DOM is marked dirty, following the
            // `insertBefore` pattern, and the handle for `oldChild`
            // is returned.
            let Some(new_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let Some(old_id) = args.get(1).and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::null());
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            if new_id.0 >= unsafe { (*doc).nodes.len() }
                || old_id.0 >= unsafe { (*doc).nodes.len() }
            {
                return Ok(JsValue::null());
            }
            let replaced = unsafe { (*doc).replace_child(id, new_id, old_id) };
            if !replaced {
                return Ok(JsValue::null());
            }
            // Replacing a child with itself is a successful no-op
            // in `replace_child`; it must not mark the DOM dirty or
            // advance the DomEpoch (PR #8 review).
            if new_id != old_id {
                bridge.mutated.set(true);
            }
            Ok(build_element_object(ctx, bridge, old_id).into())
        }),
        js_string!("replaceChild"),
        2,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `element.contains(other)` (Task 31): whether `other`
            // is this element or a descendant of it. A missing,
            // null, undefined, or non-handle argument, or no active
            // document, is `false` — never a panic
            // (`child_node_id` returns `None` for all of those).
            // The `is_connected` gate lives in `doc.contains`, so
            // the Task 27 isolation contract holds: a detached
            // subtree never reports containment.
            let Some(other_id) = args.first().and_then(|v| child_node_id(v, ctx)) else {
                return Ok(JsValue::from(false));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(false));
            };
            let doc = unsafe { &*doc };
            Ok(JsValue::from(doc.contains(id, other_id)))
        }),
        js_string!("contains"),
        1,
    );
    // Live read-only traversal accessors (Task 27): the getters
    // above read the DOM at access time, so they track mutations.
    // `tagName` (Task 30), `firstElementChild` /
    // `lastElementChild` (Task 31), `childElementCount`
    // (Task 34), and `isConnected` / `nodeType` / `nodeName`
    // (Task 42) follow the same pattern, as do `firstChild` /
    // `lastChild` / `nextSibling` / `previousSibling` (Task 45)
    // — the text-node-inclusive versions of the Task 27/31
    // accessors.
    init.accessor(
        js_string!("parentElement"),
        Some(get_parent_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("children"),
        Some(get_children),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nextElementSibling"),
        Some(get_next_element_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("previousElementSibling"),
        Some(get_previous_element_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("tagName"),
        Some(get_tag_name),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("firstElementChild"),
        Some(get_first_element_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("lastElementChild"),
        Some(get_last_element_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only child/sibling accessors (Task 45):
    // `firstChild` / `lastChild` / `nextSibling` /
    // `previousSibling` read the RAW children list at access
    // time, so they return text nodes as well as elements —
    // unlike the Task 27/31 element-only accessors above.
    init.accessor(
        js_string!("firstChild"),
        Some(get_first_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("lastChild"),
        Some(get_last_child),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nextSibling"),
        Some(get_next_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("previousSibling"),
        Some(get_previous_sibling),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessors (Task 32): `id`,
    // `className`, and `textContent` are writable (no READONLY),
    // unlike the Task 27/30/31 read-only accessors above.
    init.accessor(
        js_string!("id"),
        Some(get_id),
        Some(set_id),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("className"),
        Some(get_class_name),
        Some(set_class_name),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("textContent"),
        Some(get_text_content),
        Some(set_text_content),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Event-handler IDL property + live style declaration
    // (2026-12-25 laptop test); see the builders above.
    init.accessor(
        js_string!("onclick"),
        Some(get_onclick),
        Some(set_onclick),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("style"),
        Some(get_style),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessors (Task 33): `value` and
    // `checked` are writable (no READONLY), like the Task 32
    // accessors above.
    init.accessor(
        js_string!("value"),
        Some(get_value),
        Some(set_value),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("checked"),
        Some(get_checked),
        Some(set_checked),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read/write property accessor (Task 47): `nodeValue`
    // is writable (no READONLY), like the Task 32/33 accessors
    // above. It reads and writes text-node values only;
    // elements and the document read as `null` and ignore
    // writes (the `dom_css` helper returns `false` for them).
    init.accessor(
        js_string!("nodeValue"),
        Some(get_node_value),
        Some(set_node_value),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("childElementCount"),
        Some(get_child_element_count),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only node identity accessors (Task 42):
    // `isConnected`, `nodeType`, and `nodeName` read the live
    // DOM at access time and never mark it dirty, like the
    // Task 27/30/31/34 read-only accessors above.
    init.accessor(
        js_string!("isConnected"),
        Some(get_is_connected),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nodeType"),
        Some(get_node_type),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("nodeName"),
        Some(get_node_name),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only `classList` accessor (Task 44): the getter
    // builds a fresh classList object per access; each of its
    // four methods reads the live arena at call time, so the
    // object behaves like the standard live `DOMTokenList`.
    init.accessor(
        js_string!("classList"),
        Some(get_class_list),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live read-only `dataset` accessor (Task 48): the getter
    // builds a fresh Proxy per access whose traps read/write
    // the live `data-*` attributes, so the object behaves like
    // the standard live `DOMStringMap`.
    init.accessor(
        js_string!("dataset"),
        Some(get_dataset),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.build()
}
