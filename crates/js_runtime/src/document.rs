//! The `document` host object (`build_document_object`): live
//! accessors and query/mutation entry points backed by the
//! bridge's active document. Split out of `lib.rs` (PR #70); no
//! behavior change.

use boa_engine::object::builtins::JsArray;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{js_string, Context, JsObject, JsString, JsValue, NativeFunction};

use crate::bridge::HostBridge;
use crate::element::{arg_string, arg_string_strict, build_element_object, build_js_array};
use crate::history::{build_location_object, current_url};

/// Minimal `document` host object backed by the bridge's active
/// document: `getElementById`, `createElement`, `createTextNode`
/// (Task 46), `querySelector`,
/// `querySelectorAll` (Task 25), `getElementsByTagName` /
/// `getElementsByClassName` (Task 36), `setTitle` / `getTitle`,
/// plus the live read-only `documentElement` / `body` accessors
/// (Task 34), the live read-only `head` accessor and the live
/// read/write `title` accessor (Task 35), plus the live
/// read-only `activeElement` accessor (Task 43).
///
/// The closures capture only the bridge pointer (a `Copy` capture).
/// The bridge is owned by `JsRuntime` and outlives the `Context` that
/// holds these closures (field drop order in `JsRuntime`), and every
/// closure checks the active-document pointer for null before
/// dereferencing it, so a host call outside an `eval_script` is a
/// harmless no-op instead of a dangling-pointer dereference.
pub(crate) fn build_document_object(context: &mut Context, bridge: *const HostBridge) -> JsObject {
    // The `documentElement` / `body` getters (Task 34) are
    // built before the `ObjectInitializer` borrows `context`
    // mutably: they need `context.realm()` to build a
    // `JsFunction` from their native closure (same constraint
    // as the Task 22 `defaultPrevented` getter in
    // `build_event_object`). Each reads the live DOM at access
    // time and returns the element handle, or `null` with no
    // active document / when not found — never a panic.
    let get_document_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.document_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get documentElement"))
    .length(0)
    .constructor(false)
    .build();
    let get_body = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.body_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get body"))
    .length(0)
    .constructor(false)
    .build();
    let get_head = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.head_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get head"))
    .length(0)
    .constructor(false)
    .build();
    let get_title = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let title = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).document_title() },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(title)))
        }),
    )
    .name(js_string!("get title"))
    .length(0)
    .constructor(false)
    .build();
    let set_title = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // A non-string argument is a safe no-op (Task 33
            // `arg_string_strict` pattern): no coercion, no panic,
            // and the DOM is not marked dirty.
            let Some(val) = arg_string_strict(args, 0) else {
                return Ok(JsValue::undefined());
            };
            if let Some(doc) = bridge.active_doc() {
                let changed = unsafe { (*doc).set_document_title(val) };
                if changed {
                    bridge.mutated.set(true);
                }
            }
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set title"))
    .length(1)
    .constructor(false)
    .build();
    // The `activeElement` getter (Task 43): reads the live DOM
    // at access time, so it tracks focus moves and falls back
    // to <body> when nothing is focused (via
    // `doc.active_element()`); `null` with no active document
    // or when there is no active element at all — never a
    // panic, and never marks the DOM dirty (read-only).
    let get_active_element = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let doc = unsafe { &*doc };
            match doc.active_element() {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
    )
    .name(js_string!("get activeElement"))
    .length(0)
    .constructor(false)
    .build();
    // `document.location` (ADR-0088): the same read-only
    // location snapshot as `window.location`, built fresh
    // per access against the live bridge URL. `document.URL`
    // is its href string.
    let get_location = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            let bridge = unsafe { &*bridge };
            Ok(JsValue::from(build_location_object(ctx, bridge)))
        }),
    )
    .name(js_string!("get location"))
    .length(0)
    .constructor(false)
    .build();
    let get_url = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, _| {
            let bridge = unsafe { &*bridge };
            Ok(JsValue::from(JsString::from(
                current_url(bridge).unwrap_or_else(|| "about:blank".to_string()),
            )))
        }),
    )
    .name(js_string!("get URL"))
    .length(0)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let id = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node = unsafe { (*doc).get_element_by_id(&id) };
            match node {
                None => Ok(JsValue::null()),
                Some(node_id) => Ok(build_element_object(ctx, bridge, node_id).into()),
            }
        }),
        js_string!("getElementById"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let tag = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node_id = unsafe { (*doc).create_detached_element(&tag) };
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, node_id).into())
        }),
        js_string!("createElement"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // `document.createTextNode` (Task 46): a non-string
            // or missing argument is a safe no-op returning
            // `null` without creating a node — never `ToString`
            // coercion (`arg_string_strict`). An empty string is
            // a valid argument and creates an empty text node.
            let Some(text) = arg_string_strict(args, 0) else {
                return Ok(JsValue::null());
            };
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node_id = unsafe { (*doc).create_text_node(&text) };
            // Same dirty rule as `document.createElement`
            // (Task 17), verified in code: `bridge.mutated` is
            // marked unconditionally, even though the new node
            // is detached.
            bridge.mutated.set(true);
            Ok(build_element_object(ctx, bridge, node_id).into())
        }),
        js_string!("createTextNode"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let selector = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::null());
            };
            let node = unsafe { (*doc).query_selector(&selector) };
            match node {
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
            // A non-string (or missing) selector is an empty array,
            // not a coercion or an error (Task 25); the same holds
            // when there is no active document.
            let Some(selector) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).query_selector_all(&selector) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("querySelectorAll"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `document.getElementsByTagName` (Task 36): all
            // descendant elements matching the tag, in document
            // order, as a static `JsArray` snapshot. A non-string,
            // missing, or empty tag, or no active document, is an
            // empty array — never a panic, and never `ToString`
            // coercion (`arg_string_strict`). Read-only: never
            // marks the DOM dirty.
            let Some(tag) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).get_elements_by_tag_name((*doc).root, &tag) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByTagName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            // `document.getElementsByClassName` (Task 36): all
            // descendant elements whose `class` attribute contains
            // every whitespace-split token, in document order, as a
            // static `JsArray` snapshot. A non-string, missing, or
            // empty/whitespace-only argument, or no active document,
            // is an empty array — never a panic, and never `ToString`
            // coercion (`arg_string_strict`). Read-only: never
            // marks the DOM dirty.
            let Some(class_names) = arg_string_strict(args, 0) else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let Some(doc) = bridge.active_doc() else {
                return Ok(JsValue::from(JsArray::new(ctx)));
            };
            let ids = unsafe { (*doc).get_elements_by_class_name((*doc).root, &class_names) };
            Ok(build_js_array(ctx, bridge, &ids))
        }),
        js_string!("getElementsByClassName"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let title = arg_string(args, 0, ctx)?;
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            if let Some(doc) = bridge.active_doc() {
                unsafe {
                    // Route through `set_document_title` so the
                    // <title> element and the cached field stay in
                    // sync (PR #33 review P2); fall back to the
                    // field alone when there is no head/document
                    // element to attach a title to.
                    if !(*doc).set_document_title(title.clone()) {
                        (*doc).title = title;
                    }
                }
                bridge.mutated.set(true);
            }
            Ok(JsValue::undefined())
        }),
        js_string!("setTitle"),
        1,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let title = match bridge.active_doc() {
                Some(doc) => unsafe { (*doc).title.clone() },
                None => String::new(),
            };
            Ok(JsValue::from(JsString::from(title)))
        }),
        js_string!("getTitle"),
        0,
    );
    // Live read-only document root accessors (Task 34): the
    // getters above read the DOM at access time, so they track
    // navigation and mutations.
    init.accessor(
        js_string!("documentElement"),
        Some(get_document_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("body"),
        Some(get_body),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live document metadata accessors (Task 35): `head` is
    // read-only like `documentElement` / `body`; `title` is
    // read/write (Task 32 pattern) and only marks the DOM dirty
    // when `set_document_title` reports a real change.
    init.accessor(
        js_string!("head"),
        Some(get_head),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("title"),
        Some(get_title),
        Some(set_title),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    // Live focus accessor (Task 43): `activeElement` reads the
    // DOM at access time, so it tracks focus moves, blur, and
    // removal of the focused element (falling back to <body>).
    init.accessor(
        js_string!("location"),
        Some(get_location),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("URL"),
        Some(get_url),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("activeElement"),
        Some(get_active_element),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.build()
}
