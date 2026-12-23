//! SPA session history (`window.history` / `window.location`,
//! ADR-0088/0091): `pushState` / `replaceState` / `state` /
//! `length`, async page-initiated `back()` / `forward()`
//! (direction-only queue; the shell policy-gates the target),
//! live `location` accessors, async `assign` / `href` (ADR-0094),
//! `window` popstate/hashchange listeners, and the
//! pending-request queue the host (`tab_renderer`) drains
//! and re-validates before committing an entry.
//!
//! Security core: a push/replace URL must resolve same-origin
//! with the current document URL, http/https only, no userinfo
//! — page JS can never mint a cross-origin history entry the
//! agent later traverses. The host repeats every check before
//! committing (defense in depth); this layer only reports.
//! State is a bounded JSON string (structured-clone subset:
//! JSON-serializable values only); it is never logged here and
//! never rides a snapshot or IPC message. There is no
//! `location.replace` / `reload`, bare assignment, or `history.go()`.
//! Assign/href share a first-wins slot with back/forward; only
//! the shell can authorize the page-authored destination.

use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    js_string, Context, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction,
};

use ipc_proto::messages::{valid_page_navigation_target, PageNavigationKind};

use crate::bridge::{DocBindingGuard, HostBridge};
use crate::element::arg_string;
use crate::{
    EventDispatchReport, HistoryPushRequest, JsRuntime, PageNavigationRequest, PendingPageRequest,
    MAX_HISTORY_REQUESTS, MAX_HISTORY_STATE_BYTES, MAX_HISTORY_URL_BYTES, MAX_LISTENERS,
};

/// DOMException-like throw: Boa has no `DOMException`, so the
/// name rides the message prefix (`SecurityError: ...`),
/// catchable like any page error.
fn security_error(message: &str) -> boa_engine::JsError {
    JsNativeError::error()
        .with_message(format!("SecurityError: {message}"))
        .into()
}

fn data_clone_error(message: &str) -> boa_engine::JsError {
    JsNativeError::error()
        .with_message(format!("DataCloneError: {message}"))
        .into()
}

/// The URL `location` / `history` currently name: the bridge
/// snapshot (updated synchronously by push/replace and by the
/// host on navigation/traversal), falling back to the active
/// document URL before the first host sync.
pub(crate) fn current_url(bridge: &HostBridge) -> Option<String> {
    if let Some(url) = bridge.history_url.borrow().clone() {
        return Some(url);
    }
    bridge.active_doc().map(|doc| unsafe { (*doc).url.clone() })
}

/// Validate a push/replace target against the current URL.
/// `raw` is the page-supplied third argument already coerced
/// (`None` = omitted/null/empty, meaning "keep current URL").
/// Returns the absolute URL to commit. Pure: no bridge state
/// changes on either outcome, so a throw leaves history,
/// location, and epoch untouched.
pub(crate) fn validate_history_url(
    current: &str,
    raw: Option<&str>,
) -> Result<String, boa_engine::JsError> {
    let base = url::Url::parse(current)
        .map_err(|_| security_error("current document has an opaque origin"))?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(security_error(
            "pushState/replaceState requires an http(s) document",
        ));
    }
    let joined = match raw {
        None => base.clone(),
        Some("") => base.clone(),
        Some(text) => base
            .join(text)
            .map_err(|_| security_error("history URL cannot be parsed"))?,
    };
    if !matches!(joined.scheme(), "http" | "https") {
        return Err(security_error("history URL must be http or https"));
    }
    if !joined.username().is_empty() || joined.password().is_some() {
        return Err(security_error("history URL must not carry userinfo"));
    }
    if joined.origin() != base.origin() {
        return Err(security_error(
            "history URL must be same-origin with the document",
        ));
    }
    let serialized = joined.to_string();
    if serialized.len() > MAX_HISTORY_URL_BYTES {
        return Err(security_error("history URL exceeds the length cap"));
    }
    Ok(serialized)
}

/// Recursive JSON-subset validation: functions, symbols,
/// bigints, undefined (nested), non-finite numbers, DOM
/// element handles, and cycles throw `DataCloneError` instead
/// of being silently dropped the way `JSON.stringify` would.
/// Depth/node caps bound hostile graphs; getters may run
/// during the walk (as they would for stringify), and the
/// serialized result is size-capped afterwards, so a getter
/// returning different values on the second read can only
/// change the stored JSON, never break the caps.
fn validate_json_value(
    value: &JsValue,
    ctx: &mut Context,
    depth: usize,
    nodes: &mut usize,
    stack: &mut Vec<JsObject>,
) -> JsResult<()> {
    *nodes += 1;
    if *nodes > 10_000 || depth > 64 {
        return Err(data_clone_error("history state graph is too large"));
    }
    match value {
        JsValue::Null | JsValue::Boolean(_) | JsValue::Integer(_) | JsValue::String(_) => Ok(()),
        JsValue::Rational(n) if n.is_finite() => Ok(()),
        JsValue::Object(obj) => {
            if obj.is_callable() {
                return Err(data_clone_error("history state must not contain functions"));
            }
            if obj.has_own_property(js_string!("__dom_node_id"), ctx)? {
                return Err(data_clone_error("history state must not contain DOM nodes"));
            }
            if stack.iter().any(|seen| JsObject::equals(seen, obj)) {
                return Err(data_clone_error("history state must not be circular"));
            }
            stack.push(obj.clone());
            let result = (|| {
                for key in obj.own_property_keys(ctx)? {
                    match key {
                        PropertyKey::String(_) | PropertyKey::Index(_) => {
                            let child = obj.get(key, ctx)?;
                            validate_json_value(&child, ctx, depth + 1, nodes, stack)?;
                        }
                        PropertyKey::Symbol(_) => {
                            return Err(data_clone_error(
                                "history state must not contain symbol keys",
                            ));
                        }
                    }
                }
                Ok(())
            })();
            stack.pop();
            result
        }
        _ => Err(data_clone_error("history state must be JSON-serializable")),
    }
}

/// Serialize the state argument to its stored JSON string
/// (`None` = `null`). Top-level `undefined`/missing reads as
/// `null` (documented subset); everything else must validate
/// and fit the byte cap. Uses the intrinsic `JSON.stringify`
/// captured before page script ran, so an overwritten global
/// cannot lie about the result.
fn serialize_state(
    bridge: &HostBridge,
    value: Option<&JsValue>,
    ctx: &mut Context,
) -> JsResult<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if matches!(value, JsValue::Undefined | JsValue::Null) {
        return Ok(None);
    }
    let mut nodes = 0usize;
    validate_json_value(value, ctx, 0, &mut nodes, &mut Vec::new())?;
    let stringify = bridge
        .json_stringify
        .borrow()
        .clone()
        .ok_or_else(|| data_clone_error("JSON.stringify unavailable"))?;
    let json = bridge.json_object.borrow().clone();
    let this = json.map(JsValue::from).unwrap_or_else(JsValue::undefined);
    let text = stringify.call(&this, std::slice::from_ref(value), ctx)?;
    let Some(text) = text.as_string().map(|s| s.to_std_string_lossy()) else {
        return Err(data_clone_error("history state must be JSON-serializable"));
    };
    if text.len() > MAX_HISTORY_STATE_BYTES {
        return Err(data_clone_error("history state exceeds the 64KiB cap"));
    }
    Ok(Some(text))
}

/// Parse stored state JSON back into a fresh JS value (a
/// clone: mutating the result never mutates the entry).
/// `None` reads as `null`, the initial entry's state.
pub(crate) fn parse_state(
    bridge: &HostBridge,
    state: Option<&str>,
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(text) = state else {
        return Ok(JsValue::null());
    };
    let parse = bridge
        .json_parse
        .borrow()
        .clone()
        .ok_or_else(|| data_clone_error("JSON.parse unavailable"))?;
    let json = bridge.json_object.borrow().clone();
    let this = json.map(JsValue::from).unwrap_or_else(JsValue::undefined);
    parse.call(&this, &[JsValue::from(JsString::from(text))], ctx)
}

/// Shared push/replace implementation. Validates state and
/// URL and both caps before any side effect; on success the
/// bridge snapshot (url/state/length/cursor) updates
/// synchronously — `location` and `history.state` read the
/// new values in the same script — and the request queues
/// for the host to re-validate and commit. The document is
/// marked mutated: the URL is observable identity, so the
/// host's DomEpoch advances on commit (ADR-0088).
fn history_mutate(
    bridge: &HostBridge,
    args: &[JsValue],
    ctx: &mut Context,
    replace: bool,
) -> JsResult<JsValue> {
    // During a history-event dispatch at most one
    // history mutation is honoured across the popstate
    // and hashchange handlers together (ADR-0088 loop
    // cap, shared in ADR-0091); a second throws instead
    // of chaining entries unboundedly.
    if let Some(budget) = bridge.history_event_budget.get() {
        if budget == 0 {
            return Err(security_error(
                "history mutation budget for this history-event dispatch is exhausted",
            ));
        }
    }
    if bridge.pending_history.borrow().len() >= MAX_HISTORY_REQUESTS {
        return Err(security_error(
            "too many history mutations before the host commits",
        ));
    }
    let current = current_url(bridge)
        .ok_or_else(|| security_error("no active document for history mutation"))?;
    // Third argument: omitted / null / undefined keeps the
    // current URL; anything else coerces via ToString
    // (WebIDL USVString), then must pass the origin gate.
    let raw = match args.get(2) {
        None | Some(JsValue::Null) | Some(JsValue::Undefined) => None,
        Some(_) => Some(arg_string(args, 2, ctx)?),
    };
    let url = validate_history_url(&current, raw.as_deref())?;
    let state = serialize_state(bridge, args.first(), ctx)?;
    // Recheck after callbacks (Dot #120 loop1 P2): the
    // URL ToString and state getters above can re-enter
    // pushState/replaceState (or the hash setter),
    // consuming the history-event budget and filling the
    // pending queue. The outer call must then throw —
    // never underflow the budget (checked_sub) or queue
    // past the cap.
    if bridge.pending_history.borrow().len() >= MAX_HISTORY_REQUESTS {
        return Err(security_error(
            "too many history mutations before the host commits",
        ));
    }
    if let Some(budget) = bridge.history_event_budget.get() {
        let remaining = budget.checked_sub(1).ok_or_else(|| {
            security_error("history mutation budget for this history-event dispatch is exhausted")
        })?;
        bridge.history_event_budget.set(Some(remaining));
    }
    // A re-entrant mutation may also have moved the
    // current URL; the target must still be same-origin
    // with where the document now sits.
    let now = current_url(bridge)
        .ok_or_else(|| security_error("no active document for history mutation"))?;
    validate_history_url(&now, Some(&url))?;
    queue_history_request(bridge, url, state, replace, false);
    Ok(JsValue::undefined())
}

/// Update the page-visible mirror and queue one request
/// for the host to re-validate and commit. Push (and
/// fragment) truncates any forward branch: the new
/// length is cursor + 2, capped at the host's entry cap
/// (oldest entries evict host-side). Replace keeps
/// length/cursor and swaps the current entry in place.
/// The document is marked mutated: the URL is observable
/// identity, so the host's DomEpoch advances on commit
/// (ADR-0088).
fn queue_history_request(
    bridge: &HostBridge,
    url: String,
    state: Option<String>,
    replace: bool,
    fragment: bool,
) {
    if !replace {
        let length = (bridge.history_cursor.get() + 2).min(crate::MAX_HISTORY_ENTRIES);
        bridge.history_length.set(length);
        bridge.history_cursor.set(length - 1);
    }
    *bridge.history_url.borrow_mut() = Some(url.clone());
    *bridge.history_state.borrow_mut() = state.clone();
    bridge
        .pending_history
        .borrow_mut()
        .push(HistoryPushRequest {
            url,
            state,
            replace,
            fragment,
        });
    bridge.mutated.set(true);
}

/// `location.hash = value` (ADR-0091): a different fragment queues a
/// fragment-only same-document entry (state preserved
/// host-side) and the host dispatches `hashchange`
/// after committing it; the same fragment value is a
/// no-op (no entry, no event, no budget consumed).
/// Everything else about the URL is untouchable here —
/// the target is recomputed from the live current URL
/// after the value's ToString coercion, because that
/// coercion can re-enter pushState / the hash setter
/// and move the document (the `history_mutate`
/// recheck pattern, Dot #120 loop1 P2). Caps are the
/// shared history caps; a refused set throws and queues
/// nothing. `about:blank` (opaque origin) throws, like
/// pushState.
fn set_location_hash(
    bridge: &HostBridge,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    // Fail fast on an opaque-origin document before any
    // page callback runs.
    let before = current_url(bridge)
        .ok_or_else(|| security_error("no active document for location.hash"))?;
    let parsed_before = url::Url::parse(&before)
        .map_err(|_| security_error("current document has an opaque origin"))?;
    if !matches!(parsed_before.scheme(), "http" | "https") {
        return Err(security_error("location.hash requires an http(s) document"));
    }
    // WebIDL USVString coercion; a getter/toString here
    // may re-enter history mutation.
    let raw = arg_string(args, 0, ctx)?;
    let value = raw.strip_prefix('#').unwrap_or(&raw);
    // Recompute against where the document sits NOW.
    let current = current_url(bridge)
        .ok_or_else(|| security_error("no active document for location.hash"))?;
    let mut target = url::Url::parse(&current)
        .map_err(|_| security_error("current document has an opaque origin"))?;
    if !matches!(target.scheme(), "http" | "https") {
        return Err(security_error("location.hash requires an http(s) document"));
    }
    let current_fragment = target.fragment().unwrap_or_default().to_owned();
    target.set_fragment(Some(value));
    // Compare serialized fragments (absent reads as empty, like the getter).
    // Do this before the caps so an equivalent set stays a no-op even after
    // a hashchange handler has spent the shared budget.
    if target.fragment().unwrap_or_default() == current_fragment {
        return Ok(JsValue::undefined());
    }
    let url = target.to_string();
    if url.len() > MAX_HISTORY_URL_BYTES {
        return Err(security_error("history URL exceeds the length cap"));
    }
    if bridge.pending_history.borrow().len() >= MAX_HISTORY_REQUESTS {
        return Err(security_error(
            "too many history mutations before the host commits",
        ));
    }
    if let Some(budget) = bridge.history_event_budget.get() {
        let remaining = budget.checked_sub(1).ok_or_else(|| {
            security_error("history mutation budget for this history-event dispatch is exhausted")
        })?;
        bridge.history_event_budget.set(Some(remaining));
    }
    // State rides along unchanged in the mirror; the
    // host preserves the entry's state + state_origin.
    let state = bridge.history_state.borrow().clone();
    queue_history_request(bridge, url, state, false, true);
    Ok(JsValue::undefined())
}

/// `history.back()` / `forward()` (ADR-0091): queue a
/// direction-only traversal request in the single
/// pending slot. No synchronous cursor, URL, or DOM
/// change — the host emits the request after the
/// current commit and the shell policy-gates the
/// peeked target (same-document only for page JS).
/// Repeats while one is pending are no-ops, so a page
/// cannot stack traversals inside one action.
fn queue_traversal(
    bridge: &HostBridge,
    direction: ipc_proto::messages::HistoryDirection,
) -> JsResult<JsValue> {
    queue_page_request(bridge, PendingPageRequest::Traversal(direction));
    Ok(JsValue::undefined())
}

fn queue_page_request(bridge: &HostBridge, request: PendingPageRequest) {
    let mut pending = bridge.pending_page_request.borrow_mut();
    if pending.is_none() {
        *pending = Some(request);
    }
}

fn queue_location_navigation(
    bridge: &HostBridge,
    kind: PageNavigationKind,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    fn http_base(bridge: &HostBridge) -> JsResult<url::Url> {
        current_url(bridge)
            .and_then(|url| url::Url::parse(&url).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| security_error("location navigation requires an http(s) document"))
    }
    if kind == PageNavigationKind::Assign && args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("location.assign requires a URL")
            .into());
    }
    http_base(bridge)?;
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let raw = value.to_string(ctx)?.to_std_string_lossy();
    // ToString may have moved the URL or won the pending slot itself.
    let target = http_base(bridge)?
        .join(&raw)
        .map_err(|_| JsNativeError::syntax().with_message("invalid location URL"))?;
    if !valid_page_navigation_target(&target) {
        return Err(security_error(
            "location target must be a bounded http(s) URL without userinfo",
        ));
    }
    queue_page_request(
        bridge,
        PendingPageRequest::Navigation(PageNavigationRequest {
            kind,
            url: target.into(),
        }),
    );
    Ok(JsValue::undefined())
}

fn getter(
    context: &mut Context,
    name: &str,
    f: impl Fn(&HostBridge, &mut Context) -> JsResult<JsValue> + Copy + 'static,
    bridge: *const HostBridge,
) -> boa_engine::object::builtins::JsFunction {
    FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, _, ctx| {
            // SAFETY: `bridge` outlives this closure; see
            // `build_document_object`.
            let bridge = unsafe { &*bridge };
            f(bridge, ctx)
        }),
    )
    .name(JsString::from(format!("get {name}")))
    .length(0)
    .constructor(false)
    .build()
}

/// `window.history`: push/replace, async page-initiated
/// `back`/`forward` (ADR-0091, direction-only queue —
/// the shell gates the target), plus live
/// `state`/`length` accessors. No `go()`: a page can
/// only ask for one step, never name a delta.
pub(crate) fn build_history_object(context: &mut Context, bridge: *const HostBridge) -> JsObject {
    let get_state = getter(
        context,
        "state",
        |bridge, ctx| {
            let state = bridge.history_state.borrow().clone();
            parse_state(bridge, state.as_deref(), ctx)
        },
        bridge,
    );
    let get_length = getter(
        context,
        "length",
        |bridge, _| Ok(JsValue::from(bridge.history_length.get() as u32)),
        bridge,
    );
    let mut init = ObjectInitializer::new(context);
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let bridge = unsafe { &*bridge };
            history_mutate(bridge, args, ctx, false)
        }),
        js_string!("pushState"),
        3,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let bridge = unsafe { &*bridge };
            history_mutate(bridge, args, ctx, true)
        }),
        js_string!("replaceState"),
        3,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            let bridge = unsafe { &*bridge };
            queue_traversal(bridge, ipc_proto::messages::HistoryDirection::Back)
        }),
        js_string!("back"),
        0,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            let bridge = unsafe { &*bridge };
            queue_traversal(bridge, ipc_proto::messages::HistoryDirection::Forward)
        }),
        js_string!("forward"),
        0,
    );
    init.accessor(
        js_string!("state"),
        Some(get_state),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("length"),
        Some(get_length),
        None,
        Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.build()
}

/// Live `window.location` accessors. Hash is same-document;
/// assign/href queue a request for the shell, never navigate inline.
pub(crate) fn build_location_object(context: &mut Context, bridge: *const HostBridge) -> JsObject {
    fn part(
        context: &mut Context,
        bridge: *const HostBridge,
        name: &'static str,
        extract: fn(&url::Url) -> String,
    ) -> boa_engine::object::builtins::JsFunction {
        getter(
            context,
            name,
            move |bridge, _| {
                let current = current_url(bridge).unwrap_or_else(|| "about:blank".to_string());
                let text = url::Url::parse(&current)
                    .map(|u| extract(&u))
                    .unwrap_or(current);
                Ok(JsValue::from(JsString::from(text)))
            },
            bridge,
        )
    }
    let href = part(context, bridge, "href", |u| u.to_string());
    let origin = part(context, bridge, "origin", |u| {
        u.origin().ascii_serialization()
    });
    let protocol = part(context, bridge, "protocol", |u| format!("{}:", u.scheme()));
    let host = part(context, bridge, "host", |u| {
        u.host_str()
            .map(|h| match u.port() {
                Some(port) => format!("{h}:{port}"),
                None => h.to_string(),
            })
            .unwrap_or_default()
    });
    let hostname = part(context, bridge, "hostname", |u| {
        u.host_str().unwrap_or_default().to_string()
    });
    let port = part(context, bridge, "port", |u| {
        u.port().map(|p| p.to_string()).unwrap_or_default()
    });
    let pathname = part(context, bridge, "pathname", |u| u.path().to_string());
    let search = part(context, bridge, "search", |u| {
        u.query().map(|q| format!("?{q}")).unwrap_or_default()
    });
    let hash = part(context, bridge, "hash", |u| match u.fragment() {
        // An empty fragment (`.../#`) reads as "" like a
        // browser, not "#".
        Some("") | None => String::new(),
        Some(fragment) => format!("#{fragment}"),
    });
    let set_hash = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let bridge = unsafe { &*bridge };
            set_location_hash(bridge, args, ctx)
        }),
    )
    .name(js_string!("set hash"))
    .length(1)
    .constructor(false)
    .build();
    let set_href = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let bridge = unsafe { &*bridge };
            queue_location_navigation(bridge, PageNavigationKind::Href, args, ctx)
        }),
    )
    .name(js_string!("set href"))
    .length(1)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.accessor(
        js_string!("href"),
        Some(href),
        Some(set_href),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, args, ctx| {
            let bridge = unsafe { &*bridge };
            queue_location_navigation(bridge, PageNavigationKind::Assign, args, ctx)
        }),
        js_string!("assign"),
        1,
    );
    for (name, get) in [
        ("origin", origin),
        ("protocol", protocol),
        ("host", host),
        ("hostname", hostname),
        ("port", port),
        ("pathname", pathname),
        ("search", search),
    ] {
        init.accessor(
            JsString::from(name),
            Some(get),
            None,
            Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
        );
    }
    init.accessor(
        js_string!("hash"),
        Some(hash),
        Some(set_hash),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.function(
        NativeFunction::from_copy_closure(move |_, _, _| {
            let bridge = unsafe { &*bridge };
            Ok(JsValue::from(JsString::from(
                current_url(bridge).unwrap_or_else(|| "about:blank".to_string()),
            )))
        }),
        js_string!("toString"),
        0,
    );
    init.build()
}

/// `window.addEventListener` / `removeEventListener` closure
/// factory, shared by the `window` object and the globals.
/// Registrations count against `MAX_LISTENERS` like element
/// listeners; only `popstate` and `hashchange` are ever
/// dispatched, other types register harmlessly and never
/// fire. Duplicate (type, callback) registrations are
/// ignored (PR #127).
fn window_listener_function(bridge: *const HostBridge, add: bool) -> NativeFunction {
    NativeFunction::from_copy_closure(move |_, args, ctx| {
        let event_type = arg_string(args, 0, ctx)?;
        let bridge = unsafe { &*bridge };
        if event_type.is_empty() {
            return Ok(JsValue::undefined());
        }
        let Some(callback) = args.get(1).and_then(|v| v.as_callable()).cloned() else {
            return Ok(JsValue::undefined());
        };
        if add {
            let mut listeners = bridge.window_listeners.borrow_mut();
            // This window bridge uses default capture only. As with removal,
            // match the callback by object identity, not its function name.
            if listeners.iter().any(|(_, kind, registered)| {
                kind == &event_type && JsObject::equals(registered, &callback)
            }) || bridge.listener_count.get() >= MAX_LISTENERS
            {
                return Ok(JsValue::undefined());
            }
            let registration_id = bridge.next_listener_id.get();
            bridge.next_listener_id.set(registration_id + 1);
            listeners.push((registration_id, event_type, callback));
            bridge.listener_count.set(bridge.listener_count.get() + 1);
        } else {
            let mut listeners = bridge.window_listeners.borrow_mut();
            let before = listeners.len();
            listeners.retain(|(_, kind, registered)| {
                !(kind == &event_type && JsObject::equals(registered, &callback))
            });
            let removed = before - listeners.len();
            bridge
                .listener_count
                .set(bridge.listener_count.get().saturating_sub(removed));
        }
        Ok(JsValue::undefined())
    })
}

pub(crate) fn build_window_add_event_listener(bridge: *const HostBridge) -> NativeFunction {
    window_listener_function(bridge, true)
}

pub(crate) fn build_window_remove_event_listener(bridge: *const HostBridge) -> NativeFunction {
    window_listener_function(bridge, false)
}

/// `window`: `document` / `history` / `location` handles,
/// popstate/hashchange listener registration, and the
/// `onpopstate` / `onhashchange` handler slots. A fresh
/// object per context; the nested handles are built once
/// here so `window.history === history` holds within a
/// document.
pub(crate) fn build_window_object(
    context: &mut Context,
    bridge: *const HostBridge,
    document: JsObject,
    history: JsObject,
    location: JsObject,
) -> JsObject {
    let get_onpopstate = getter(
        context,
        "onpopstate",
        |bridge, _| {
            Ok(bridge
                .window_onpopstate
                .borrow()
                .clone()
                .map(JsValue::from)
                .unwrap_or_else(JsValue::null))
        },
        bridge,
    );
    let set_onpopstate = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            let bridge = unsafe { &*bridge };
            let callback = args.first().and_then(|v| v.as_callable()).cloned();
            *bridge.window_onpopstate.borrow_mut() = callback;
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set onpopstate"))
    .length(1)
    .constructor(false)
    .build();
    let get_onhashchange = getter(
        context,
        "onhashchange",
        |bridge, _| {
            Ok(bridge
                .window_onhashchange
                .borrow()
                .clone()
                .map(JsValue::from)
                .unwrap_or_else(JsValue::null))
        },
        bridge,
    );
    let set_onhashchange = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(move |_, args, _| {
            let bridge = unsafe { &*bridge };
            let callback = args.first().and_then(|v| v.as_callable()).cloned();
            *bridge.window_onhashchange.borrow_mut() = callback;
            Ok(JsValue::undefined())
        }),
    )
    .name(js_string!("set onhashchange"))
    .length(1)
    .constructor(false)
    .build();
    let mut init = ObjectInitializer::new(context);
    init.property(
        js_string!("document"),
        JsValue::from(document),
        Attribute::all(),
    );
    init.property(
        js_string!("history"),
        JsValue::from(history),
        Attribute::all(),
    );
    init.property(
        js_string!("location"),
        JsValue::from(location),
        Attribute::all(),
    );
    init.function(
        build_window_add_event_listener(bridge),
        js_string!("addEventListener"),
        2,
    );
    init.function(
        build_window_remove_event_listener(bridge),
        js_string!("removeEventListener"),
        2,
    );
    init.accessor(
        js_string!("onpopstate"),
        Some(get_onpopstate),
        Some(set_onpopstate),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    init.accessor(
        js_string!("onhashchange"),
        Some(get_onhashchange),
        Some(set_onhashchange),
        Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
    );
    let window = init.build();
    // `window.window === window`, best-effort: a failed
    // self-reference set must not break context building.
    let _ = window.set(
        js_string!("window"),
        JsValue::from(window.clone()),
        false,
        context,
    );
    window
}

impl JsRuntime {
    /// Host sync of the authoritative history snapshot after
    /// navigation, traversal, or a refused commit: the JS
    /// `location` / `history.state` / `history.length` views
    /// are replaced wholesale, so a page-visible optimistic
    /// update the host refused never survives.
    pub fn set_history_snapshot(
        &mut self,
        url: &str,
        state: Option<&str>,
        length: usize,
        cursor: usize,
    ) {
        *self.bridge.history_url.borrow_mut() = Some(url.to_string());
        *self.bridge.history_state.borrow_mut() = state.map(str::to_string);
        self.bridge.history_length.set(length.max(1));
        self.bridge
            .history_cursor
            .set(cursor.min(length.saturating_sub(1)));
    }

    /// Drain queued push/replace requests for the host to
    /// re-validate and commit, in call order.
    pub fn take_history_requests(&mut self) -> Vec<HistoryPushRequest> {
        std::mem::take(&mut *self.bridge.pending_history.borrow_mut())
    }

    /// Drain the shared first-wins page request slot after commit.
    pub fn take_pending_page_request(&mut self) -> Option<PendingPageRequest> {
        self.bridge.pending_page_request.take()
    }

    pub(crate) fn report_pending_page_request(&self, report: &mut EventDispatchReport) {
        match self.bridge.pending_page_request.borrow().as_ref() {
            Some(PendingPageRequest::Traversal(direction)) => {
                report.requested_traversal = Some(*direction)
            }
            Some(PendingPageRequest::Navigation(request)) => {
                report.requested_page_navigation = Some(request.clone())
            }
            None => {}
        }
    }

    /// Dispatch `popstate` to window listeners after a
    /// same-document traversal commit, then `hashchange`
    /// when the traversal also changed the fragment
    /// (ADR-0091 ordering: popstate THEN hashchange,
    /// `hashchange` = `(old_url, new_url)`). The bridge
    /// snapshot must already name the landed entry (host
    /// syncs first), `event.state` is a fresh clone of
    /// the entry state, and at most one history mutation
    /// across BOTH handlers is honoured (shared budget).
    /// Listener errors are swallowed like element
    /// listeners. The report carries any history request
    /// or traversal direction the handlers queued.
    pub fn dispatch_popstate(
        &mut self,
        doc: &mut dom_css::Document,
        state: Option<&str>,
        hashchange: Option<(&str, &str)>,
    ) -> EventDispatchReport {
        let pending_before = self.bridge.pending_history.borrow().len();
        let mut report = EventDispatchReport::default();
        self.bridge.history_event_budget.set(Some(1));
        report.dom_mutated |=
            self.dispatch_window_event(doc, "popstate", WindowEvent::Popstate(state));
        if let Some((old_url, new_url)) = hashchange {
            report.dom_mutated |= self.dispatch_window_event(
                doc,
                "hashchange",
                WindowEvent::Hashchange(old_url, new_url),
            );
        }
        self.bridge.history_event_budget.set(None);
        report.requested_history_push =
            self.bridge.pending_history.borrow()[pending_before..].to_vec();
        self.report_pending_page_request(&mut report);
        report.default_prevented = self.bridge.default_prevented.get();
        report
    }

    /// Dispatch `hashchange` after a fragment-only entry
    /// commit (ADR-0091: `location.hash` setter or a
    /// fragment anchor click — never push/replaceState).
    /// The bridge snapshot must already name the new
    /// entry (host syncs first); `event.oldURL` /
    /// `event.newURL` are the exact pair. At most one
    /// history mutation inside the handlers is honoured
    /// (the host settle loop bounds chained hash sets).
    /// Listener errors are swallowed like element
    /// listeners.
    pub fn dispatch_hashchange(
        &mut self,
        doc: &mut dom_css::Document,
        old_url: &str,
        new_url: &str,
    ) -> EventDispatchReport {
        let pending_before = self.bridge.pending_history.borrow().len();
        let mut report = EventDispatchReport::default();
        self.bridge.history_event_budget.set(Some(1));
        report.dom_mutated |= self.dispatch_window_event(
            doc,
            "hashchange",
            WindowEvent::Hashchange(old_url, new_url),
        );
        self.bridge.history_event_budget.set(None);
        report.requested_history_push =
            self.bridge.pending_history.borrow()[pending_before..].to_vec();
        self.report_pending_page_request(&mut report);
        report.default_prevented = self.bridge.default_prevented.get();
        report
    }

    /// Run one window history event: the `on<event>`
    /// slot first, then `addEventListener` callbacks in
    /// registration order (deduplicated at registration,
    /// PR #127). A fresh event object per callback, so
    /// one handler mutating it cannot poison the next
    /// handler's view. Propagation flags reset per
    /// event: `stopImmediatePropagation()` in a popstate
    /// handler never suppresses the hashchange that
    /// follows it. Returns whether any handler mutated.
    fn dispatch_window_event(
        &mut self,
        doc: &mut dom_css::Document,
        kind: &str,
        event: WindowEvent<'_>,
    ) -> bool {
        self.bridge.default_prevented.set(false);
        self.bridge.propagation_stopped.set(false);
        self.bridge.immediate_propagation_stopped.set(false);
        let slot = match kind {
            "popstate" => self.bridge.window_onpopstate.borrow().clone(),
            _ => self.bridge.window_onhashchange.borrow().clone(),
        };
        let mut callbacks: Vec<JsObject> = Vec::new();
        if let Some(handler) = slot {
            callbacks.push(handler);
        }
        callbacks.extend(
            self.bridge
                .window_listeners
                .borrow()
                .iter()
                .filter(|(_, registered, _)| registered == kind)
                .map(|(_, _, callback)| callback.clone()),
        );
        let mut dom_mutated = false;
        for callback in callbacks {
            let _guard = DocBindingGuard::bind(&self.bridge, doc as *mut dom_css::Document);
            self.bridge.mutated.set(false);
            // Fresh state clone per callback, parsed
            // before the event object borrows the context.
            let state_value = match event {
                WindowEvent::Popstate(state) => {
                    parse_state(&self.bridge, state, &mut self.vm.context)
                        .unwrap_or_else(|_| JsValue::null())
                }
                WindowEvent::Hashchange(_, _) => JsValue::null(),
            };
            let mut init = ObjectInitializer::new(&mut self.vm.context);
            init.property(
                js_string!("type"),
                JsValue::from(JsString::from(kind)),
                Attribute::all(),
            );
            match event {
                WindowEvent::Popstate(_) => {
                    init.property(js_string!("state"), state_value, Attribute::all());
                }
                WindowEvent::Hashchange(old_url, new_url) => {
                    init.property(
                        js_string!("oldURL"),
                        JsValue::from(JsString::from(old_url)),
                        Attribute::all(),
                    );
                    init.property(
                        js_string!("newURL"),
                        JsValue::from(JsString::from(new_url)),
                        Attribute::all(),
                    );
                }
            }
            let event_object = init.build();
            if callback
                .call(
                    &JsValue::undefined(),
                    &[JsValue::from(event_object)],
                    &mut self.vm.context,
                )
                .is_ok()
            {
                dom_mutated |= self.bridge.mutated.get();
            }
            if self.bridge.immediate_propagation_stopped.get() {
                break;
            }
        }
        dom_mutated
    }
}

/// One window history event payload (ADR-0091).
enum WindowEvent<'a> {
    Popstate(Option<&'a str>),
    Hashchange(&'a str, &'a str),
}
