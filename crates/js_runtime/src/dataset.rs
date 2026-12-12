//! The `element.dataset` Proxy getter and its property-descriptor
//! helper. Split out of `lib.rs` / `build_element_object`
//! (PR #70); no behavior change.

use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{js_string, Context, JsNativeError, JsObject, JsString, JsValue, NativeFunction};
use dom_css::{Document, DomNodeId};

use crate::bridge::HostBridge;
use crate::element::arg_string_strict;

/// Builds the property descriptor object the `dataset`
/// `getOwnPropertyDescriptor` trap returns for a present
/// property (Task 48): a writable, enumerable, configurable
/// data descriptor, so `Object.keys` and spread see the
/// property exactly like a plain object's.
fn build_dataset_descriptor(context: &mut Context, value: JsValue) -> JsObject {
    let mut descriptor = ObjectInitializer::new(context);
    descriptor.property(js_string!("value"), value, Attribute::all());
    descriptor.property(
        js_string!("writable"),
        JsValue::from(true),
        Attribute::all(),
    );
    descriptor.property(
        js_string!("enumerable"),
        JsValue::from(true),
        Attribute::all(),
    );
    descriptor.property(
        js_string!("configurable"),
        JsValue::from(true),
        Attribute::all(),
    );
    descriptor.build()
}

/// Builds the `dataset` getter function for element `id`: each
/// access constructs a fresh Proxy (see the comment inside) whose
/// traps read/write the element's live `data-*` attributes.
pub(crate) fn build_dataset_getter(
    context: &mut Context,
    bridge: *const HostBridge,
    id: DomNodeId,
) -> JsFunction {
    // The `dataset` getter (Task 48) is built here with the
    // other live read-only accessors for the same reason: it
    // needs `context.realm()` before the `ObjectInitializer`
    // borrows `context` mutably. Each access builds a FRESH
    // proxy (no identity is promised across accesses, the
    // `classList` pattern), but every trap closes over the same
    // `(bridge, element id)` and reads/writes the live arena at
    // trap time, so the object is a live two-way view of the
    // element's `data-*` attributes (HTML `DOMStringMap`).
    // The proxy is constructed through the intrinsic `Proxy`
    // constructor captured on the bridge in `build_context`,
    // never through `globalThis.Proxy`, so page script cannot
    // break or hijack it. Symbol properties pass through to
    // the (empty) target object; string properties convert
    // camelCase <-> kebab-case in the `dom_css` helpers. An
    // invalid set name (containing `-` + lowercase) throws
    // `SyntaxError`; writes/deletes mark the DOM dirty only on
    // a real change to a connected element.
    FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see `build_document_object`.
            let bridge = unsafe { &*bridge };
            let target = ObjectInitializer::new(ctx).build();
            let mut handler = ObjectInitializer::new(ctx);
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `get` trap: `dataset.prop` reads the live
                    // `data-*` attribute, `undefined` when
                    // absent (or no active document). Symbols
                    // pass through to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => target.get(symbol, ctx),
                            None => Ok(JsValue::undefined()),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::undefined());
                    };
                    match bridge.active_doc() {
                        Some(doc) => match unsafe { (*doc).dataset_get(id, &prop) } {
                            Some(value) => Ok(JsValue::from(JsString::from(value))),
                            None => Ok(JsValue::undefined()),
                        },
                        None => Ok(JsValue::undefined()),
                    }
                }),
                js_string!("get"),
                3,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `set` trap: `dataset.prop = value` writes
                    // the converted attribute (`value` coerced
                    // with ToString, per spec). An invalid name
                    // throws `SyntaxError` even with no active
                    // document; the DOM is marked dirty only
                    // when the attribute actually changed on a
                    // connected element. Symbols pass through
                    // to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        let value = args.get(2).cloned().unwrap_or_else(JsValue::undefined);
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => {
                                target.set(symbol, value, false, ctx)?;
                                Ok(JsValue::from(true))
                            }
                            None => Ok(JsValue::from(true)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(true));
                    };
                    let value = args
                        .get(2)
                        .cloned()
                        .unwrap_or_else(JsValue::undefined)
                        .to_string(ctx)?
                        .to_std_string_lossy();
                    // Validate first so the SyntaxError fires
                    // even with no active document.
                    if !Document::dataset_name_valid(&prop) {
                        return Err(JsNativeError::syntax()
                            .with_message(
                                "dataset property name must not contain '-' followed by a lowercase letter",
                            )
                            .into());
                    }
                    if let Some(doc) = bridge.active_doc() {
                        // The name is valid, so `dataset_set`
                        // cannot fail here.
                        if let Ok(changed) =
                            unsafe { (*doc).dataset_set(id, &prop, &value) }
                        {
                            if changed && unsafe { (*doc).is_connected(id) } {
                                bridge.mutated.set(true);
                            }
                        }
                    }
                    Ok(JsValue::from(true))
                }),
                js_string!("set"),
                4,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `has` trap: `'prop' in dataset`. Symbols
                    // pass through to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => {
                                Ok(JsValue::from(target.has_property(symbol, ctx)?))
                            }
                            None => Ok(JsValue::from(false)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(false));
                    };
                    let found = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_has(id, &prop) },
                        None => false,
                    };
                    Ok(JsValue::from(found))
                }),
                js_string!("has"),
                2,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `deleteProperty` trap: `delete
                    // dataset.prop` removes the attribute and
                    // always reports success; dirty only when
                    // an attribute was actually removed from a
                    // connected element. Symbols pass through
                    // to the target.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        return match args.first().and_then(|v| v.as_object()) {
                            Some(target) => Ok(JsValue::from(
                                target.delete_property_or_throw(symbol, ctx)?,
                            )),
                            None => Ok(JsValue::from(true)),
                        };
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::from(true));
                    };
                    if let Some(doc) = bridge.active_doc() {
                        let removed = unsafe { (*doc).dataset_remove(id, &prop) };
                        if removed && unsafe { (*doc).is_connected(id) } {
                            bridge.mutated.set(true);
                        }
                    }
                    Ok(JsValue::from(true))
                }),
                js_string!("deleteProperty"),
                2,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `ownKeys` trap: `Object.keys(dataset)`
                    // lists the live data properties (sorted,
                    // the `attribute_names` determinism
                    // pattern), followed by the target's own
                    // symbol keys so symbol properties stored
                    // through this proxy appear in
                    // `Reflect.ownKeys` and spread exactly like
                    // a plain object's (PR #57 review P2).
                    // String keys on the target cannot exist:
                    // string writes always land in attributes.
                    let mut keys: Vec<JsValue> = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_entries(id) }
                            .into_iter()
                            .map(|(prop, _)| JsValue::from(JsString::from(prop)))
                            .collect(),
                        None => Vec::new(),
                    };
                    if let Some(target) = args.first().and_then(|v| v.as_object()) {
                        for key in target.own_property_keys(ctx)? {
                            if let PropertyKey::Symbol(symbol) = key {
                                keys.push(JsValue::from(symbol));
                            }
                        }
                    }
                    Ok(JsValue::from(JsArray::from_iter(keys, ctx)))
                }),
                js_string!("ownKeys"),
                1,
            );
            handler.function(
                NativeFunction::from_copy_closure(move |_, args, ctx| {
                    // `getOwnPropertyDescriptor` trap: a present
                    // data property reports a writable,
                    // enumerable, configurable descriptor (so
                    // `Object.keys` / spread see it); absent
                    // properties read `undefined`. Symbols pass
                    // through to the target: a symbol stored
                    // there reports its descriptor, an absent
                    // one reads `undefined`.
                    if let Some(symbol) = args.get(1).and_then(|v| v.as_symbol()) {
                        let Some(target) = args.first().and_then(|v| v.as_object()) else {
                            return Ok(JsValue::undefined());
                        };
                        if !target.has_own_property(symbol.clone(), ctx)? {
                            return Ok(JsValue::undefined());
                        }
                        let value = target.get(symbol, ctx)?;
                        return Ok(build_dataset_descriptor(ctx, value).into());
                    }
                    let Some(prop) = arg_string_strict(args, 1) else {
                        return Ok(JsValue::undefined());
                    };
                    let value = match bridge.active_doc() {
                        Some(doc) => unsafe { (*doc).dataset_get(id, &prop) },
                        None => None,
                    };
                    match value {
                        Some(value) => Ok(build_dataset_descriptor(
                            ctx,
                            JsValue::from(JsString::from(value)),
                        )
                        .into()),
                        None => Ok(JsValue::undefined()),
                    }
                }),
                js_string!("getOwnPropertyDescriptor"),
                2,
            );
            let handler = handler.build();
            // Construct through the captured intrinsic; the
            // plain-object fallback only fires if the capture
            // somehow failed on a fresh context.
            let proxy_ctor = bridge.proxy_ctor.borrow().clone();
            match proxy_ctor {
                Some(ctor) => {
                    let proxy = ctor.construct(
                        &[target.into(), handler.into()],
                        None,
                        ctx,
                    )?;
                    Ok(proxy.into())
                }
                None => Ok(target.into()),
            }
        }),
    )
    .name(js_string!("get dataset"))
    .length(0)
    .constructor(false)
    .build()
}
