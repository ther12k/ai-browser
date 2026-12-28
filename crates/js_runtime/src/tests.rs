use super::*;
use dom_css::Document;

fn doc_with(html: &str) -> Document {
    Document::parse_simple_html("https://example.test/", html)
}

#[test]
fn eval_script_mutates_dom_via_get_element_by_id() {
    let mut doc = doc_with("<html><body><div id=\"status\">Unpaid</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "document.getElementById(\"status\").setText(\"Paid\");",
        )
        .expect("script should run");
    assert!(mutated, "setText must report dom_mutated");
    let status = doc.get_element_by_id("status").expect("status node exists");
    assert_eq!(doc.inner_text(status), "Paid");
}

#[test]
fn onclick_handler_mutates_dom() {
    let mut doc = doc_with(
        "<html><body><div id=\"msg\">Waiting</div>\
         <button id=\"pay\" onclick=\"document.getElementById('msg').setText('Done')\">Pay</button>\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("pay")
        .and_then(|id| doc.get(id).agent_id)
        .expect("pay button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert!(report.dom_mutated, "onclick must set report.dom_mutated");
    let msg = doc.get_element_by_id("msg").expect("msg node exists");
    assert_eq!(doc.inner_text(msg), "Done");
}

/// Regression for the 2026-12-25 laptop real-display test:
/// the page registered its handler as
/// `element.onclick = function () {…}` and mutated
/// `document.body.style.background`. Neither the IDL
/// property nor `element.style` existed, so a real click
/// dispatched to no handler and the page never changed.
#[test]
fn onclick_property_assignment_dispatches_and_style_background_writes() {
    let mut doc = doc_with(
        "<html><head><title>AB laptop proof</title></head>\
         <body style=\"background:#123456;color:#ffffff;font-size:44px\">\
         A Browser laptop real display proof<br>\
         <button id=\"b\" style=\"font-size:40px\">CLICK ME</button>\
         <script>document.getElementById('b').onclick=function(){\
         document.body.style.background='#0a0';this.textContent='CLICKED';}</script>\
         </body></html>",
    );
    let scripts = std::mem::take(&mut doc.scripts);
    assert_eq!(scripts.len(), 1, "page must carry one inline script");
    let mut js = JsRuntime::new(100_000);
    for script in &scripts {
        js.eval_script(&mut doc, script)
            .expect("onclick assignment script must execute");
    }
    // The getter returns the registered handler, not null.
    js.eval_script(
        &mut doc,
        "if (typeof document.getElementById('b').onclick !== 'function') \
         { throw new Error('onclick getter must return the handler'); }",
    )
    .expect("onclick getter check must run");

    let target = doc
        .get_element_by_id("b")
        .and_then(|id| doc.get(id).agent_id)
        .expect("button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert!(report.dom_mutated, "property handler must mutate the DOM");
    let button = doc.get_element_by_id("b").expect("button node exists");
    assert_eq!(doc.inner_text(button), "CLICKED");
    let body = doc
        .nodes
        .iter()
        .find(|n| matches!(&n.kind, dom_css::NodeKind::Element { tag, .. } if tag == "body"))
        .map(|n| n.id)
        .expect("body node exists");
    let style = doc.get_attribute(body, "style").unwrap_or_default();
    assert!(
        style.contains("background-color: #0a0"),
        "style.background write must land as background-color, got {style:?}"
    );
    assert!(
        style.contains("color: #ffffff") && style.contains("font-size: 44px"),
        "other declarations must survive the write, got {style:?}"
    );
}

#[test]
fn onclick_property_replaces_and_null_clears() {
    let mut doc =
        doc_with("<html><body><p id=\"out\">0</p><button id=\"b\">Go</button></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let n = 0; const b = document.getElementById('b'); \
         b.onclick = function () { n += 1; document.getElementById('out').setText('first ' + n); }; \
         b.onclick = function () { n += 10; document.getElementById('out').setText('second ' + n); };",
    )
    .expect("reassignment script must execute");
    let target = doc
        .get_element_by_id("b")
        .and_then(|id| doc.get(id).agent_id)
        .expect("button has an agent id");
    let out = doc.get_element_by_id("out").expect("out node exists");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(
        doc.inner_text(out),
        "second 10",
        "only the replacement property handler may run"
    );
    // Clearing with null (and with a non-callable) removes
    // the handler; the getter reads back null.
    js.eval_script(
        &mut doc,
        "const b2 = document.getElementById('b'); b2.onclick = null; \
         if (b2.onclick !== null) { throw new Error('cleared onclick must read null'); } \
         b2.onclick = function () { document.getElementById('out').setText('third'); }; \
         b2.onclick = 'not callable'; \
         if (b2.onclick !== null) { throw new Error('non-callable onclick must read null'); }",
    )
    .expect("clearing script must execute");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(
        doc.inner_text(out),
        "second 10",
        "cleared property handler must not run"
    );
}

#[test]
fn style_declaration_invalid_value_keeps_old_and_empty_removes() {
    let mut doc = doc_with(
        "<html><body><div id=\"d\" style=\"color: #111111; font-size: 20px\">x</div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const s = document.getElementById('d').style; \
         if (s.color !== '#111111') { throw new Error('color getter: ' + s.color); } \
         s.color = 'not-a-colour'; \
         if (s.color !== '#111111') { throw new Error('invalid colour must keep old: ' + s.color); } \
         s.backgroundColor = '#00aa00'; \
         if (s.background !== '#00aa00') { throw new Error('background getter: ' + s.background); } \
         s.color = ''; \
         if (s.color !== '') { throw new Error('empty colour must remove: ' + s.color); } \
         if (!s.cssText.includes('font-size: 20px')) { throw new Error('cssText: ' + s.cssText); }",
    )
    .expect("style declaration script must execute");
    let div = doc.get_element_by_id("d").expect("div node exists");
    let style = doc.get_attribute(div, "style").unwrap_or_default();
    assert!(
        style.contains("background-color: #00aa00")
            && !style.starts_with("color:")
            && !style.contains("; color:"),
        "style attribute must reflect writes/removal, got {style:?}"
    );
}

/// Dot #240 R1 P2: `removeEventListener` must not erase
/// the IDL `onclick` registration when both hold the same
/// function — they are distinct listeners, and only the
/// property setter owns the property handler's removal.
#[test]
fn remove_event_listener_keeps_onclick_property_handler() {
    let mut doc =
        doc_with("<html><body><p id=\"out\">0</p><button id=\"b\">Go</button></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let n = 0; const b = document.getElementById('b'); \
         const fn = function () { n += 1; document.getElementById('out').setText('' + n); }; \
         b.onclick = fn; \
         b.addEventListener('click', fn); \
         b.removeEventListener('click', fn); \
         if (b.onclick !== fn) { throw new Error('onclick getter must keep fn'); }",
    )
    .expect("registration script must execute");
    let target = doc
        .get_element_by_id("b")
        .and_then(|id| doc.get(id).agent_id)
        .expect("button has an agent id");
    let out = doc.get_element_by_id("out").expect("out node exists");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(
        doc.inner_text(out),
        "1",
        "only the property handler may run after removeEventListener"
    );
    // Reverse order: addEventListener first, property
    // second, same function — removal still scopes to the
    // addEventListener registration only.
    js.eval_script(
        &mut doc,
        "const b2 = document.getElementById('b'); \
         b2.onclick = null; \
         b2.addEventListener('click', fn); \
         b2.onclick = fn; \
         b2.removeEventListener('click', fn); \
         if (b2.onclick !== fn) { throw new Error('onclick getter must keep fn (reverse)'); }",
    )
    .expect("reverse-order script must execute");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(
        doc.inner_text(out),
        "2",
        "property handler must survive removeEventListener in either order"
    );
    // Clearing the property then removes the last
    // registration: no handler runs, and reassigning still
    // works (listener_count accounting did not leak).
    js.eval_script(
        &mut doc,
        "const b3 = document.getElementById('b'); b3.onclick = null; \
         if (b3.onclick !== null) { throw new Error('cleared onclick must read null'); }",
    )
    .expect("clearing script must execute");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(doc.inner_text(out), "2", "no handler may run after clear");
}

/// Dot #240 R1 P2: an authored solid-colour `background`
/// shorthand must read/set/clear through both
/// `style.background` and `style.backgroundColor`
/// consistently, preserving unrelated declarations.
#[test]
fn style_background_shorthand_canonicalizes_both_aliases() {
    let mut doc = doc_with(
        "<html><body style=\"background:#123456;color:#ffffff;font-size:44px\">x</body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const s = document.body.style; \
         if (s.background !== '#123456') { throw new Error('background read: ' + s.background); } \
         if (s.backgroundColor !== '#123456') { throw new Error('backgroundColor read: ' + s.backgroundColor); } \
         s.backgroundColor = '#00aa00'; \
         if (s.background !== '#00aa00') { throw new Error('background after set: ' + s.background); } \
         s.background = ''; \
         if (s.background !== '' || s.backgroundColor !== '') \
           { throw new Error('clear via background must remove both: ' + s.cssText); } \
         if (s.color !== '#ffffff') { throw new Error('unrelated color preserved: ' + s.cssText); } \
         s.background = '#0a0'; \
         if (s.backgroundColor !== '#0a0') { throw new Error('set via background: ' + s.cssText); } \
         s.backgroundColor = ''; \
         if (s.background !== '' || s.cssText.includes('background')) \
           { throw new Error('shorthand must not resurface after clear: ' + s.cssText); } \
         if (!s.cssText.includes('font-size: 44px')) { throw new Error('font-size preserved: ' + s.cssText); }",
    )
    .expect("shorthand canonicalization script must execute");
    let body = doc
        .nodes
        .iter()
        .find(|n| matches!(&n.kind, dom_css::NodeKind::Element { tag, .. } if tag == "body"))
        .map(|n| n.id)
        .expect("body node exists");
    let style = doc.get_attribute(body, "style").unwrap_or_default();
    assert!(
        !style.contains("background") && style.contains("color: #ffffff"),
        "style attribute must end cleared with unrelated declarations, got {style:?}"
    );
}

/// Neon #242 P2-1/2/3: inline attribute and IDL property
/// are ONE handler slot — last write wins, reassignment
/// preserves position among addEventListener listeners,
/// clearing does not resurrect the attribute, and
/// returning false cancels the default action.
#[test]
fn onclick_inline_and_idl_share_one_slot_with_order_and_return_false() {
    let mut doc = doc_with(
        "<html><body><p id=\"out\">-</p>\
         <a id=\"lnk\" href=\"/next\" onclick=\"log('inline'); return false;\">go</a>\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let order = []; function log(x) { order.push(x); \
           document.getElementById('out').setText(order.join(',')); } \
         const a = document.getElementById('lnk'); \
         if (typeof a.onclick !== 'function') { throw new Error('inline must read as function'); } \
         a.addEventListener('click', function () { log('listener'); });",
    )
    .expect("setup script must run");
    let target = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("link has an agent id");
    // Inline slot predates the listener: inline first, and
    // its `return false` cancels navigation.
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert_eq!(
        report.requested_navigation, None,
        "return false must cancel"
    );
    let out = doc.get_element_by_id("out").expect("out exists");
    assert_eq!(doc.inner_text(out), "inline,listener");
    // IDL assignment replaces the SAME slot in place (still
    // before the listener), inline no longer runs.
    js.eval_script(
        &mut doc,
        "order = []; document.getElementById('lnk').onclick = \
           function () { log('idl'); return false; };",
    )
    .expect("idl assign must run");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert_eq!(report.requested_navigation, None);
    assert_eq!(doc.inner_text(out), "idl,listener");
    // Reassignment preserves position; a listener added
    // after the slot stays after the new handler.
    js.eval_script(
        &mut doc,
        "order = []; const a2 = document.getElementById('lnk'); \
         a2.addEventListener('click', function () { log('late'); }); \
         a2.onclick = function () { log('idl2'); };",
    )
    .expect("reassign must run");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/next"),
        "no return false: default navigation proceeds"
    );
    assert_eq!(doc.inner_text(out), "idl2,listener,late");
    // setAttribute replaces the slot again; onclick = null
    // clears it and the unchanged attribute must not
    // resurrect a handler.
    js.eval_script(
        &mut doc,
        "order = []; const a3 = document.getElementById('lnk'); \
         a3.setAttribute('onclick', \"log('attr2')\");",
    )
    .expect("setAttribute must run");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert_eq!(doc.inner_text(out), "attr2,listener,late");
    js.eval_script(
        &mut doc,
        "order = []; const a4 = document.getElementById('lnk'); \
         a4.onclick = null; \
         if (a4.onclick !== null) { throw new Error('cleared slot must read null'); }",
    )
    .expect("clear must run");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch should succeed");
    assert_eq!(doc.inner_text(out), "listener,late");
}

/// Neon #242 P2-4/5: `background: <colour> !important`
/// canonicalizes with priority preserved, and a data-URI
/// declaration does not corrupt its neighbours.
#[test]
fn style_background_important_and_data_uri_declarations_survive() {
    let mut doc = doc_with(
        "<html><body style=\"background:#123456 !important;\
         background-image:url(data:image/png;base64,iVBORw0KGgo=);color:#ffffff\">x</body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const s = document.body.style; \
         if (s.background !== '#123456 !important') \
           { throw new Error('important shorthand read: ' + s.cssText); } \
         if (!s.cssText.includes('data:image/png;base64,iVBORw0KGgo=')) \
           { throw new Error('data URI corrupted: ' + s.cssText); } \
         if (s.color !== '#ffffff') { throw new Error('decl after data URI: ' + s.cssText); } \
         s.background = ''; \
         if (s.background !== '' || s.cssText.includes('#123456')) \
           { throw new Error('important shorthand must clear: ' + s.cssText); } \
         if (!s.cssText.includes('data:image/png;base64,iVBORw0KGgo=')) \
           { throw new Error('data URI lost on clear: ' + s.cssText); }",
    )
    .expect("important/data-uri script must execute");
}

/// Dot #242 R3 P2: self-clearing handler returning false
/// still cancels; explicit setAttribute of identical text
/// reactivates after IDL clear; a dynamically added
/// handler appends after earlier listeners; comments in
/// style declarations survive unrelated setters.
#[test]
fn onclick_self_clear_return_false_and_explicit_attr_write() {
    let mut doc = doc_with(
        "<html><body style=\"color:red /* ; note */;background-color:blue\">\
         <p id=\"out\">-</p><a id=\"lnk\" href=\"/next\">go</a></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let order = []; function log(x) { order.push(x); \
           document.getElementById('out').setText(order.join(',')); } \
         const a = document.getElementById('lnk'); \
         a.addEventListener('click', function () { log('listener'); }); \
         a.setAttribute('onclick', \"log('dyn')\"); \
         document.body.style.backgroundColor = 'green'; \
         if (document.body.style.color !== 'red') \
           { throw new Error('color decl: ' + document.body.style.cssText); } \
         if (!document.body.style.cssText.includes('background-color: green')) \
           { throw new Error('bg decl: ' + document.body.style.cssText); }",
    )
    .expect("setup must run");
    let target = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("link agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch");
    let out = doc.get_element_by_id("out").expect("out");
    assert_eq!(doc.inner_text(out), "listener,dyn");
    // IDL clear, then setAttribute with IDENTICAL text
    // reactivates the handler.
    js.eval_script(
        &mut doc,
        "order = []; const a2 = document.getElementById('lnk');          a2.onclick = null; a2.setAttribute('onclick', \"log('dyn')\");",
    )
    .expect("reactivate must run");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch");
    assert_eq!(doc.inner_text(out), "listener,dyn");
    // Self-clearing handler returning false still cancels.
    js.eval_script(
        &mut doc,
        "order = []; const a3 = document.getElementById('lnk');          a3.onclick = function () { log('self'); a3.onclick = null; return false; };",
    )
    .expect("self-clear setup must run");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch");
    assert_eq!(report.requested_navigation, None);
    assert_eq!(doc.inner_text(out), "listener,self");
}

/// Dot #242 R4: earlier listener reassigning onclick
/// runs the NEW handler in this dispatch; setAttribute
/// replacing an unmaterialized parse-time handler keeps
/// front position; prefix-comment declarations read/set/
/// clear through CSSOM.
#[test]
fn onclick_live_callback_and_comment_prefix_declaration() {
    let mut doc = doc_with(
        "<html><body style=\"/* note */ background: #123456; color: blue\">\
         <p id=\"out\">-</p>\
         <a id=\"lnk\" href=\"/next\" onclick=\"log('old')\">go</a></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let order = []; function log(x) { order.push(x);            document.getElementById('out').setText(order.join(',')); }          const s = document.body.style;          if (s.background !== '#123456') { throw new Error('prefix comment read: ' + s.cssText); }          s.background = '';          if (s.background !== '' || s.cssText.includes('#123456'))            { throw new Error('prefix comment clear resurrects: ' + s.cssText); }          const a = document.getElementById('lnk');          a.addEventListener('click', function () { log('listener'); });          a.setAttribute('onclick', \"log('attr')\");",
    )
    .expect("setup must run");
    let target = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("link agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch");
    let out = doc.get_element_by_id("out").expect("out");
    assert_eq!(doc.inner_text(out), "attr,listener");
    // Earlier listener reassigns the slot: new handler runs.
    js.eval_script(
        &mut doc,
        "order = []; const a2 = document.getElementById('lnk');          a2.onclick = function () { log('old2'); };          a2.addEventListener('click', function () {}, true);",
    )
    .expect("setup2 must run");
    // Register the reassigner BEFORE the slot by clearing
    // and re-adding: listener, reassigner, then slot.
    js.eval_script(
        &mut doc,
        "const a3 = document.getElementById('lnk'); a3.onclick = null;          a3.addEventListener('click', function () {            a3.onclick = function () { log('new'); return false; }; });          a3.onclick = function () { log('old3'); };",
    )
    .expect("setup3 must run");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch");
    assert_eq!(doc.inner_text(out), "listener,new");
    assert_eq!(report.requested_navigation, None);
}

/// Dot #242 R5: `/* … */` inside an unquoted URL token is
/// path text, not a comment; an unrelated setter must
/// reserialize it byte-identical.
#[test]
fn style_unquoted_url_comment_like_path_survives_unrelated_setter() {
    let mut doc = doc_with(
        "<html><body style=\"background-image:url(/assets/a/*b*/c.png);color:red\">x</body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const s = document.body.style; s.color = 'blue';          if (!s.cssText.includes('url(/assets/a/*b*/c.png)'))            { throw new Error('url mutated: ' + s.cssText); }          if (s.color !== 'blue') { throw new Error('color: ' + s.cssText); }",
    )
    .expect("url preservation script must execute");
}

/// Dot #242 R6: comments inside calc()/var() are trivia
/// (parens/semicolons inside them are not syntax), and
/// multibyte text before a function paren must not panic
/// CSSOM read/unrelated setter.
#[test]
fn style_nested_function_comment_and_unicode_value_survive() {
    let mut doc = doc_with(
        "<html><body style=\"width:calc(100% /* ) ; ( */ - 10px);\
         --label:caf\u{e9}(x);color:red\">x</body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const s = document.body.style; s.color = 'blue';          if (s.color !== 'blue') { throw new Error('color: ' + s.cssText); }          if (!s.cssText.includes('calc(100%'))            { throw new Error('calc lost: ' + s.cssText); }          if (!s.cssText.includes('- 10px)'))            { throw new Error('calc tail lost: ' + s.cssText); }",
    )
    .expect("nested comment script must execute");
}

#[test]
fn script_with_less_than_operator_executes() {
    let mut doc = doc_with(
        "<html><body><p id=\"status\">Pending</p>\
         <script>for (let i = 0; i < 3; i++) {} document.getElementById(\"status\").setText(\"Ready\");</script>\
         </body></html>",
    );
    assert_eq!(
        doc.scripts.len(),
        1,
        "script containing `i < 3` must parse intact, got {:?}",
        doc.scripts
    );
    assert!(
        doc.scripts[0].contains("i < 3"),
        "script body must keep the `<` operator, got {:?}",
        doc.scripts[0]
    );
    let scripts = std::mem::take(&mut doc.scripts);
    let mut js = JsRuntime::new(100_000);
    let mut mutated = false;
    for script in &scripts {
        mutated |= js
            .eval_script(&mut doc, script)
            .expect("script with `<` operator must execute");
    }
    assert!(mutated, "setText must report dom_mutated");
    let status = doc.get_element_by_id("status").expect("status node exists");
    assert_eq!(doc.inner_text(status), "Ready");
}

#[test]
fn infinite_loop_aborts_with_fuel_exhausted() {
    let mut doc = doc_with("<html><body></body></html>");
    let mut js = JsRuntime::new(100_000);
    let err = js
        .eval_script(&mut doc, "while (true) {}")
        .expect_err("infinite loop must abort cleanly");
    assert!(
        matches!(err, JsError::FuelExhausted(_)),
        "expected FuelExhausted, got {err:?}"
    );
}

#[test]
fn script_state_persists_into_onclick_handler() {
    let mut doc = doc_with(
        "<html><body><p id=\"out\">Count: 0</p>\
         <button id=\"btn\" onclick=\"inc()\">Inc</button>\
         <script>let count = 0; function inc() { count += 1; document.getElementById('out').setText('Count: ' + count); }</script>\
         </body></html>",
    );
    let scripts = std::mem::take(&mut doc.scripts);
    assert_eq!(scripts.len(), 1, "page must carry one inline script");
    let mut js = JsRuntime::new(100_000);
    for script in &scripts {
        js.eval_script(&mut doc, script)
            .expect("inline script must execute");
    }
    let target = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    let out = doc.get_element_by_id("out").expect("out node exists");
    for expected in ["Count: 1", "Count: 2"] {
        js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
            .expect("click dispatch must succeed");
        assert_eq!(
            doc.inner_text(out),
            expected,
            "onclick handler must see the persistent `count` binding"
        );
    }
}

#[test]
fn reset_for_navigation_clears_previous_js_globals() {
    let mut doc1 = doc_with("<html><body><p id=\"out\">?</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(&mut doc1, "var leaked = 'secret';")
        .expect("first document script must execute");
    js.reset_for_navigation();
    let mut doc2 = doc_with("<html><body><p id=\"out\">?</p></body></html>");
    js.eval_script(
        &mut doc2,
        "document.getElementById('out').setText(typeof leaked);",
    )
    .expect("second document script must execute");
    let out = doc2.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc2.inner_text(out),
        "undefined",
        "`leaked` must not survive reset_for_navigation"
    );
}

#[test]
fn runtime_recovers_after_fuel_exhausted() {
    let mut doc = doc_with("<html><body><p id=\"status\">Pending</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    let err = js
        .eval_script(&mut doc, "while (true) {}")
        .expect_err("infinite loop must abort cleanly");
    assert!(
        matches!(err, JsError::FuelExhausted(_)),
        "expected FuelExhausted, got {err:?}"
    );
    let mutated = js
        .eval_script(
            &mut doc,
            "document.getElementById(\"status\").setText(\"Recovered\");",
        )
        .expect("runtime must stay usable after a fuel abort");
    assert!(mutated, "setText must report dom_mutated");
    let status = doc.get_element_by_id("status").expect("status node exists");
    assert_eq!(doc.inner_text(status), "Recovered");
}

#[test]
fn submit_collects_named_inputs_into_get_query() {
    let mut doc = doc_with(
        "<html><body>\
         <form id=\"f\" action=\"/results\" onsubmit=\"document.getElementById('flag').setText('submitted')\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         <textarea name=\"note\">hi</textarea>\
         </form><p id=\"flag\">no</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/results?q=rust&note=hi"),
        "GET submission must append named fields in document order"
    );
    let flag = doc.get_element_by_id("flag").expect("flag node exists");
    assert_eq!(
        doc.inner_text(flag),
        "submitted",
        "onsubmit handler must run and mutate the DOM"
    );
}

#[test]
fn submit_get_uses_derived_select_values() {
    // Dot #105 P2: selected / first-enabled derived
    // values submit, not empty or stale stored values.
    let mut doc = doc_with(
        "<html><body><form action=\"/go\">\
         <select id=\"a\" name=\"a\"><option value=\"s\">S</option>\
         <option value=\"m\" selected>M</option></select>\
         <select name=\"b\"><option value=\"x\" disabled>X</option>\
         <option value=\"y\">Y</option></select>\
         <input id=\"q\" name=\"q\" value=\"1\"></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/go?a=m&b=y&q=1")
    );

    // Dot #105 loop2 P3 coverage: disabled optgroup
    // selected is ignored, option text is the value
    // when no value attribute, disabled/unnamed/no-
    // enabled-option selects contribute nothing, and
    // an enabled empty-value option submits name=.
    let mut doc = doc_with(
        "<html><body><form action=\"/go\">\
         <select name=\"c\"><optgroup disabled><option value=\"g\" selected>G</option></optgroup>\
         <option value=\"h\">H</option></select>\
         <select name=\"d\"><option>Plain Text</option></select>\
         <select name=\"e\" disabled><option value=\"z\">Z</option></select>\
         <select><option value=\"u\">U</option></select>\
         <select name=\"f\"><option value=\"x\" disabled>X</option></select>\
         <select name=\"g\"><option value=\"\">None</option></select>\
         <input id=\"q\" name=\"q\" value=\"1\"></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/go?c=h&d=Plain+Text&g=&q=1")
    );
}

#[test]
fn submit_serializes_nested_fields_in_document_order() {
    // Bug #52: form serialization must be depth-first
    // document order. A nested earlier field with the same
    // name must precede a later direct field.
    let mut doc = doc_with(
        "<html><body>\
         <form action=\"/results\">\
         <div><span><input id=\"first\" name=\"tag\" value=\"nested-first\"></span></div>\
         <input name=\"tag\" value=\"direct-second\">\
         </form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("first")
        .and_then(|id| doc.get(id).agent_id)
        .expect("first input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/results?tag=nested-first&tag=direct-second"),
        "nested earlier field must serialize before the later direct field"
    );
}

#[test]
fn submit_puts_query_before_url_fragment() {
    // Bug #55: GET fields belong in the query, not inside
    // the fragment. Existing query params are kept and the
    // fragment stays last.
    for (action, expected) in [
        ("/results#summary", "/results?q=rust#summary"),
        (
            "/results?lang=en#summary",
            "/results?lang=en&q=rust#summary",
        ),
        ("/results?lang=en", "/results?lang=en&q=rust"),
        ("/results?#summary", "/results?q=rust#summary"),
        ("/forms/inbox&", "/forms/inbox&?q=rust"),
        ("/results?text=Really?", "/results?text=Really?&q=rust"),
    ] {
        let mut doc = doc_with(&format!(
            "<html><body><form action=\"{action}\">\
             <input id=\"q\" name=\"q\" value=\"rust\">\
             </form></body></html>"
        ));
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(
            report.requested_navigation.as_deref(),
            Some(expected),
            "action {action} must submit fields in the query before any fragment"
        );
    }
}

#[test]
fn submit_excludes_password_inputs_from_query() {
    let mut doc = doc_with(
        "<html><body>\
         <form action=\"/results\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         <input name=\"pw\" type=\"password\" value=\"hunter2\">\
         <input value=\"novalue\">\
         </form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/results?q=rust"),
        "password values must never land in the GET query string, and unnamed inputs are skipped"
    );
}

#[test]
fn submit_post_form_reports_post_not_navigation() {
    // ADR-0085 (supersedes Review 1/3 on PR #4): a POST
    // form submits as a real POST — reported as a form
    // post with the encoded body, never as a GET
    // navigation whose URL would leak field values
    // into history. The onsubmit handler still runs.
    let mut doc = doc_with(
        "<html><body>\
         <form id=\"f\" action=\"/results\" method=\"post\" onsubmit=\"document.getElementById('flag').setText('submitted')\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         </form><p id=\"flag\">no</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "POST form must not navigate as GET; its values must not appear in a URL"
    );
    let post = report
        .requested_form_post
        .expect("POST submission reported");
    assert_eq!(post.destination, "/results");
    assert_eq!(post.body.as_deref(), Some("q=rust"));
    let flag = doc.get_element_by_id("flag").expect("flag node exists");
    assert_eq!(
        doc.inner_text(flag),
        "submitted",
        "onsubmit handler must still run before the POST submission"
    );
}

#[test]
fn submit_post_method_is_case_insensitive() {
    // HTML enumerated attributes are ASCII case-insensitive:
    // method="POST" is a POST form too (ADR-0085).
    let mut doc = doc_with(
        "<html><body>\
         <form action=\"/results\" method=\"POST\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         </form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "method=\"POST\" must not submit as GET either"
    );
    assert_eq!(
        report
            .requested_form_post
            .expect("POST submission reported")
            .body
            .as_deref(),
        Some("q=rust")
    );
}

#[test]
fn submit_invalid_method_defaults_to_get() {
    // Per HTML, an absent or invalid method value submits as
    // GET. method="dialog" is the exception (ADR-0085):
    // it closes a dialog, never navigates, so it submits
    // nothing here.
    let mut doc = doc_with(
        "<html><body>\
         <form action=\"/results\" method=\"carrier-pigeon\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         </form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/results?q=rust"),
        "an invalid method value must fall back to GET submission"
    );
    let mut doc = doc_with(
        "<html><body>\
         <form action=\"/results\" method=\"dialog\">\
         <input id=\"q\" name=\"q\" value=\"rust\">\
         </form></body></html>",
    );
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(report.requested_navigation, None, "dialog never navigates");
    assert_eq!(report.requested_form_post, None, "dialog never posts");
}

#[test]
fn submit_unsupported_enctype_and_submitter_override_refused() {
    // ADR-0085 fail-safe: multipart POST and a
    // submitter carrying formaction/formmethod/
    // formenctype overrides report no submission at
    // all — never a wrong-format send, never the
    // form's own action/method/enctype substituted
    // for the override (Dot #114 loop1 P2: a
    // formenctype="multipart/form-data" submitter on
    // a default-enctype POST form must not send the
    // urlencoded body).
    for html in [
        "<html><body><form action=\"/results\" method=\"post\" enctype=\"multipart/form-data\">\
         <input id=\"q\" name=\"q\" value=\"rust\"></form></body></html>",
        "<html><body><form action=\"/results\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"rust\" formaction=\"/elsewhere\"></form></body></html>",
        "<html><body><form action=\"/results\">\
         <input id=\"q\" name=\"q\" value=\"rust\" formmethod=\"post\"></form></body></html>",
        "<html><body><form action=\"/results\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"rust\" formenctype=\"multipart/form-data\"></form></body></html>",
        "<html><body><form action=\"/results\" method=\"post\">\
         <button id=\"q\" type=\"submit\" formenctype=\"text/plain\">Go</button></form></body></html>",
    ] {
        let mut doc = doc_with(html);
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(report.requested_navigation, None, "{html}");
        assert_eq!(report.requested_form_post, None, "{html}");
    }
}

#[test]
fn submit_dispatch_serializes_only_activated_submitter() {
    // Dot #114 loop1 P2 (GitHub): dispatch carries
    // exactly the activated submitter — <button>
    // and <input type=submit> forms alike.
    for (html, target_id, expected) in [
        (
            "<html><body><form action=\"/save\" method=\"post\">\
             <input name=\"q\" value=\"1\">\
             <button type=\"submit\" name=\"intent\" value=\"draft\">Save draft</button>\
             <button id=\"go\" type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
             </form></body></html>",
            "go",
            "q=1&intent=publish",
        ),
        (
            "<html><body><form action=\"/save\" method=\"post\">\
             <input name=\"q\" value=\"1\">\
             <input id=\"go\" type=\"submit\" name=\"intent\" value=\"draft\">\
             <input type=\"submit\" name=\"intent\" value=\"publish\">\
             </form></body></html>",
            "go",
            "q=1&intent=draft",
        ),
    ] {
        let mut doc = doc_with(html);
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id(target_id)
            .and_then(|id| doc.get(id).agent_id)
            .expect("submitter has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        let post = report.requested_form_post.expect("POST reported");
        assert_eq!(post.body.as_deref(), Some(expected), "{html}");
    }
}

#[test]
fn submit_implicit_disabled_default_button_submits_nothing() {
    // Dot #114 loop2 P2: Enter (implicit Submit
    // from the text field) with a disabled default
    // button submits NOTHING — no intent-less POST,
    // no fall-through to the later enabled button,
    // GET likewise. No default button at all still
    // submits, and explicit activation of the later
    // enabled button still sends its intent.
    for html in [
        "<html><body><form action=\"/save\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"1\">\
         <button type=\"submit\" name=\"intent\" value=\"draft\" disabled>Save draft</button>\
         <button type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
         </form></body></html>",
        "<html><body><form action=\"/save\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"1\">\
         <input type=\"submit\" name=\"intent\" value=\"draft\" disabled>\
         <input type=\"submit\" name=\"intent\" value=\"publish\">\
         </form></body></html>",
        "<html><body><form action=\"/search\" method=\"get\">\
         <input id=\"q\" name=\"q\" value=\"1\">\
         <button type=\"submit\" name=\"intent\" value=\"draft\" disabled>Save draft</button>\
         <button type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
         </form></body></html>",
    ] {
        let mut doc = doc_with(html);
        let mut js = JsRuntime::new(100_000);
        let target = doc
            .get_element_by_id("q")
            .and_then(|id| doc.get(id).agent_id)
            .expect("q input has an agent id");
        let report = js
            .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
            .expect("submit dispatch must succeed");
        assert_eq!(report.requested_navigation, None, "{html}");
        assert_eq!(report.requested_form_post, None, "{html}");
    }
    // No submit control: implicit submission still
    // proceeds with no submitter entry.
    let mut doc = doc_with(
        "<html><body><form action=\"/save\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"1\"></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report
            .requested_form_post
            .expect("POST reported")
            .body
            .as_deref(),
        Some("q=1")
    );
    // Explicit activation of the later enabled
    // button still sends exactly its intent.
    let mut doc = doc_with(
        "<html><body><form action=\"/save\" method=\"post\">\
         <input name=\"q\" value=\"1\">\
         <button type=\"submit\" name=\"intent\" value=\"draft\" disabled>Save draft</button>\
         <button id=\"go\" type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
         </form></body></html>",
    );
    let target = doc
        .get_element_by_id("go")
        .and_then(|id| doc.get(id).agent_id)
        .expect("publish button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report
            .requested_form_post
            .expect("POST reported")
            .body
            .as_deref(),
        Some("q=1&intent=publish")
    );
}

#[test]
fn js_create_element_append_child_and_remove_mutates_dom() {
    let mut doc = doc_with("<html><body><div id=\"container\"></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "let p = document.createElement('p'); \
             p.setAttribute('id', 'dyn'); p.setText('Hello'); \
             document.getElementById('container').appendChild(p);",
        )
        .expect("createElement/appendChild script must run");
    assert!(mutated, "createElement/appendChild must report dom_mutated");
    let dyn_id = doc.get_element_by_id("dyn").expect("dyn node exists");
    let container = doc
        .get_element_by_id("container")
        .expect("container node exists");
    assert!(
        doc.get(container).children.contains(&dyn_id),
        "appended <p> must be a child of #container"
    );
    assert_eq!(doc.inner_text(dyn_id), "Hello");
    // Verify through the JS-side getter, not just the Rust view.
    js.eval_script(
        &mut doc,
        "if (document.getElementById('dyn').getText() !== 'Hello') \
         { throw new Error('dyn text mismatch'); }",
    )
    .expect("getElementById('dyn').getText() must be 'Hello'");

    js.eval_script(&mut doc, "document.getElementById('dyn').remove();")
        .expect("remove() script must run");
    assert!(
        !doc.get(container).children.contains(&dyn_id),
        "removed <p> must leave #container's children"
    );
    assert_eq!(doc.get(dyn_id).parent, None, "removed <p> must be detached");
}

#[test]
fn js_append_child_ignores_invalid_argument_without_panicking() {
    let mut doc =
        doc_with("<html><body><div id=\"container\"><p id=\"kid\">Kid</p></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let result = js.eval_script(
        &mut doc,
        "let c = document.getElementById('container'); \
         c.appendChild(null); c.appendChild({}); c.appendChild(42); c.appendChild('x');",
    );
    assert!(
        result.is_ok(),
        "appendChild with invalid arguments must complete without error, got {result:?}"
    );
    let container = doc
        .get_element_by_id("container")
        .expect("container node exists");
    let kid = doc.get_element_by_id("kid").expect("kid node exists");
    assert_eq!(
        doc.get(container).children,
        vec![kid],
        "invalid appendChild calls must not corrupt #container's children"
    );
}

#[test]
fn js_query_selector_and_class_toggling_update_dom() {
    let mut doc = doc_with("<html><body><div id=\"box\" class=\"card\">Hi</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // querySelector by class, id, and tag must all resolve the same
    // element; class helpers must update the class attribute.
    let mutated = js
        .eval_script(
            &mut doc,
            "let el = document.querySelector('.card'); \
             if (el === null) { throw new Error('.card must resolve'); } \
             if (document.querySelector('#box') === null) { throw new Error('#box must resolve'); } \
             if (document.querySelector('div') === null) { throw new Error('div must resolve'); } \
             if (document.querySelector('DIV') === null) { throw new Error('DIV must resolve case-insensitively'); } \
             el.addClass('active'); \
             el.toggleClass('hidden'); \
             el.removeClass('active');",
        )
        .expect("querySelector/class script must run");
    assert!(mutated, "class toggling must report dom_mutated");
    let box_id = doc.get_element_by_id("box").expect("box node exists");
    assert_eq!(
        doc.get_attribute(box_id, "class").as_deref(),
        Some("card hidden"),
        "class attribute must be 'card hidden' after add/toggle/remove, got {:?}",
        doc.get_attribute(box_id, "class")
    );
    // toggleClass returns a boolean: removing 'hidden' returns
    // false, adding it back returns true.
    js.eval_script(
        &mut doc,
        // NOTE: `el` is still bound from the previous eval in this
        // persistent context — redeclaring `let el` here would be a
        // SyntaxError (lexical redeclaration), so reuse it.
        "if (el.toggleClass('hidden') !== false) { throw new Error('toggling off must return false'); } \
         if (el.toggleClass('hidden') !== true) { throw new Error('toggling on must return true'); }",
    )
    .expect("toggleClass return values must be booleans");
    assert_eq!(
        doc.get_attribute(box_id, "class").as_deref(),
        Some("card hidden"),
        "class attribute must be back to 'card hidden' after two toggles"
    );
}

#[test]
fn js_query_selector_returns_null_for_missing_or_detached() {
    let mut doc = doc_with("<html><body><p id=\"target\">T</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    let result = js.eval_script(
        &mut doc,
        "document.getElementById('target').remove(); \
         if (document.getElementById('target') !== null) { throw new Error('getElementById must be null after remove'); } \
         if (document.querySelector('#target') !== null) { throw new Error('querySelector must be null after remove'); } \
         if (document.querySelector('.missing') !== null) { throw new Error('missing class must be null'); } \
         if (document.querySelector('#nope') !== null) { throw new Error('missing id must be null'); } \
         if (document.querySelector('') !== null) { throw new Error('empty selector must be null'); }",
    );
    assert!(
        result.is_ok(),
        "null checks must complete without error, got {result:?}"
    );
    assert_eq!(
        doc.get_element_by_id("target"),
        None,
        "removed #target must be invisible to the Rust-side lookup too"
    );
}

#[test]
fn add_event_listener_click_and_input_fire_multiple_callbacks() {
    let mut doc = doc_with(
        "<html><body><button id=\"btn\">Go</button>\
         <input id=\"field\" value=\"\">\
         <p id=\"log\"></p><p id=\"seen\"></p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Two click listeners on #btn must run in registration order
    // (each appends its marker to #log), and one input listener on
    // #field must observe the updated value.
    js.eval_script(
        &mut doc,
        "document.getElementById('btn').addEventListener('click', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '1'); }); \
         document.getElementById('btn').addEventListener('click', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '2'); }); \
         document.getElementById('field').addEventListener('input', function() { \
         document.getElementById('seen').setText(document.getElementById('field').getAttribute('value')); });",
    )
    .expect("addEventListener registration script must run");
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("click dispatch must succeed");
    assert!(
        report.dom_mutated,
        "click listeners must set report.dom_mutated"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "12",
        "both click listeners must run in registration order, got {:?}",
        doc.inner_text(log)
    );
    // Input: dispatch with a new value; the listener must observe
    // the updated input value and DOM state via getAttribute('value').
    let field = doc
        .get_element_by_id("field")
        .and_then(|id| doc.get(id).agent_id)
        .expect("field input has an agent id");
    let report = js
        .dispatch_synthetic_event(
            &mut doc,
            SyntheticEvent::Input {
                target: field,
                new_value: "hello".to_string(),
            },
        )
        .expect("input dispatch must succeed");
    assert!(
        report.dom_mutated,
        "input listener must set report.dom_mutated"
    );
    let seen = doc.get_element_by_id("seen").expect("seen node exists");
    assert_eq!(
        doc.inner_text(seen),
        "hello",
        "input listener must observe the updated input value, got {:?}",
        doc.inner_text(seen)
    );
    // The Rust-side view agrees: the `value` field and the
    // `value` attribute stay in sync after an Input dispatch.
    let field_id = doc.get_element_by_id("field").expect("field node exists");
    assert_eq!(doc.get(field_id).value.as_deref(), Some("hello"));
    assert_eq!(
        doc.get_attribute(field_id, "value").as_deref(),
        Some("hello")
    );
}

#[test]
fn add_event_listener_ignores_non_callable_and_resets_on_navigation() {
    let mut doc =
        doc_with("<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Non-callable callbacks and an empty event type are safe
    // no-ops: they must not error, panic, or register anything.
    let result = js.eval_script(
        &mut doc,
        "let btn = document.getElementById('btn'); \
         btn.addEventListener('click', null); \
         btn.addEventListener('click', 123); \
         btn.addEventListener('click', 'not a function'); \
         btn.addEventListener('', function() {}); \
         btn.addEventListener('click', function() { document.getElementById('out').setText('Fired'); });",
    );
    assert!(
        result.is_ok(),
        "non-callable addEventListener calls must complete without error, got {result:?}"
    );
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("click dispatch must succeed");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc.inner_text(out),
        "Fired",
        "the valid listener must still fire after the no-op registrations"
    );
    // reset_for_navigation clears all registered listeners: the
    // old listener must no longer fire on the next document.
    js.reset_for_navigation();
    let mut doc2 =
        doc_with("<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>");
    let btn2 = doc2
        .get_element_by_id("btn")
        .and_then(|id| doc2.get(id).agent_id)
        .expect("doc2 btn button has an agent id");
    js.dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: btn2 })
        .expect("click dispatch on the new document must succeed");
    let out2 = doc2.get_element_by_id("out").expect("doc2 out node exists");
    assert_eq!(
        doc2.inner_text(out2),
        "Idle",
        "registered listener must not survive reset_for_navigation"
    );
}

#[test]
fn add_event_listener_submit_fires_on_target_then_form() {
    // Extra test beyond the brief's three (same Task 13 precedent:
    // the standing test standard requires every new dispatch path
    // to be covered, and the brief's three tests never exercise
    // "submit" listeners). Covers Gemini's clarification 2:
    // target first, then the enclosing <form>.
    //
    // The clarification's dedupe case (target IS the form) is not
    // exercised here: `infer_semantic_role` assigns no role to
    // <form>, so a form has no `AgentNodeId` and can never be a
    // `SyntheticEvent::Submit` target through the dispatch path
    // (targets resolve via `lookup_agent_node`). The
    // `form_id != dom_id` guard in dispatch stays as cheap
    // defense-in-depth for a future form role.
    let mut doc = doc_with(
        "<html><body><form id=\"f\" action=\"/go\">\
         <input id=\"q\" name=\"q\" value=\"x\"></form><p id=\"log\"></p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('q').addEventListener('submit', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + 'T'); }); \
         document.getElementById('f').addEventListener('submit', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + 'F'); });",
    )
    .expect("submit listener registration must run");
    let q = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
        .expect("submit dispatch must succeed");
    assert!(
        report.dom_mutated,
        "submit listeners must set report.dom_mutated"
    );
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/go?q=x"),
        "GET submission must still work after listener dispatch"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "TF",
        "submit listeners must fire target first, then the enclosing form, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn get_attribute_returns_value_or_null_and_tracks_set_attribute() {
    let mut doc = doc_with(
        "<html><body><div id=\"box\" data-state=\"closed\">Box</div>\
         <button id=\"btn\" onclick=\"this.setAttribute('data-state', 'open')\">Go</button>\
         <form id=\"f\" action=\"/go\" onsubmit=\"this.setAttribute('data-submitted', 'yes')\">\
         <input id=\"q\" name=\"q\" value=\"x\"></form>\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Direct setAttribute/getAttribute round-trip, and a missing
    // attribute must read back as null (not undefined).
    js.eval_script(
        &mut doc,
        "let boxEl = document.getElementById('box'); \
         if (boxEl.getAttribute('data-state') !== 'closed') { throw new Error('initial data-state must be closed'); } \
         boxEl.setAttribute('data-state', 'open'); \
         if (boxEl.getAttribute('data-state') !== 'open') { throw new Error('setAttribute must be visible via getAttribute'); } \
         if (boxEl.getAttribute('data-missing') !== null) { throw new Error('missing attribute must be null, not undefined'); }",
    )
    .expect("attribute round-trip script must run");
    // `this` in an inline onclick binds to the clicked element:
    // the handler's setAttribute must land on #btn itself.
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("click dispatch must succeed");
    assert!(report.dom_mutated, "onclick must set report.dom_mutated");
    js.eval_script(
        &mut doc,
        "if (document.getElementById('btn').getAttribute('data-state') !== 'open') { throw new Error('onclick this.setAttribute must land on the clicked element'); }",
    )
    .expect("onclick this-binding check must run");
    // `this` in an inline onsubmit binds to the <form> element
    // owning the handler (not the submit target inside it).
    let q = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/go?q=x"),
        "GET submission must still work after the onsubmit handler runs"
    );
    js.eval_script(
        &mut doc,
        "if (document.getElementById('f').getAttribute('data-submitted') !== 'yes') { throw new Error('onsubmit this.setAttribute must land on the form'); }",
    )
    .expect("onsubmit this-binding check must run");
    // A detached element keeps its own attributes (browser
    // behavior: removal detaches the node, it does not wipe it),
    // and they must not leak onto the parent it left.
    js.eval_script(
        &mut doc,
        "let el = document.createElement('span'); \
         el.setAttribute('data-x', 'detached'); \
         document.getElementById('box').appendChild(el); \
         el.remove(); \
         if (el.getAttribute('data-x') !== 'detached') { throw new Error('detached element must keep its own attributes'); } \
         if (document.getElementById('box').getAttribute('data-x') !== null) { throw new Error('detached attribute must not leak onto the parent'); }",
    )
    .expect("detached-attribute script must run");
}

#[test]
fn inner_text_and_get_text_reflect_updated_text_content() {
    let mut doc = doc_with("<html><body><p id=\"msg\">Before</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // setText updates the text; both readers must reflect it, and
    // getInnerText() must be a direct alias of getText() — the same
    // value from doc.inner_text, with no layout-visibility coupling.
    js.eval_script(
        &mut doc,
        "let msg = document.getElementById('msg'); \
         msg.setText('Updated'); \
         if (msg.getText() !== 'Updated') { throw new Error('getText must reflect setText'); } \
         if (msg.getInnerText() !== 'Updated') { throw new Error('getInnerText must reflect setText'); } \
         if (msg.getInnerText() !== msg.getText()) { throw new Error('getInnerText must be a direct alias of getText'); }",
    )
    .expect("innerText script must run");
    let msg = doc.get_element_by_id("msg").expect("msg node exists");
    assert_eq!(doc.inner_text(msg), "Updated");
}

#[test]
fn prevent_default_cancels_link_navigation_and_form_submit() {
    // Per Gemini's clarification answer (2026-12-11 09:45 WIB):
    // the click listener BOTH calls `e.preventDefault()` AND
    // mutates the DOM, so this test asserts
    // `requested_navigation == None` AND `dom_mutated == true`
    // in the same dispatch — NOT `dom_mutated == false`.
    let mut doc = doc_with(
        "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"msg\">Initial</p>\
         <form id=\"f\" action=\"/go\">\
         <input id=\"q\" name=\"q\" value=\"x\"></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('lnk').addEventListener('click', function(e) { \
         if (e.type !== 'click') { throw new Error('event type must be click'); } \
         e.preventDefault(); \
         document.getElementById('msg').setText('Prevented'); }); \
         document.getElementById('q').addEventListener('submit', function(e) { \
         if (e.type !== 'submit') { throw new Error('event type must be submit'); } \
         e.preventDefault(); });",
    )
    .expect("preventDefault listener registration must run");
    let lnk = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("lnk link has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "preventDefault on a link click must suppress the /next navigation"
    );
    assert!(
        report.dom_mutated,
        "the click listener's DOM update must still set report.dom_mutated"
    );
    let msg = doc.get_element_by_id("msg").expect("msg node exists");
    assert_eq!(
        doc.inner_text(msg),
        "Prevented",
        "the click listener must have run (and observed e.type == 'click'), got {:?}",
        doc.inner_text(msg)
    );
    // Submit: the listener prevents the default GET submission,
    // so no navigation is requested even though the form has an
    // action and a named input.
    let q = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q input has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target: q })
        .expect("submit dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "preventDefault on submit must suppress the /go GET submission"
    );
    // A fresh dispatch starts with default_prevented reset: a
    // second click with no preventing listener must navigate.
    // (The listener is still registered, so re-register the page
    // without it instead — see the reset check below via a new
    // runtime on a plain link.)
    let mut doc2 = doc_with("<html><body><a id=\"lnk\" href=\"/next\">Go</a></body></html>");
    let mut js2 = JsRuntime::new(100_000);
    let lnk2 = doc2
        .get_element_by_id("lnk")
        .and_then(|id| doc2.get(id).agent_id)
        .expect("doc2 lnk link has an agent id");
    let report2 = js2
        .dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: lnk2 })
        .expect("doc2 click dispatch must succeed");
    assert_eq!(
        report2.requested_navigation.as_deref(),
        Some("/next"),
        "without a preventing listener, a link click must still navigate"
    );
}

#[test]
fn remove_event_listener_stops_callback_and_ignores_unknown() {
    let mut doc =
        doc_with("<html><body><button id=\"btn\">Go</button><p id=\"out\">Idle</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // A named function, registered once: each click appends one
    // '!' so repeated firings are observable (a plain setText
    // would be idempotent and hide a second firing).
    js.eval_script(
        &mut doc,
        "function fn() { \
         document.getElementById('out').setText(document.getElementById('out').getText() + '!'); } \
         document.getElementById('btn').addEventListener('click', fn);",
    )
    .expect("listener registration must run");
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("first click dispatch must succeed");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc.inner_text(out),
        "Idle!",
        "the listener must fire on the first click, got {:?}",
        doc.inner_text(out)
    );
    // Remove by the same function object: the second click must
    // not fire it again.
    js.eval_script(
        &mut doc,
        "document.getElementById('btn').removeEventListener('click', fn);",
    )
    .expect("removeEventListener must run");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("second click dispatch must succeed");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc.inner_text(out),
        "Idle!",
        "the removed listener must not fire on the second click, got {:?}",
        doc.inner_text(out)
    );
    // Non-callable, unregistered, and already-removed callbacks
    // are safe no-ops without panicking; a click afterwards must
    // still dispatch cleanly.
    let result = js.eval_script(
        &mut doc,
        "let btn = document.getElementById('btn'); \
         btn.removeEventListener('click', null); \
         btn.removeEventListener('click', function() {}); \
         btn.removeEventListener('click', fn); \
         btn.removeEventListener('', fn);",
    );
    assert!(
        result.is_ok(),
        "removeEventListener no-op calls must complete without error, got {result:?}"
    );
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("third click dispatch must succeed");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc.inner_text(out),
        "Idle!",
        "no listener must fire after removal, got {:?}",
        doc.inner_text(out)
    );
}

#[test]
fn stop_immediate_propagation_halts_remaining_listeners_same_target() {
    let mut doc = doc_with(
        "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"first\">Idle</p>\
         <p id=\"second\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Listener 1 mutates the DOM, calls `e.preventDefault()`,
    // checks the live `e.defaultPrevented` getter, then halts
    // the dispatch. Listener 2 would set #second to "Second"
    // if it ever ran. A snapshot `defaultPrevented` would fail
    // the `!== true` check and throw before
    // `stopImmediatePropagation()` is reached, so listener 2
    // would run and the test would catch it.
    js.eval_script(
        &mut doc,
        "document.getElementById('lnk').addEventListener('click', function(e) { \
         document.getElementById('first').setText('First'); \
         e.preventDefault(); \
         if (e.defaultPrevented !== true) { throw new Error('defaultPrevented must be true after preventDefault'); } \
         e.stopImmediatePropagation(); }); \
         document.getElementById('lnk').addEventListener('click', function(e) { \
         document.getElementById('second').setText('Second'); });",
    )
    .expect("listener registration must run");
    let lnk = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("lnk link has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "preventDefault in listener 1 must suppress the /next navigation"
    );
    assert!(
        report.dom_mutated,
        "listener 1's DOM update must set report.dom_mutated"
    );
    let first = doc.get_element_by_id("first").expect("first node exists");
    assert_eq!(
        doc.inner_text(first),
        "First",
        "listener 1 must have run, got {:?}",
        doc.inner_text(first)
    );
    let second = doc.get_element_by_id("second").expect("second node exists");
    assert_eq!(
        doc.inner_text(second),
        "Idle",
        "listener 2 must NOT have run after stopImmediatePropagation, got {:?}",
        doc.inner_text(second)
    );
}

#[test]
fn stop_propagation_and_default_prevented_flag_reset_between_dispatches() {
    let mut doc = doc_with(
        "<html><body><a id=\"lnk\" href=\"/next\">Go</a><p id=\"log\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Listener 1: `defaultPrevented` starts false, becomes
    // true after `preventDefault()`, then `stopPropagation()`
    // — which must still let listener 2 on the same target
    // run. Listener 2 appends a marker, proving it ran.
    js.eval_script(
        &mut doc,
        "document.getElementById('lnk').addEventListener('click', function(e) { \
         if (e.defaultPrevented !== false) { throw new Error('defaultPrevented must start false'); } \
         e.preventDefault(); \
         if (e.defaultPrevented !== true) { throw new Error('defaultPrevented must be true after preventDefault'); } \
         e.stopPropagation(); \
         document.getElementById('log').setText('One'); }); \
         document.getElementById('lnk').addEventListener('click', function(e) { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+Two'); });",
    )
    .expect("listener registration must run");
    let lnk = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("lnk link has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "preventDefault must suppress the /next navigation"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "One+Two",
        "stopPropagation must let the second listener on the same target run, got {:?}",
        doc.inner_text(log)
    );
    // The propagation flag itself was set by listener 1. It is
    // not JS-visible, so it is checked Rust-side here (in-crate
    // test); `stopPropagation()` must not set the immediate
    // flag, which would have halted listener 2.
    assert!(
        js.bridge.propagation_stopped.get(),
        "stopPropagation must set the propagation flag"
    );
    assert!(
        js.bridge.default_prevented.get(),
        "preventDefault must set the default-prevented flag"
    );
    assert!(
        !js.bridge.immediate_propagation_stopped.get(),
        "stopPropagation must not set the immediate flag"
    );
    // A subsequent dispatch on a fresh runtime/doc without
    // listeners restores normal behavior: the link navigates
    // and no flag leaks across dispatches.
    let mut doc2 = doc_with("<html><body><a id=\"lnk\" href=\"/next\">Go</a></body></html>");
    let mut js2 = JsRuntime::new(100_000);
    let lnk2 = doc2
        .get_element_by_id("lnk")
        .and_then(|id| doc2.get(id).agent_id)
        .expect("doc2 lnk link has an agent id");
    let report2 = js2
        .dispatch_synthetic_event(&mut doc2, SyntheticEvent::Click { target: lnk2 })
        .expect("doc2 click dispatch must succeed");
    assert_eq!(
        report2.requested_navigation.as_deref(),
        Some("/next"),
        "without a preventing listener, a link click must still navigate"
    );
    assert!(
        !js2.bridge.default_prevented.get(),
        "default_prevented must not leak into a fresh dispatch"
    );
    assert!(
        !js2.bridge.propagation_stopped.get(),
        "propagation_stopped must not leak into a fresh dispatch"
    );
    assert!(
        !js2.bridge.immediate_propagation_stopped.get(),
        "immediate_propagation_stopped must not leak into a fresh dispatch"
    );
}

#[test]
fn click_bubbles_from_child_to_parent_with_target_and_current_target() {
    let mut doc = doc_with(
        "<html><body><div id=\"parent\"><button id=\"child\">Tap</button></div>\
         <p id=\"log\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // The #child listener runs first and must see
    // target == currentTarget == #child; the #parent listener
    // runs second (bubbling) and must see target == #child
    // but currentTarget == #parent. A dispatch that never
    // bubbled would leave #log at "child"; a dispatch that
    // passed the wrong nodes would throw inside a listener
    // and the DOM update after the throw would never land.
    js.eval_script(
        &mut doc,
        "document.getElementById('child').addEventListener('click', function(e) { \
         if (e.target.getAttribute('id') !== 'child') { throw new Error('child listener: event.target must be #child'); } \
         if (e.currentTarget.getAttribute('id') !== 'child') { throw new Error('child listener: event.currentTarget must be #child'); } \
         document.getElementById('log').setText('child'); }); \
         document.getElementById('parent').addEventListener('click', function(e) { \
         if (e.target.getAttribute('id') !== 'child') { throw new Error('parent listener: event.target must be #child'); } \
         if (e.currentTarget.getAttribute('id') !== 'parent') { throw new Error('parent listener: event.currentTarget must be #parent'); } \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
    )
    .expect("listener registration must run");
    let child = doc
        .get_element_by_id("child")
        .and_then(|id| doc.get(id).agent_id)
        .expect("child button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
        .expect("click dispatch must succeed");
    assert!(
        report.dom_mutated,
        "bubbling listeners must set report.dom_mutated"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "child+parent",
        "click must run #child first then bubble to #parent, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn click_stop_propagation_halts_ancestor_bubbling_and_resets_on_next_dispatch() {
    let mut doc = doc_with(
        "<html><body><div id=\"parent\"><button id=\"child\">A</button><button id=\"sibling\">B</button></div>\
         <p id=\"log\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // #child stops propagation (parent must not run); #sibling
    // does not, so its click must bubble to #parent. Both
    // dispatches run on this SAME JsRuntime instance: the
    // second dispatch proves the propagation flag was reset
    // at dispatch entry (Gemini's non-blocking note on Task
    // 22 — the reset check there ran on a fresh runtime).
    js.eval_script(
        &mut doc,
        "document.getElementById('child').addEventListener('click', function(e) { \
         e.stopPropagation(); document.getElementById('log').setText('child'); }); \
         document.getElementById('sibling').addEventListener('click', function(e) { \
         document.getElementById('log').setText('sibling'); }); \
         document.getElementById('parent').addEventListener('click', function(e) { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
    )
    .expect("listener registration must run");
    let child = doc
        .get_element_by_id("child")
        .and_then(|id| doc.get(id).agent_id)
        .expect("child button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
        .expect("first click dispatch must succeed");
    assert!(
        report.dom_mutated,
        "first click must set report.dom_mutated"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "child",
        "stopPropagation on #child must halt ancestor bubbling, got {:?}",
        doc.inner_text(log)
    );
    assert!(
        js.bridge.propagation_stopped.get(),
        "stopPropagation must have set the propagation flag"
    );
    // Second dispatch on the SAME runtime: click #sibling,
    // whose listener does not stop propagation — the click
    // must bubble to #parent cleanly.
    let sibling = doc
        .get_element_by_id("sibling")
        .and_then(|id| doc.get(id).agent_id)
        .expect("sibling button has an agent id");
    let report2 = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: sibling })
        .expect("second click dispatch must succeed");
    assert!(
        report2.dom_mutated,
        "second click must set report.dom_mutated"
    );
    assert_eq!(
        doc.inner_text(log),
        "sibling+parent",
        "second dispatch on the same runtime must bubble to #parent after the flag reset, got {:?}",
        doc.inner_text(log)
    );
    assert!(
        !js.bridge.propagation_stopped.get(),
        "propagation_stopped must be false after the second dispatch"
    );
}

#[test]
fn add_event_listener_binds_this_to_current_target_during_bubbling() {
    let mut doc = doc_with(
        "<html><body><div id=\"parent\"><button id=\"child\">Tap</button></div>\
         <p id=\"log\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `this` inside a regular function(e) listener must be
    // the currentTarget element handle: #child on the target
    // node, #parent once the click bubbles — and it must be
    // the SAME object as e.currentTarget, not a second
    // handle for the same node. A listener that saw `this`
    // as undefined/global would throw on `this.getAttribute`
    // and the DOM update after the throw would never land.
    js.eval_script(
        &mut doc,
        "document.getElementById('child').addEventListener('click', function(e) { \
         if (this.getAttribute('id') !== 'child') { throw new Error('child listener: this must be #child'); } \
         if (this !== e.currentTarget) { throw new Error('child listener: this must be e.currentTarget'); } \
         if (e.target.getAttribute('id') !== 'child') { throw new Error('child listener: event.target must be #child'); } \
         document.getElementById('log').setText('child'); }); \
         document.getElementById('parent').addEventListener('click', function(e) { \
         if (this.getAttribute('id') !== 'parent') { throw new Error('parent listener: this must be #parent'); } \
         if (this !== e.currentTarget) { throw new Error('parent listener: this must be e.currentTarget'); } \
         if (e.target.getAttribute('id') !== 'child') { throw new Error('parent listener: event.target must be #child'); } \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+parent'); });",
    )
    .expect("listener registration must run");
    let child = doc
        .get_element_by_id("child")
        .and_then(|id| doc.get(id).agent_id)
        .expect("child button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: child })
        .expect("click dispatch must succeed");
    assert!(
        report.dom_mutated,
        "bubbling listeners must set report.dom_mutated"
    );
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "child+parent",
        "click must run #child first then bubble to #parent, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn click_on_child_inside_anchor_navigates_unless_prevented() {
    let mut doc = doc_with(
        "<html><body><a id=\"lnk\" href=\"/next\"><span id=\"lbl\">Go</span></a></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let lbl = doc
        .get_element_by_id("lbl")
        .and_then(|id| doc.get(id).agent_id)
        .expect("span has an agent id");
    // No listeners: clicking the span inside the link must
    // resolve the navigation from the nearest ancestor <a>
    // with an href (Task 24) — previously only the directly
    // clicked node's href was used, so this click navigated
    // nowhere.
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lbl })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/next"),
        "click on a child inside <a href> must navigate to the link, got {:?}",
        report.requested_navigation
    );
    // With a preventDefault listener on the span itself, the
    // same click on the SAME runtime/doc must navigate nowhere.
    js.eval_script(
        &mut doc,
        "document.getElementById('lbl').addEventListener('click', function(e) { e.preventDefault(); });",
    )
    .expect("listener registration must run");
    let report2 = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lbl })
        .expect("second click dispatch must succeed");
    assert_eq!(
        report2.requested_navigation, None,
        "preventDefault on the child listener must cancel the ancestor link navigation, got {:?}",
        report2.requested_navigation
    );
}

#[test]
fn canceled_checkbox_click_keeps_checked_state() {
    // Review 1/3 P1 (PR #6): the checked flip is the click's
    // default action, so a listener that calls
    // `preventDefault()` must cancel it. `checked` is not
    // JS-visible, so it is asserted Rust-side here.
    let mut doc = doc_with(
        "<html><body><input type=\"checkbox\" id=\"box\"><p id=\"log\">Idle</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('box').addEventListener('click', function(e) { \
         e.preventDefault(); \
         document.getElementById('log').setText('Prevented'); });",
    )
    .expect("listener registration must run");
    let box_id = doc.get_element_by_id("box").expect("box node exists");
    assert_eq!(
        doc.get(box_id).checked,
        Some(false),
        "the checkbox starts unchecked"
    );
    let target = doc
        .get(box_id)
        .agent_id
        .expect("box checkbox has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch must succeed");
    assert_eq!(
        doc.get(box_id).checked,
        Some(false),
        "a canceled checkbox click must leave checked unchanged, got {:?}",
        doc.get(box_id).checked
    );
    // The preventing listener itself still ran.
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "Prevented",
        "the listener must have run, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn uncanceled_checkbox_click_toggles_checked_state() {
    // Review 1/3 P1 (PR #6): without `preventDefault()`, a
    // click flips `checked` — unchecked -> checked, and a
    // second click flips it back.
    let mut doc = doc_with("<html><body><input type=\"checkbox\" id=\"box\"></body></html>");
    let mut js = JsRuntime::new(100_000);
    let box_id = doc.get_element_by_id("box").expect("box node exists");
    assert_eq!(
        doc.get(box_id).checked,
        Some(false),
        "the checkbox starts unchecked"
    );
    let target = doc
        .get(box_id)
        .agent_id
        .expect("box checkbox has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("first click dispatch must succeed");
    assert_eq!(
        doc.get(box_id).checked,
        Some(true),
        "an uncanceled click must check the checkbox, got {:?}",
        doc.get(box_id).checked
    );
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("second click dispatch must succeed");
    assert_eq!(
        doc.get(box_id).checked,
        Some(false),
        "a second uncanceled click must uncheck the checkbox, got {:?}",
        doc.get(box_id).checked
    );
}

#[test]
fn radio_click_selects_exclusively_within_form_name_group() {
    // Bug #62: radios are not checkboxes. Selecting one
    // checks it and clears same form/name peers; clicking
    // the selected one keeps it checked; a canceled click
    // changes nothing; another form's group is untouched.
    let mut doc = doc_with(
        "<html><body>\
         <form id=\"f1\">\
         <input type=\"radio\" id=\"r1\" name=\"size\" value=\"s\">\
         <input type=\"radio\" id=\"r2\" name=\"size\" value=\"m\" checked>\
         </form>\
         <form id=\"f2\">\
         <input type=\"radio\" id=\"r3\" name=\"size\" value=\"s\" checked>\
         </form>\
         <input type=\"radio\" id=\"r4\" name=\"size\" value=\"l\">\
         <input type=\"radio\" id=\"r5\" name=\"size\" value=\"xl\" form=\"f1\" checked>\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let ids: Vec<_> = ["r1", "r2", "r3"]
        .iter()
        .map(|id| doc.get_element_by_id(id).expect("radio exists"))
        .collect();
    let targets: Vec<_> = ids
        .iter()
        .map(|id| doc.get(*id).agent_id.expect("radio has agent id"))
        .collect();
    assert_eq!(doc.get(ids[1]).checked, Some(true), "r2 starts checked");

    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: targets[0] })
        .expect("click r1");
    assert_eq!(doc.get(ids[0]).checked, Some(true), "r1 selected");
    assert_eq!(
        doc.get(ids[1]).checked,
        Some(false),
        "r2 peer in same form/name group must clear"
    );
    assert_eq!(
        doc.get(ids[2]).checked,
        Some(true),
        "r3 in another form must stay checked"
    );

    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: targets[0] })
        .expect("click selected r1 again");
    assert_eq!(
        doc.get(ids[0]).checked,
        Some(true),
        "clicking the selected radio must not clear it"
    );

    // Canceled click: selection unchanged.
    js.eval_script(
        &mut doc,
        "document.getElementById('r2').addEventListener('click', function(e) { e.preventDefault(); });",
    )
    .expect("register cancel listener");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: targets[1] })
        .expect("canceled click r2");
    assert_eq!(doc.get(ids[0]).checked, Some(true), "cancel keeps r1");
    assert_eq!(doc.get(ids[1]).checked, Some(false), "cancel keeps r2 off");

    // Same tree + form owner rules (PR #69 review P2): a
    // retained detached formless radio is a different tree
    // and must not be cleared by a connected formless
    // click; a radio associated via form="f1" belongs to
    // f1's group even though it sits outside the form.
    let r4 = doc.get_element_by_id("r4").expect("r4");
    let r5 = doc.get_element_by_id("r5").expect("r5");
    // r5 (form="f1") was already cleared by the first r1
    // click above — owner-group exclusivity. Re-check it
    // to prove the final r1 click clears it again.
    assert_eq!(doc.get(r5).checked, Some(false), "r5 cleared via owner");
    doc.set_node_checked(r5, true);
    let detached = doc.create_detached_element("input");
    doc.set_attribute(detached, "type".to_string(), "radio".to_string());
    doc.set_attribute(detached, "name".to_string(), "size".to_string());
    doc.set_node_checked(detached, true);
    let r4_target = doc.get(r4).agent_id.expect("r4 agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: r4_target })
        .expect("click formless r4");
    assert_eq!(doc.get(r4).checked, Some(true), "r4 selected");
    assert_eq!(
        doc.get(detached).checked,
        Some(true),
        "detached radio is another tree; must not clear"
    );
    assert_eq!(
        doc.get(ids[0]).checked,
        Some(true),
        "formless click must not clear f1 group"
    );
    // Clicking r1 (f1) must clear r5 (form="f1" owner).
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: targets[0] })
        .expect("click r1 again");
    assert_eq!(
        doc.get(r5).checked,
        Some(false),
        "form= associated peer must clear with its owner group"
    );
    assert_eq!(doc.get(r4).checked, Some(true), "formless r4 untouched");
}

#[test]
fn removed_later_listener_does_not_run_during_dispatch() {
    // Review 1/3 P2 (PR #6): the listener list is snapshotted
    // before dispatch, so a callback removed by an earlier
    // listener in the same dispatch must not run. A callback
    // added during dispatch must not run in that dispatch
    // either (snapshot semantics are kept).
    let mut doc =
        doc_with("<html><body><button id=\"btn\">Go</button><p id=\"log\">Idle</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "function second() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+Second'); } \
         document.getElementById('btn').addEventListener('click', function(e) { \
         document.getElementById('log').setText('First'); \
         document.getElementById('btn').removeEventListener('click', second); \
         document.getElementById('btn').addEventListener('click', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+Late'); }); }); \
         document.getElementById('btn').addEventListener('click', second); \
         document.getElementById('btn').addEventListener('click', function() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+Third'); });",
    )
    .expect("listener registration must run");
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("click dispatch must succeed");
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "First+Third",
        "the removed second listener and the listener added mid-dispatch must not run, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn removed_then_reregistered_callback_skips_current_dispatch_but_runs_later() {
    // Review 2/3 P2 (PR #6): removing and then re-registering
    // the same callback during dispatch must not run it in THAT
    // dispatch — the re-registered copy is a new registration —
    // but it must run on a later dispatch. The `readded` guard
    // is a top-level `let`, which persists in the shared global
    // lexical environment, so the first listener re-registers
    // only on the first dispatch.
    let mut doc =
        doc_with("<html><body><button id=\"btn\">Go</button><p id=\"log\">Idle</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let readded = false; \
         function second() { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+Second'); } \
         document.getElementById('btn').addEventListener('click', function(e) { \
         document.getElementById('log').setText(document.getElementById('log').getText() + '+First'); \
         if (!readded) { readded = true; \
         document.getElementById('btn').removeEventListener('click', second); \
         document.getElementById('btn').addEventListener('click', second); } }); \
         document.getElementById('btn').addEventListener('click', second);",
    )
    .expect("listener registration must run");
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("first click dispatch must succeed");
    let log = doc.get_element_by_id("log").expect("log node exists");
    assert_eq!(
        doc.inner_text(log),
        "Idle+First",
        "the re-registered callback must not run in the dispatch that re-registered it, got {:?}",
        doc.inner_text(log)
    );
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("second click dispatch must succeed");
    assert_eq!(
        doc.inner_text(log),
        "Idle+First+First+Second",
        "the re-registered callback must run on a later dispatch, got {:?}",
        doc.inner_text(log)
    );
}

#[test]
fn click_listener_updating_href_navigates_to_new_href() {
    // Review 1/3 P2 (PR #6): the default action must resolve
    // the anchor's CURRENT href at apply time, not the href
    // captured before dispatch. The report is only a report:
    // the host refuses a rewritten destination for agent
    // actions (ADR-0086) and honours it for human takeover.
    let mut doc = doc_with("<html><body><a id=\"lnk\" href=\"/old\">Go</a></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('lnk').addEventListener('click', function(e) { \
         this.setAttribute('href', '/new'); });",
    )
    .expect("listener registration must run");
    let lnk = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("lnk link has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: lnk })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/new"),
        "the default action must use the href as updated by the listener, got {:?}",
        report.requested_navigation
    );
}

#[test]
fn click_inside_link_without_href_requests_no_navigation() {
    // Review 1/3 P2 (PR #6): the late href resolution must
    // yield no navigation when the activation anchor has no
    // href. (An <a> without href has no agent id, so the click
    // targets the button nested inside it, as in Task 24.)
    let mut doc =
        doc_with("<html><body><a id=\"lnk\"><button id=\"btn\">Go</button></a></body></html>");
    let mut js = JsRuntime::new(100_000);
    let btn = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("btn button has an agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target: btn })
        .expect("click dispatch must succeed");
    assert_eq!(
        report.requested_navigation, None,
        "an anchor without href must not request navigation, got {:?}",
        report.requested_navigation
    );
}

#[test]
fn query_selector_all_returns_matching_connected_elements_in_order() {
    let mut doc = doc_with(
        "<html><body><div id=\"a\"><p class=\"item\">One</p><p class=\"item\">Two</p></div>\
         <p class=\"item\">Three</p></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // All three connected .item nodes, in document order; the
    // dynamically created but unattached <p class="item"> must
    // NOT be included. Mutating each item via a for loop must
    // update all three in the DOM.
    let mutated = js
        .eval_script(
            &mut doc,
            "let detached = document.createElement('p'); \
             detached.setAttribute('class', 'item'); detached.setText('Detached'); \
             let items = document.querySelectorAll('.item'); \
             if (items.length !== 3) { throw new Error('querySelectorAll .item must find 3 connected, got ' + items.length); } \
             if (items[0].getText() !== 'One' || items[1].getText() !== 'Two' || items[2].getText() !== 'Three') { throw new Error('querySelectorAll must return One, Two, Three in document order'); } \
             for (let i = 0; i < items.length; i++) { items[i].setText('Updated ' + (i + 1)); } \
             if (items[0].getText() !== 'Updated 1' || items[1].getText() !== 'Updated 2' || items[2].getText() !== 'Updated 3') { throw new Error('for-loop mutation must update all three items'); } \
             if (document.querySelectorAll('.missing').length !== 0) { throw new Error('missing class must be an empty array'); } \
             if (document.querySelectorAll('').length !== 0) { throw new Error('empty selector must be an empty array'); } \
             if (document.querySelectorAll('div p').length !== 0) { throw new Error('invalid selector must be an empty array'); } \
             if (document.querySelectorAll(123).length !== 0) { throw new Error('non-string selector must be an empty array'); } \
             if (document.querySelectorAll().length !== 0) { throw new Error('missing selector must be an empty array'); }",
        )
        .expect("querySelectorAll script must run");
    assert!(mutated, "setText mutations must report dom_mutated");
    // The detached <p> was never appended, so it stays invisible
    // to the Rust-side lookup too.
    assert_eq!(
        doc.query_selector_all(".item").len(),
        3,
        "Rust-side query_selector_all must also find exactly 3 connected .item nodes"
    );
}

#[test]
fn element_query_selector_and_all_scope_to_descendants_only() {
    let mut doc = doc_with(
        "<html><body><div id=\"box1\" class=\"box\"><span class=\"tag\">A</span><span class=\"tag\">B</span></div>\
         <div id=\"box2\" class=\"box\"><span class=\"tag\">C</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // box1's scoped queries must see only A and B — never C from
    // box2 — and must exclude box1 itself; a detached element's
    // scoped queries return null / [] cleanly.
    let result = js.eval_script(
        &mut doc,
        "let box1 = document.getElementById('box1'); \
         if (box1.querySelector('.tag').getText() !== 'A') { throw new Error('box1.querySelector .tag must be A'); } \
         let tags = box1.querySelectorAll('.tag'); \
         if (tags.length !== 2) { throw new Error('box1.querySelectorAll .tag must be 2, got ' + tags.length); } \
         if (tags[0].getText() !== 'A' || tags[1].getText() !== 'B') { throw new Error('box1 tags must be A, B in order'); } \
         if (box1.querySelector('.box') !== null) { throw new Error('element.querySelector must exclude self'); } \
         if (box1.querySelector('.missing') !== null) { throw new Error('missing descendant must be null'); } \
         if (box1.querySelectorAll('.missing').length !== 0) { throw new Error('missing descendants must be an empty array'); } \
         let box2 = document.getElementById('box2'); \
         if (box2.querySelector('.tag').getText() !== 'C') { throw new Error('box2.querySelector .tag must be C'); } \
         let d = document.createElement('div'); \
         if (d.querySelector('.tag') !== null) { throw new Error('detached querySelector must be null'); } \
         if (d.querySelectorAll('.tag').length !== 0) { throw new Error('detached querySelectorAll must be an empty array'); }",
    );
    assert!(
        result.is_ok(),
        "element-scoped queries must complete without error, got {result:?}"
    );
}

#[test]
fn element_matches_and_closest_resolve_self_and_ancestors() {
    let mut doc = doc_with(
        "<html><body><div id=\"outer\" class=\"panel\"><section id=\"mid\">\
         <button id=\"btn\" class=\"action\">Go</button></section></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `matches` checks the element itself; `closest` starts at
    // the element itself and walks up. Invalid and non-string
    // selectors are `false` / `null`, never an error (Task 26).
    let result = js.eval_script(
        &mut doc,
        "let btn = document.getElementById('btn'); \
         if (btn.matches('.action') !== true) { throw new Error('btn must match .action'); } \
         if (btn.matches('#btn') !== true) { throw new Error('btn must match #btn'); } \
         if (btn.matches('button') !== true) { throw new Error('btn must match button'); } \
         if (btn.matches('.panel') !== false) { throw new Error('btn must not match .panel'); } \
         if (btn.closest('.action').getAttribute('id') !== 'btn') { throw new Error('closest .action must be self'); } \
         if (btn.closest('.panel').getAttribute('id') !== 'outer') { throw new Error('closest .panel must be #outer'); } \
         if (btn.closest('.missing') !== null) { throw new Error('closest .missing must be null'); } \
         if (btn.matches('') !== false) { throw new Error('empty selector matches must be false'); } \
         if (btn.matches(123) !== false) { throw new Error('non-string matches must be false'); } \
         if (btn.closest('') !== null) { throw new Error('empty selector closest must be null'); } \
         if (btn.closest(123) !== null) { throw new Error('non-string closest must be null'); }",
    );
    assert!(
        result.is_ok(),
        "matches/closest must resolve self and ancestors, got {result:?}"
    );
}

#[test]
fn element_matches_and_closest_return_false_or_null_when_detached() {
    let mut doc = doc_with("<html><body><div id=\"root\"></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // A dynamically created, never-appended element matches
    // nothing and has no ancestor to climb to — even though its
    // own id/class attributes are set (Task 26).
    let result = js.eval_script(
        &mut doc,
        "let ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); ghost.setAttribute('class', 'panel'); \
         if (ghost.matches('.panel') !== false) { throw new Error('detached matches must be false'); } \
         if (ghost.closest('.panel') !== null) { throw new Error('detached closest must be null'); }",
    );
    assert!(
        result.is_ok(),
        "detached matches/closest must be false/null, got {result:?}"
    );
}

#[test]
fn element_traversal_resolves_parent_children_and_siblings() {
    let mut doc = doc_with(
        "<html><body><div id=\"wrap\">leading text<span id=\"first\">A</span> mid text \
         <button id=\"second\">B</button><p id=\"third\">C</p></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `children` must skip the "leading text" / " mid text "
    // text nodes (3 element children, in DOM order), siblings
    // must skip text too, and `wrap.parentElement` is the
    // <body> element — never #wrap itself and never a panic
    // (Task 27).
    let result = js.eval_script(
        &mut doc,
        "let wrap = document.getElementById('wrap'); \
         let first = document.getElementById('first'); \
         let second = document.getElementById('second'); \
         let third = document.getElementById('third'); \
         if (wrap.children.length !== 3) { throw new Error('wrap.children must be 3, got ' + wrap.children.length); } \
         if (wrap.children[0].getAttribute('id') !== 'first') { throw new Error('children[0] must be first'); } \
         if (wrap.children[1].getAttribute('id') !== 'second') { throw new Error('children[1] must be second'); } \
         if (wrap.children[2].getAttribute('id') !== 'third') { throw new Error('children[2] must be third'); } \
         if (second.parentElement.getAttribute('id') !== 'wrap') { throw new Error('second.parentElement must be wrap'); } \
         if (second.previousElementSibling.getAttribute('id') !== 'first') { throw new Error('second.previousElementSibling must be first'); } \
         if (second.nextElementSibling.getAttribute('id') !== 'third') { throw new Error('second.nextElementSibling must be third'); } \
         if (first.previousElementSibling !== null) { throw new Error('first.previousElementSibling must be null'); } \
         if (third.nextElementSibling !== null) { throw new Error('third.nextElementSibling must be null'); } \
         if (wrap.parentElement !== null && wrap.parentElement.getAttribute('id') === 'wrap') { throw new Error('wrap.parentElement must be null or another element, never wrap itself'); }",
    );
    assert!(
        result.is_ok(),
        "traversal must resolve parent/children/siblings, got {result:?}"
    );
    // Rust-side proof of the actual behaviour: #wrap's parent
    // is the <body> element (an element node), so
    // `parent_element` returns it — not null, not #wrap.
    let wrap = doc.get_element_by_id("wrap").expect("wrap node exists");
    let parent = doc
        .parent_element(wrap)
        .expect("wrap.parent_element must be Some(body)");
    if let dom_css::NodeKind::Element { tag, .. } = &doc.get(parent).kind {
        assert_eq!(tag, "body", "wrap's parent element must be <body>");
    } else {
        panic!("wrap's parent must be an element node");
    }
}

#[test]
fn element_traversal_returns_null_or_empty_when_detached() {
    let mut doc = doc_with("<html><body><div id=\"root\"></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // A dynamically created, never-appended element — even with
    // a child appended to it — must expose no tree relations:
    // the `is_connected` guard means the detached subtree never
    // leaks parent/children/sibling links (Task 27).
    let result = js.eval_script(
        &mut doc,
        "let ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         let kid = document.createElement('span'); \
         kid.setAttribute('id', 'kid'); \
         ghost.appendChild(kid); \
         if (ghost.parentElement !== null) { throw new Error('detached parentElement must be null'); } \
         if (ghost.children.length !== 0) { throw new Error('detached children must be empty'); } \
         if (ghost.nextElementSibling !== null) { throw new Error('detached nextElementSibling must be null'); } \
         if (ghost.previousElementSibling !== null) { throw new Error('detached previousElementSibling must be null'); } \
         if (kid.parentElement !== null) { throw new Error('detached child parentElement must be null'); } \
         if (kid.children.length !== 0) { throw new Error('detached child children must be empty'); } \
         if (kid.nextElementSibling !== null) { throw new Error('detached child nextElementSibling must be null'); } \
         if (kid.previousElementSibling !== null) { throw new Error('detached child previousElementSibling must be null'); }",
    );
    assert!(
        result.is_ok(),
        "detached traversal must return null/empty without error, got {result:?}"
    );
}

#[test]
fn element_insert_before_and_remove_update_child_order() {
    let mut doc = doc_with(
        "<html><body><div id=\"list\"><span id=\"a\">A</span><span id=\"c\">C</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `insertBefore` places a new child before its reference,
    // appends at the end for a null reference, and moves an
    // existing child (never duplicates it); `remove()` detaches
    // it again, leaving `parentElement` null (Task 28).
    let mutated = js
        .eval_script(
            &mut doc,
            "let list = document.getElementById('list'); \
             let a = document.getElementById('a'); \
             let c = document.getElementById('c'); \
             let b = document.createElement('span'); \
             b.setAttribute('id', 'b'); b.setText('B'); \
             list.insertBefore(b, c); \
             if (list.children.length !== 3) { throw new Error('insertBefore(b, c) must give 3 children'); } \
             if (list.children[0].getAttribute('id') !== 'a') { throw new Error('children[0] must be a'); } \
             if (list.children[1].getAttribute('id') !== 'b') { throw new Error('children[1] must be b'); } \
             if (list.children[2].getAttribute('id') !== 'c') { throw new Error('children[2] must be c'); } \
             let d = document.createElement('span'); \
             d.setAttribute('id', 'd'); d.setText('D'); \
             list.insertBefore(d, null); \
             if (list.children.length !== 4 || list.children[3].getAttribute('id') !== 'd') { throw new Error('insertBefore(d, null) must append d at the end'); } \
             list.insertBefore(d, a); \
             if (list.children.length !== 4) { throw new Error('moving d must not duplicate it'); } \
             if (list.children[0].getAttribute('id') !== 'd') { throw new Error('children[0] must be d after the move'); } \
             if (list.children[1].getAttribute('id') !== 'a') { throw new Error('children[1] must be a after the move'); } \
             if (list.children[2].getAttribute('id') !== 'b') { throw new Error('children[2] must be b after the move'); } \
             if (list.children[3].getAttribute('id') !== 'c') { throw new Error('children[3] must be c after the move'); } \
             b.remove(); \
             if (list.children.length !== 3) { throw new Error('remove() must leave 3 children'); } \
             if (list.children[0].getAttribute('id') !== 'd') { throw new Error('children[0] must be d after remove'); } \
             if (list.children[1].getAttribute('id') !== 'a') { throw new Error('children[1] must be a after remove'); } \
             if (list.children[2].getAttribute('id') !== 'c') { throw new Error('children[2] must be c after remove'); } \
             if (b.parentElement !== null) { throw new Error('removed b.parentElement must be null'); }",
        )
        .expect("insertBefore/remove script must run");
    assert!(mutated, "insertBefore/remove must report dom_mutated");
    // Rust-side proof of the final order: d, a, c.
    let list = doc.get_element_by_id("list").expect("list node exists");
    let a = doc.get_element_by_id("a").expect("a node exists");
    let c = doc.get_element_by_id("c").expect("c node exists");
    let d = doc.get_element_by_id("d").expect("d node exists");
    assert_eq!(
        doc.get(list).children,
        vec![d, a, c],
        "final child order must be d, a, c"
    );
}

#[test]
fn element_insert_before_and_remove_handle_invalid_and_cycle_guards() {
    let mut doc = doc_with(
        "<html><body><div id=\"list\"><span id=\"child\">C</span></div>\
         <div id=\"other\"><span id=\"unrelated\">U</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Cycle and reference guards must return null without
    // mutating; a non-handle argument must return null without
    // error; `remove()` on a detached element is a safe no-op
    // (Task 28).
    let result = js.eval_script(
        &mut doc,
        "let list = document.getElementById('list'); \
         let child = document.getElementById('child'); \
         let other = document.getElementById('other'); \
         let unrelated = document.getElementById('unrelated'); \
         if (child.insertBefore(list, null) !== null) { throw new Error('inserting an ancestor must return null'); } \
         if (list.insertBefore(list, null) !== null) { throw new Error('inserting self must return null'); } \
         let fresh = document.createElement('span'); \
         fresh.setAttribute('id', 'fresh'); \
         if (list.insertBefore(fresh, unrelated) !== null) { throw new Error('inserting before a non-child must return null'); } \
         if (list.insertBefore(123, null) !== null) { throw new Error('insertBefore(123) must return null'); } \
         if (list.children.length !== 1 || list.children[0].getAttribute('id') !== 'child') { throw new Error('list children must stay intact'); } \
         if (other.children.length !== 1 || other.children[0].getAttribute('id') !== 'unrelated') { throw new Error('other children must stay intact'); } \
         if (fresh.parentElement !== null) { throw new Error('fresh must stay detached'); } \
         fresh.remove(); \
         if (fresh.parentElement !== null) { throw new Error('fresh must stay detached after remove()'); }",
    );
    assert!(
        result.is_ok(),
        "invalid insertBefore/remove guards must hold without error, got {result:?}"
    );
    // Rust-side proof the tree is intact.
    let list = doc.get_element_by_id("list").expect("list node exists");
    let child = doc.get_element_by_id("child").expect("child node exists");
    assert_eq!(
        doc.get(list).children,
        vec![child],
        "list must still have exactly one child after the failed inserts"
    );
}

#[test]
fn element_clone_node_and_replace_child_update_dom_structure() {
    let mut doc = doc_with(
        "<html><body><div id=\"list\"><span id=\"first\">One</span><div id=\"orig\" class=\"card\"><span id=\"inner\">Hello</span></div><span id=\"last\">Three</span></div></body></html>",
    );
    // The original #orig id is captured before the script runs:
    // after the replacement, `get_element_by_id("orig")` finds
    // the connected deep copy instead (same id attribute), while
    // the original is detached.
    let list = doc.get_element_by_id("list").expect("list node exists");
    let orig = doc.get_element_by_id("orig").expect("orig node exists");
    let first = doc.get_element_by_id("first").expect("first node exists");
    let last = doc.get_element_by_id("last").expect("last node exists");
    let mut js = JsRuntime::new(100_000);
    // Script 1 — clone creation and detached checks (Task 29,
    // Option (b), Gemini 2026-12-11 11:48 WIB): `cloneNode(false)`
    // is a detached copy that keeps the class attribute;
    // `cloneNode(true)` copies the subtree, proven here via
    // `getText()` (no connectedness gate) instead of the gated
    // `children` accessor. The deep clone is stashed on
    // `globalThis` so the second script can reach it — detached
    // nodes are unreachable from the document, and
    // `eval_script` shares one persistent Boa context, so
    // `globalThis` properties survive across calls. Cloning
    // alone must not mark the DOM dirty.
    let mutated1 = js
        .eval_script(
            &mut doc,
            "let list = document.getElementById('list'); \
             let orig = document.getElementById('orig'); \
             let shallow = orig.cloneNode(false); \
             if (shallow === null) { throw new Error('shallow clone must not be null'); } \
             if (shallow.parentElement !== null) { throw new Error('shallow clone must be detached'); } \
             if (shallow.getAttribute('class') !== 'card') { throw new Error('shallow clone must keep class card'); } \
             let deepCopy = orig.cloneNode(true); \
             if (deepCopy === null) { throw new Error('deep clone must not be null'); } \
             if (deepCopy.parentElement !== null) { throw new Error('deep clone must be detached'); } \
             if (deepCopy.getAttribute('class') !== 'card') { throw new Error('deep clone must keep class card'); } \
             if (deepCopy.getText() !== 'Hello') { throw new Error('deep clone text must be Hello'); } \
             globalThis.__deepCopy = deepCopy;",
        )
        .expect("cloneNode script must run");
    assert!(!mutated1, "cloneNode/getText must not report dom_mutated");
    // Rust-side child counts on the arena, BEFORE any `setText`
    // mutation (`set_text_content` appends a text child to the
    // clone). The two clones are the only detached nodes
    // carrying id "orig" — the original is still connected
    // under #list at this point. `children` is deliberately NOT
    // read through JS here: the Task 27 gate reports
    // `children.length === 0` for any detached node, so a
    // JS-side count would be vacuous for the shallow clone and
    // wrong for the deep one. The clones are told apart by
    // their text: only the deep clone carries "Hello".
    let clones: Vec<DomNodeId> = (0..doc.nodes.len())
        .map(DomNodeId)
        .filter(|&id| {
            doc.get(id).parent.is_none() && doc.get_attribute(id, "id").as_deref() == Some("orig")
        })
        .collect();
    assert_eq!(
        clones.len(),
        2,
        "exactly two detached clones of #orig must exist"
    );
    for &clone in &clones {
        match doc.inner_text(clone).as_str() {
            "Hello" => assert_eq!(
                doc.get(clone).children.len(),
                1,
                "deep clone must have exactly 1 child"
            ),
            "" => assert_eq!(
                doc.get(clone).children.len(),
                0,
                "shallow clone must have no children"
            ),
            other => panic!("unexpected detached clone text: {other:?}"),
        }
    }
    // Script 2 — mutate the clone's text and swap it in:
    // changing the deep copy via `setText` must leave #orig
    // untouched (independence), and `replaceChild` returns the
    // detached original with the deep copy exactly between
    // #first and #last (Task 29). Bindings are renamed
    // (`list2`, `orig2`, `deep2`): top-level `let` bindings
    // persist in the shared Boa global lexical environment
    // across `eval_script` calls, so redeclaring `list` /
    // `orig` / `deepCopy` here is a SyntaxError.
    let mutated = js
        .eval_script(
            &mut doc,
            "let list2 = document.getElementById('list'); \
             let orig2 = document.getElementById('orig'); \
             let deep2 = globalThis.__deepCopy; \
             if (deep2 === undefined || deep2 === null) { throw new Error('deep clone must survive on globalThis'); } \
             deep2.setText('Changed'); \
             if (orig2.getText() !== 'Hello') { throw new Error('changing the clone must not change #orig'); } \
             const replaced = list2.replaceChild(deep2, orig2); \
             if (replaced === null) { throw new Error('replaceChild must return the replaced node'); } \
             if (replaced.getAttribute('id') !== 'orig') { throw new Error('replaced must be #orig'); } \
             if (replaced.parentElement !== null) { throw new Error('replaced #orig must be detached'); } \
             if (list2.children.length !== 3) { throw new Error('list must still have 3 children'); } \
             if (list2.children[0].getAttribute('id') !== 'first') { throw new Error('children[0] must be #first'); } \
             if (list2.children[1].getAttribute('id') !== 'orig') { throw new Error('children[1] must be the deep copy'); } \
             if (list2.children[2].getAttribute('id') !== 'last') { throw new Error('children[2] must be #last'); }",
        )
        .expect("cloneNode/replaceChild script must run");
    assert!(mutated, "cloneNode/replaceChild must report dom_mutated");
    // Rust-side proof of the final order: first, deep copy, last;
    // the original #orig is detached. `get_element_by_id("orig")`
    // now resolves to the connected deep copy (same id attribute).
    let deep_copy = doc.get_element_by_id("orig").expect("deep copy exists");
    assert_ne!(
        deep_copy, orig,
        "deep copy must be a different node than #orig"
    );
    assert_eq!(
        doc.get(list).children,
        vec![first, deep_copy, last],
        "final child order must be first, deep copy, last"
    );
    assert_eq!(
        doc.get(orig).parent,
        None,
        "original #orig must be detached"
    );
}

#[test]
fn element_replace_child_and_clone_node_enforce_guards() {
    let mut doc = doc_with(
        "<html><body><div id=\"list\"><span id=\"child\">C</span></div>\
         <div id=\"outer\"><div id=\"mid\"><span id=\"leaf\">L</span></div></div>\
         <div id=\"other\"><span id=\"unrelated\">U</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Cycle and reference guards must return null without
    // mutating; a non-handle argument must return null without
    // error; replacing a node with itself is a safe no-op that
    // returns the node (Task 29).
    let result = js.eval_script(
        &mut doc,
        "let list = document.getElementById('list'); \
         let child = document.getElementById('child'); \
         let outer = document.getElementById('outer'); \
         let mid = document.getElementById('mid'); \
         let leaf = document.getElementById('leaf'); \
         let other = document.getElementById('other'); \
         let unrelated = document.getElementById('unrelated'); \
         if (child.replaceChild(list, child) !== null) { throw new Error('replacing with an ancestor must return null'); } \
         if (list.replaceChild(list, child) !== null) { throw new Error('replacing with self must return null'); } \
         if (mid.replaceChild(outer, leaf) !== null) { throw new Error('replacing with an ancestor of the parent must return null'); } \
         let fresh = document.createElement('span'); \
         fresh.setAttribute('id', 'fresh'); \
         if (list.replaceChild(fresh, unrelated) !== null) { throw new Error('replacing a non-child must return null'); } \
         if (list.replaceChild(123, child) !== null) { throw new Error('replaceChild(123, child) must return null'); } \
         if (list.replaceChild(fresh, 123) !== null) { throw new Error('replaceChild(fresh, 123) must return null'); } \
         let selfReplaced = list.replaceChild(child, child); \
         if (selfReplaced === null || selfReplaced.getAttribute('id') !== 'child') { throw new Error('replacing a node with itself must return the node'); } \
         if (list.children.length !== 1 || list.children[0].getAttribute('id') !== 'child') { throw new Error('list children must stay intact'); } \
         if (mid.children.length !== 1 || mid.children[0].getAttribute('id') !== 'leaf') { throw new Error('mid children must stay intact'); } \
         if (other.children.length !== 1 || other.children[0].getAttribute('id') !== 'unrelated') { throw new Error('other children must stay intact'); } \
         if (fresh.parentElement !== null) { throw new Error('fresh must stay detached'); }",
    );
    assert!(
        result.is_ok(),
        "invalid replaceChild guards must hold without error, got {result:?}"
    );
    // `orig.cloneNode()` with no argument is a safe shallow clone
    // and does not mark the DOM dirty (Task 29).
    let mutated = js
        .eval_script(
            &mut doc,
            "let orig = document.getElementById('child'); \
             let copy = orig.cloneNode(); \
             if (copy === null) { throw new Error('cloneNode() must not be null'); } \
             if (copy.parentElement !== null) { throw new Error('cloneNode() must be detached'); } \
             if (copy.children.length !== 0) { throw new Error('cloneNode() with no argument must be shallow'); }",
        )
        .expect("cloneNode() script must run");
    assert!(!mutated, "cloneNode() must not report dom_mutated");
    // Rust-side proof the tree is intact.
    let list = doc.get_element_by_id("list").expect("list node exists");
    let child = doc.get_element_by_id("child").expect("child node exists");
    assert_eq!(
        doc.get(list).children,
        vec![child],
        "list must still have exactly one child after the failed replacements"
    );
}

#[test]
fn element_has_remove_attribute_and_tag_name_work_accurately() {
    let mut doc = doc_with(
        "<html><body><div id=\"wrap\"><button id=\"btn\" data-role=\"primary\">Click</button></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `tagName` is ASCII-uppercase; `hasAttribute` sees present
    // and missing attributes; removing an existing attribute on
    // a connected element marks the DOM dirty (Task 30).
    let mutated = js
        .eval_script(
            &mut doc,
            "let wrap = document.getElementById('wrap'); \
             let btn = document.getElementById('btn'); \
             if (wrap.tagName !== 'DIV') { throw new Error('wrap.tagName must be DIV'); } \
             if (btn.tagName !== 'BUTTON') { throw new Error('btn.tagName must be BUTTON'); } \
             if (btn.hasAttribute('data-role') !== true) { throw new Error('btn must have data-role'); } \
             if (btn.hasAttribute('data-missing') !== false) { throw new Error('btn must not have data-missing'); } \
             btn.removeAttribute('data-role'); \
             if (btn.hasAttribute('data-role') !== false) { throw new Error('data-role must be gone after removeAttribute'); } \
             if (btn.getAttribute('data-role') !== null) { throw new Error('getAttribute(data-role) must be null after removeAttribute'); }",
        )
        .expect("hasAttribute/removeAttribute/tagName script must run");
    assert!(
        mutated,
        "removeAttribute on a connected element must report dom_mutated"
    );
    // Removing an attribute that does not exist is a safe no-op
    // that must not mark the DOM dirty (separate eval: the flag
    // resets per call, Task 29; binding renamed to `btn2`
    // because top-level `let` bindings persist across
    // `eval_script` calls).
    let mutated = js
        .eval_script(
            &mut doc,
            "let btn2 = document.getElementById('btn'); \
             btn2.removeAttribute('data-missing'); \
             if (btn2.hasAttribute('data-missing') !== false) { throw new Error('btn must still not have data-missing'); }",
        )
        .expect("removeAttribute of a missing attribute must run");
    assert!(
        !mutated,
        "removing a non-existent attribute must not report dom_mutated"
    );
    // Rust-side proof the attribute is really gone.
    let btn = doc.get_element_by_id("btn").expect("btn node exists");
    assert_eq!(
        doc.get_attribute(btn, "data-role"),
        None,
        "data-role must be removed from #btn"
    );
}

#[test]
fn element_attribute_helpers_handle_invalid_args_and_detached_nodes() {
    let mut doc = doc_with(
        "<html><body><div id=\"wrap\"><button id=\"btn\" data-role=\"primary\">Click</button></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments are safe no-ops: non-string and missing
    // names read as `false` for `hasAttribute` and do nothing
    // for `removeAttribute` (Task 30).
    let result = js.eval_script(
        &mut doc,
        "let btn = document.getElementById('btn'); \
         if (btn.hasAttribute(123) !== false) { throw new Error('hasAttribute(123) must be false'); } \
         if (btn.hasAttribute() !== false) { throw new Error('hasAttribute() must be false'); } \
         btn.removeAttribute(123); \
         btn.removeAttribute(); \
         if (btn.hasAttribute('data-role') !== true) { throw new Error('data-role must survive invalid removeAttribute calls'); }",
    );
    assert!(
        result.is_ok(),
        "invalid hasAttribute/removeAttribute args must not error, got {result:?}"
    );
    // A detached element still exposes `tagName` /
    // `hasAttribute` (consistent with `getAttribute`). The
    // ghost is created and given its attribute in this eval and
    // stashed on `globalThis` so the removal can run in a
    // separate eval: `setAttribute` marks the DOM dirty
    // unconditionally (pre-existing binding behaviour), so the
    // `dom_mutated == false` check for the detached removal
    // below only reads cleanly in its own eval (the flag resets
    // per call, Task 29).
    js.eval_script(
        &mut doc,
        "let ghost = document.createElement('section'); \
         ghost.setAttribute('data-temp', '1'); \
         if (ghost.tagName !== 'SECTION') { throw new Error('ghost.tagName must be SECTION'); } \
         if (ghost.hasAttribute('data-temp') !== true) { throw new Error('ghost must have data-temp'); } \
         globalThis.__ghost = ghost;",
    )
    .expect("detached element attribute script must run");
    // Removing the attribute on the detached element must not
    // mark the DOM dirty — it is not connected, so no `DomEpoch`
    // may be raised (Task 30).
    let mutated = js
        .eval_script(
            &mut doc,
            "let ghost2 = globalThis.__ghost; \
             ghost2.removeAttribute('data-temp'); \
             if (ghost2.hasAttribute('data-temp') !== false) { throw new Error('data-temp must be gone after removeAttribute'); }",
        )
        .expect("detached removeAttribute script must run");
    assert!(
        !mutated,
        "removing an attribute on a detached element must not report dom_mutated"
    );
}

#[test]
fn element_contains_and_boundary_children_resolve_correctly() {
    let mut doc = doc_with(
        "<html><body><div id=\"outer\">lead<section id=\"mid\"><button id=\"btn\">Go</button></section><p id=\"tail\">End</p>trail</div><div id=\"sibling\">Other</div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Boundary children skip the "lead" and "trail" text nodes;
    // `contains` is reflexive, reaches deep descendants, and
    // is one-directional across subtrees (Task 31).
    js.eval_script(
        &mut doc,
        "let outer = document.getElementById('outer'); \
         let mid = document.getElementById('mid'); \
         let btn = document.getElementById('btn'); \
         let sibling = document.getElementById('sibling'); \
         if (outer.firstElementChild.getAttribute('id') !== 'mid') { throw new Error('outer.firstElementChild must be mid'); } \
         if (outer.lastElementChild.getAttribute('id') !== 'tail') { throw new Error('outer.lastElementChild must be tail'); } \
         if (sibling.firstElementChild !== null) { throw new Error('sibling.firstElementChild must be null'); } \
         if (sibling.lastElementChild !== null) { throw new Error('sibling.lastElementChild must be null'); } \
         if (outer.contains(outer) !== true) { throw new Error('outer must contain itself'); } \
         if (outer.contains(mid) !== true) { throw new Error('outer must contain mid'); } \
         if (outer.contains(btn) !== true) { throw new Error('outer must contain btn'); } \
         if (mid.contains(outer) !== false) { throw new Error('mid must not contain outer'); } \
         if (outer.contains(sibling) !== false) { throw new Error('outer must not contain sibling'); }",
    )
    .expect("contains/boundary children script must run");
}

#[test]
fn element_contains_and_boundary_children_handle_invalid_and_detached() {
    let mut doc = doc_with(
        "<html><body><div id=\"outer\"><section id=\"mid\"></section></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments are safe `false` results, never an
    // error (Task 31).
    let result = js.eval_script(
        &mut doc,
        "let outer = document.getElementById('outer'); \
         if (outer.contains(null) !== false) { throw new Error('contains(null) must be false'); } \
         if (outer.contains(undefined) !== false) { throw new Error('contains(undefined) must be false'); } \
         if (outer.contains(123) !== false) { throw new Error('contains(123) must be false'); } \
         if (outer.contains() !== false) { throw new Error('contains() must be false'); }",
    );
    assert!(
        result.is_ok(),
        "invalid contains args must not error, got {result:?}"
    );
    // A detached subtree stays gated on connectedness: its
    // boundary children read as `null` and it contains nothing
    // — not even itself — and no connected element contains it
    // (Task 27 `is_connected` contract, Task 31).
    js.eval_script(
        &mut doc,
        "let ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         let kid = document.createElement('span'); \
         kid.setAttribute('id', 'kid'); \
         ghost.appendChild(kid); \
         if (ghost.firstElementChild !== null) { throw new Error('detached firstElementChild must be null'); } \
         if (ghost.lastElementChild !== null) { throw new Error('detached lastElementChild must be null'); } \
         if (ghost.contains(ghost) !== false) { throw new Error('detached ghost must not contain itself'); } \
         if (ghost.contains(kid) !== false) { throw new Error('detached ghost must not contain kid'); } \
         let outer2 = document.getElementById('outer'); \
         if (outer2.contains(ghost) !== false) { throw new Error('outer must not contain detached ghost'); }",
    )
    .expect("detached contains script must run");
}

#[test]
fn deep_clone_preserves_sibling_order_with_nested_content() {
    // PR #8 review (Dot, P2): the deep-clone walk pushed clones
    // onto the destination children list while iterating the
    // source children in reverse, reversing sibling order. The
    // clone must keep source order for mixed text/element
    // children and nested content.
    let mut doc = doc_with(
        "<html><body><div id=\"host\"></div><div id=\"orig\"><span id=\"a\">A</span>mid<div id=\"b\"><span id=\"b1\">B1</span><span id=\"b2\">B2</span></div><span id=\"c\">C</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "let host = document.getElementById('host'); \
         let orig = document.getElementById('orig'); \
         let copy = orig.cloneNode(true); \
         if (copy === null) { throw new Error('deep clone must not be null'); } \
         host.appendChild(copy); \
         if (copy.children.length !== 3) { throw new Error('clone must have 3 element children'); } \
         if (copy.children[0].getAttribute('id') !== 'a') { throw new Error('clone children[0] must be a'); } \
         if (copy.children[1].getAttribute('id') !== 'b') { throw new Error('clone children[1] must be b'); } \
         if (copy.children[2].getAttribute('id') !== 'c') { throw new Error('clone children[2] must be c'); } \
         if (copy.children[1].children.length !== 2) { throw new Error('cloned b must have 2 children'); } \
         if (copy.children[1].children[0].getAttribute('id') !== 'b1') { throw new Error('cloned b children[0] must be b1'); } \
         if (copy.children[1].children[1].getAttribute('id') !== 'b2') { throw new Error('cloned b children[1] must be b2'); } \
         if (copy.getText() !== orig.getText()) { throw new Error('clone text order must match source'); }",
    )
    .expect("deep clone order script must run");
}

#[test]
fn structural_noop_insert_and_replace_do_not_mark_dom_dirty() {
    // PR #8 review (Dot, P3): inserting a node before itself and
    // replacing a child with itself are successful no-ops in the
    // dom helpers; the JS bindings must not mark the DOM dirty
    // for them, so the DomEpoch does not advance. Real mutations
    // in the same shape still mark dirty.
    let mut doc = doc_with(
        "<html><body><div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let noop_insert = js
        .eval_script(
            &mut doc,
            "let list = document.getElementById('list'); \
             let a = document.getElementById('a'); \
             let returned = list.insertBefore(a, a); \
             if (returned === null) { throw new Error('insertBefore(a, a) must succeed'); } \
             if (list.children.length !== 2) { throw new Error('no-op insert must keep 2 children'); } \
             if (list.children[0].getAttribute('id') !== 'a') { throw new Error('children[0] must stay a'); }",
        )
        .expect("no-op insertBefore script must run");
    assert!(
        !noop_insert,
        "insertBefore(node, node) must not report dom_mutated"
    );
    let noop_replace = js
        .eval_script(
            &mut doc,
            "let list2 = document.getElementById('list'); \
             let b2 = document.getElementById('b'); \
             let replaced = list2.replaceChild(b2, b2); \
             if (replaced === null) { throw new Error('replaceChild(b, b) must succeed'); } \
             if (list2.children.length !== 2) { throw new Error('no-op replace must keep 2 children'); } \
             if (list2.children[1].getAttribute('id') !== 'b') { throw new Error('children[1] must stay b'); }",
        )
        .expect("no-op replaceChild script must run");
    assert!(
        !noop_replace,
        "replaceChild(node, node) must not report dom_mutated"
    );
    let real = js
        .eval_script(
            &mut doc,
            "let list3 = document.getElementById('list'); \
             let a3 = document.getElementById('a'); \
             let b3 = document.getElementById('b'); \
             list3.insertBefore(b3, a3); \
             if (list3.children[0].getAttribute('id') !== 'b') { throw new Error('real move must put b first'); }",
        )
        .expect("real insertBefore script must run");
    assert!(real, "a real insertBefore move must report dom_mutated");
}

#[test]
fn element_id_classname_and_textcontent_read_and_write_live() {
    let mut doc = doc_with(
        "<html><body><div id=\"box\" class=\"card\"><p id=\"msg\">Initial</p></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Initial reads: a missing attribute reads as "" per the
    // DOM spec; writes go through the properties and are
    // visible via `getAttribute` and `getElementById` (Task 32).
    let mutated = js
        .eval_script(
            &mut doc,
            "let box = document.getElementById('box'); \
             let msg = document.getElementById('msg'); \
             if (box.id !== 'box') { throw new Error('box.id must be box'); } \
             if (box.className !== 'card') { throw new Error('box.className must be card'); } \
             if (msg.className !== '') { throw new Error('msg.className must be empty'); } \
             if (msg.textContent !== 'Initial') { throw new Error('msg.textContent must be Initial'); } \
             box.id = 'panel'; \
             box.className = 'card active'; \
             msg.textContent = 'Updated'; \
             if (box.id !== 'panel') { throw new Error('box.id must re-read as panel'); } \
             if (box.className !== 'card active') { throw new Error('box.className must re-read as card active'); } \
             if (msg.textContent !== 'Updated') { throw new Error('msg.textContent must re-read as Updated'); } \
             if (box.getAttribute('id') !== 'panel') { throw new Error('getAttribute id must be panel'); } \
             if (box.getAttribute('class') !== 'card active') { throw new Error('getAttribute class must be card active'); } \
             if (document.getElementById('panel') === null) { throw new Error('getElementById(panel) must resolve'); } \
             if (document.getElementById('panel').className !== 'card active') { throw new Error('getElementById(panel) must return the renamed box'); } \
             if (document.getElementById('box') !== null) { throw new Error('old id box must no longer resolve'); }",
        )
        .expect("id/className/textContent script must run");
    assert!(mutated, "accessor writes must report dom_mutated");
    // Same-value writes in a separate eval are no-ops and must
    // not mark the DOM dirty (Task 32). `box2` is re-fetched by
    // the new id, since `box.id` is now 'panel'; bindings are
    // renamed because top-level `let` persists across
    // `eval_script` calls (Tasks 29-31).
    let mutated = js
        .eval_script(
            &mut doc,
            "let box2 = document.getElementById('panel'); \
             let msg2 = document.getElementById('msg'); \
             box2.id = 'panel'; \
             box2.className = 'card active'; \
             msg2.textContent = 'Updated';",
        )
        .expect("same-value accessor script must run");
    assert!(!mutated, "same-value writes must not mark dom_mutated");
}

#[test]
fn element_property_accessors_handle_invalid_and_detached_mutations() {
    let mut doc = doc_with(
        "<html><body><div id=\"box\" class=\"card\"><p id=\"msg\">Initial</p></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Non-string assignments are safe no-ops: old values stay
    // intact and the DOM is not marked dirty (Task 32).
    let mutated = js
        .eval_script(
            &mut doc,
            "let box = document.getElementById('box'); \
             let msg = document.getElementById('msg'); \
             box.id = 123; \
             box.className = null; \
             msg.textContent = 456; \
             if (box.id !== 'box') { throw new Error('box.id must stay box'); } \
             if (box.className !== 'card') { throw new Error('box.className must stay card'); } \
             if (msg.textContent !== 'Initial') { throw new Error('msg.textContent must stay Initial'); }",
        )
        .expect("invalid accessor script must run");
    assert!(!mutated, "non-string writes must not mark dom_mutated");
    // Accessors work on detached elements too, but mutations
    // there never mark the DOM dirty (Task 32). The creation
    // and the writes run in separate evals: `createElement`
    // marks the DOM dirty unconditionally (pre-existing binding
    // behaviour, like `setAttribute` in the Task 30 judgement
    // call), so creating the ghost in the same eval would read
    // `true` from the creation alone. The ghost is stashed on
    // `globalThis.__ghost` (Task 29 pattern) and written in
    // the next eval (`ghost2`, renamed because top-level `let`
    // bindings persist across `eval_script` calls).
    js.eval_script(
        &mut doc,
        "let ghost = document.createElement('div'); \
         globalThis.__ghost = ghost;",
    )
    .expect("create detached ghost script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "let ghost2 = globalThis.__ghost; \
             ghost2.id = 'ghost'; \
             ghost2.className = 'hidden'; \
             ghost2.textContent = 'Shadow'; \
             if (ghost2.id !== 'ghost') { throw new Error('ghost.id must be ghost'); } \
             if (ghost2.className !== 'hidden') { throw new Error('ghost.className must be hidden'); } \
             if (ghost2.textContent !== 'Shadow') { throw new Error('ghost.textContent must be Shadow'); }",
        )
        .expect("detached accessor script must run");
    assert!(!mutated, "detached writes must not mark dom_mutated");
}

#[test]
fn element_value_and_checked_read_and_write_live() {
    let mut doc = doc_with(
        "<html><body><input id=\"name\" type=\"text\" value=\"Alice\"><input id=\"agree\" type=\"checkbox\"></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Initial reads come from the `value` attribute and the
    // checkbox state parsed by `dom_css` (Task 33); writes go
    // through the properties and re-read live.
    let mutated = js
        .eval_script(
            &mut doc,
            "let name = document.getElementById('name'); \
             let agree = document.getElementById('agree'); \
             if (name.value !== 'Alice') { throw new Error('name.value must be Alice'); } \
             if (agree.checked !== false) { throw new Error('agree.checked must be false'); } \
             name.value = 'Bob'; \
             agree.checked = true; \
             if (name.value !== 'Bob') { throw new Error('name.value must re-read as Bob'); } \
             if (agree.checked !== true) { throw new Error('agree.checked must re-read as true'); }",
        )
        .expect("value/checked script must run");
    assert!(mutated, "accessor writes must report dom_mutated");
    // Same-value writes in a separate eval are no-ops and must
    // not mark the DOM dirty (Task 33). `name2` / `agree2` are
    // re-fetches with renamed bindings because top-level `let`
    // persists across `eval_script` calls (Tasks 29-32).
    let mutated = js
        .eval_script(
            &mut doc,
            "let name2 = document.getElementById('name'); \
             let agree2 = document.getElementById('agree'); \
             name2.value = 'Bob'; \
             agree2.checked = true;",
        )
        .expect("same-value accessor script must run");
    assert!(!mutated, "same-value writes must not mark dom_mutated");
}

#[test]
fn element_value_and_checked_handle_invalid_and_detached_mutations() {
    let mut doc = doc_with(
        "<html><body><input id=\"name\" type=\"text\" value=\"Alice\"><input id=\"agree\" type=\"checkbox\"></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Non-string `value` and non-boolean `checked`
    // assignments are safe no-ops: old values stay intact and
    // the DOM is not marked dirty (Task 33).
    let mutated = js
        .eval_script(
            &mut doc,
            "let name = document.getElementById('name'); \
             let agree = document.getElementById('agree'); \
             name.value = 123; \
             name.value = null; \
             agree.checked = 'yes'; \
             agree.checked = 1; \
             if (name.value !== 'Alice') { throw new Error('name.value must stay Alice'); } \
             if (agree.checked !== false) { throw new Error('agree.checked must stay false'); }",
        )
        .expect("invalid accessor script must run");
    assert!(!mutated, "invalid writes must not mark dom_mutated");
    // Accessors work on detached elements too, but mutations
    // there never mark the DOM dirty (Task 33). The creation
    // and the writes run in separate evals: `createElement`
    // marks the DOM dirty unconditionally (pre-existing binding
    // behaviour, Tasks 30/32), so creating the ghost in the
    // same eval would read `true` from the creation alone. The
    // ghost is stashed on `globalThis.__ghost` (Task 29
    // pattern) and written in the next eval (`ghost2`,
    // renamed because top-level `let` bindings persist across
    // `eval_script` calls).
    js.eval_script(
        &mut doc,
        "let ghost = document.createElement('input'); \
         globalThis.__ghost = ghost;",
    )
    .expect("create detached ghost script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "let ghost2 = globalThis.__ghost; \
             ghost2.value = 'Hidden'; \
             ghost2.checked = true; \
             if (ghost2.value !== 'Hidden') { throw new Error('ghost.value must be Hidden'); } \
             if (ghost2.checked !== true) { throw new Error('ghost.checked must be true'); }",
        )
        .expect("detached accessor script must run");
    assert!(!mutated, "detached writes must not mark dom_mutated");
}

#[test]
fn document_root_accessors_and_child_element_count_resolve_live() {
    let mut doc = doc_with(
        "<html><body><div id=\"wrap\">lead<span id=\"a\">A</span> mid <span id=\"b\">B</span></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // `documentElement` is the <html> element and `body` is
    // the <body> element; `childElementCount` skips the "lead"
    // and " mid " text nodes, and re-reads live after an
    // append (Task 34). The brief's DOM snippet omits the
    // <html><body> wrappers that `parse_simple_html` requires
    // (it never synthesizes them), so they are included here.
    js.eval_script(
        &mut doc,
        "let wrap = document.getElementById('wrap'); \
         if (document.documentElement === null) { throw new Error('documentElement must not be null'); } \
         if (document.documentElement.tagName !== 'HTML') { throw new Error('documentElement.tagName must be HTML'); } \
         if (document.body === null) { throw new Error('document.body must not be null'); } \
         if (document.body.tagName !== 'BODY') { throw new Error('document.body.tagName must be BODY'); } \
         if (document.body.contains(wrap) !== true) { throw new Error('body must contain wrap'); } \
         if (wrap.childElementCount !== 2) { throw new Error('wrap.childElementCount must be 2'); } \
         let c = document.createElement('p'); \
         c.setAttribute('id', 'c'); \
         c.setText('C'); \
         wrap.appendChild(c); \
         if (wrap.childElementCount !== 3) { throw new Error('wrap.childElementCount must be 3 after append'); }",
    )
    .expect("document root accessors script must run");
}

#[test]
fn element_child_element_count_returns_zero_when_detached_or_empty() {
    let mut doc = doc_with("<html><body><p id=\"empty\">Just text</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // A connected element with only a text node has no element
    // children, and merely reading the document root accessors
    // never marks the DOM dirty (Task 34).
    let mutated = js
        .eval_script(
            &mut doc,
            "let empty = document.getElementById('empty'); \
             if (empty.childElementCount !== 0) { throw new Error('empty.childElementCount must be 0'); } \
             if (document.documentElement === null) { throw new Error('documentElement must not be null'); } \
             if (document.body === null) { throw new Error('document.body must not be null'); }",
        )
        .expect("read-only root accessors script must run");
    assert!(
        !mutated,
        "reading documentElement/body must not mark dom_mutated"
    );
    // A detached subtree stays gated on connectedness: a ghost
    // with an appended kid still counts 0 element children
    // (Task 27 `is_connected` contract, Task 34).
    js.eval_script(
        &mut doc,
        "let ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         let kid = document.createElement('span'); \
         kid.setAttribute('id', 'kid'); \
         ghost.appendChild(kid); \
         if (ghost.childElementCount !== 0) { throw new Error('detached ghost.childElementCount must be 0'); }",
    )
    .expect("detached childElementCount script must run");
}

#[test]
fn document_head_and_title_read_and_write_live() {
    let mut doc =
        doc_with("<html><head><title>Initial</title></head><body><p id=\"p\">Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // `head` is the <head> element and `title` reads the
    // <title> text; writing `title` updates it live and marks
    // the DOM dirty (Task 35). The parsed title text lives in
    // the `Document::title` field, not a text node, so the
    // initial read exercises the `document_title` fallback.
    let mutated = js
        .eval_script(
            &mut doc,
            "if (document.head === null) { throw new Error('document.head must not be null'); } \
             if (document.head.tagName !== 'HEAD') { throw new Error('document.head.tagName must be HEAD'); } \
             if (document.title !== 'Initial') { throw new Error('document.title must be Initial'); } \
             document.title = 'Updated'; \
             if (document.title !== 'Updated') { throw new Error('document.title must be Updated after write'); }",
        )
        .expect("document head/title script must run");
    assert!(mutated, "title write must report dom_mutated");
    // A same-value write in a separate eval is a no-op: the
    // change-detection in `set_document_title` returns false.
    let mutated = js
        .eval_script(&mut doc, "document.title = 'Updated';")
        .expect("same-value title write must run");
    assert!(!mutated, "same-value title write must not mark dom_mutated");
}

#[test]
fn document_title_creates_missing_title_and_ignores_invalid_args() {
    let mut doc = doc_with("<html><head></head><body><p>Body</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // No <title> yet: the title reads empty, the head has no
    // element children, and non-string writes are safe no-ops
    // (Task 35).
    let mutated = js
        .eval_script(
            &mut doc,
            "if (document.title !== '') { throw new Error('document.title must be empty without a title element'); } \
             if (document.head.childElementCount !== 0) { throw new Error('document.head.childElementCount must be 0'); } \
             document.title = 123; \
             document.title = null; \
             if (document.title !== '') { throw new Error('invalid title writes must be no-ops'); } \
             if (document.head.childElementCount !== 0) { throw new Error('invalid title writes must not create a title element'); }",
        )
        .expect("invalid title writes script must run");
    assert!(!mutated, "invalid title writes must not mark dom_mutated");
    // In the next eval, a valid write creates a <title> under
    // <head>: the title reads back and the head gains one
    // element child (Task 35).
    let mutated = js
        .eval_script(
            &mut doc,
            "document.title = 'Created'; \
             if (document.title !== 'Created') { throw new Error('document.title must be Created'); } \
             if (document.head.childElementCount !== 1) { throw new Error('document.head.childElementCount must be 1 after creating the title'); }",
        )
        .expect("title creation script must run");
    assert!(
        mutated,
        "creating the missing title must report dom_mutated"
    );
}

#[test]
fn get_elements_by_tag_and_class_resolve_document_and_subtree() {
    let mut doc = doc_with(
        "<html><body><div id=\"a\" class=\"box primary\"><span id=\"s1\" class=\"item active\">1</span><span id=\"s2\" class=\"item\">2</span></div><div id=\"b\" class=\"box\"><p id=\"p1\" class=\"item active\">3</p></div></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    // Tag queries resolve in document order, case-insensitively
    // ('SPAN' matches the lowercase-stored tag), '*' counts
    // every element node (8: html, head, body, div#a, span#s1,
    // span#s2, div#b, p#p1 — the implicit <head> is present
    // since the PR #71 html5ever parser; the old hand parser
    // never synthesized it and this count was 7), and subtree
    // queries never include the element itself; class queries
    // match all tokens (Task 36). All reads: DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const a = document.getElementById('a'); \
             const b = document.getElementById('b'); \
             const spans = document.getElementsByTagName('span'); \
             if (spans.length !== 2) { throw new Error('getElementsByTagName(span) must find 2, got ' + spans.length); } \
             if (spans[0].id !== 's1' || spans[1].id !== 's2') { throw new Error('getElementsByTagName(span) must be s1, s2 in order'); } \
             const spansUpper = document.getElementsByTagName('SPAN'); \
             if (spansUpper.length !== 2 || spansUpper[0].id !== 's1' || spansUpper[1].id !== 's2') { throw new Error('getElementsByTagName(SPAN) must match case-insensitively in order s1, s2'); } \
             if (document.getElementsByTagName('*').length !== 8) { throw new Error('getElementsByTagName(*) must find 8 element nodes'); } \
             if (a.getElementsByTagName('span').length !== 2) { throw new Error('a.getElementsByTagName(span) must find 2'); } \
             if (b.getElementsByTagName('span').length !== 0) { throw new Error('b.getElementsByTagName(span) must find 0'); } \
             if (a.getElementsByTagName('div').length !== 0) { throw new Error('a.getElementsByTagName(div) must not include a itself'); } \
             const active = document.getElementsByClassName('item active'); \
             if (active.length !== 2 || active[0].id !== 's1' || active[1].id !== 'p1') { throw new Error('getElementsByClassName(item active) must be s1, p1 in order'); } \
             const aActive = a.getElementsByClassName('item active'); \
             if (aActive.length !== 1 || aActive[0].id !== 's1') { throw new Error('a.getElementsByClassName(item active) must be s1 only'); } \
             const boxes = document.getElementsByClassName('box'); \
             if (boxes.length !== 2 || boxes[0].id !== 'a' || boxes[1].id !== 'b') { throw new Error('getElementsByClassName(box) must be a, b in order'); }",
        )
        .expect("tag/class query script must run");
    assert!(!mutated, "tag/class queries must not mark dom_mutated");
}

#[test]
fn get_elements_by_tag_and_class_handle_invalid_and_detached() {
    let mut doc = doc_with("<html><body><p>Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Invalid/empty arguments are empty arrays, never an
    // error or a coercion (Task 36).
    let mutated = js
        .eval_script(
            &mut doc,
            "if (document.getElementsByTagName(123).length !== 0) { throw new Error('non-string tag must be an empty array'); } \
             if (document.getElementsByTagName('').length !== 0) { throw new Error('empty tag must be an empty array'); } \
             if (document.getElementsByClassName(null).length !== 0) { throw new Error('null classNames must be an empty array'); } \
             if (document.getElementsByClassName('   ').length !== 0) { throw new Error('whitespace-only classNames must be an empty array'); }",
        )
        .expect("invalid tag/class script must run");
    assert!(
        !mutated,
        "invalid tag/class queries must not mark dom_mutated"
    );
    // Detached subtree: a ghost div with a span child is
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern); the queries run in
    // the next eval, so the ghost handle is re-fetched under
    // a distinct name (top-level `let`/`const` bindings
    // persist across evals).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const kid = document.createElement('span'); \
         kid.setAttribute('class', 'item'); \
         kid.setText('x'); \
         ghost.appendChild(kid); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             if (ghost2.getElementsByTagName('span').length !== 0) { throw new Error('detached ghost.getElementsByTagName(span) must be empty'); } \
             if (ghost2.getElementsByClassName('item').length !== 0) { throw new Error('detached ghost.getElementsByClassName(item) must be empty'); }",
        )
        .expect("detached ghost query script must run");
    assert!(!mutated, "detached ghost queries must not mark dom_mutated");
}

#[test]
fn document_title_cleared_via_text_content_does_not_resurrect_old_title() {
    // PR #33 review P2: clearing the live <title> element's
    // text must clear `document.title` too — the cached
    // `Document::title` field must not resurrect the old value.
    let mut doc =
        doc_with("<html><head><title>Initial</title></head><body><p>Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "if (document.title !== 'Initial') { throw new Error('document.title must start as Initial'); } \
         document.title = 'Updated'; \
         if (document.title !== 'Updated') { throw new Error('document.title must be Updated after write'); } \
         const titleEl = document.getElementsByTagName('title')[0]; \
         if (!titleEl) { throw new Error('title element must exist'); } \
         titleEl.textContent = ''; \
         if (document.title !== '') { throw new Error('document.title must stay cleared, got: ' + document.title); } \
         if (document.getTitle() !== '') { throw new Error('getTitle must stay cleared, got: ' + document.getTitle()); } \
         document.setTitle('Legacy'); \
         if (document.title !== 'Legacy') { throw new Error('document.title must track setTitle, got: ' + document.title); }",
    )
    .expect("cleared title script must run");
}

#[test]
fn detached_title_edit_does_not_change_document_title() {
    // PR #33 follow-up review P2: editing a detached <title>
    // element must not overwrite the active document's title
    // state or suppress the parsed-title fallback.
    let mut doc = doc_with("<html><head><title>Parsed</title></head><body><p>Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "if (document.title !== 'Parsed') { throw new Error('document.title must start as Parsed'); } \
         const ghost = document.createElement('title'); \
         ghost.textContent = 'Ghost'; \
         if (document.title !== 'Parsed') { throw new Error('detached title edit must not change document.title, got: ' + document.title); } \
         if (document.getTitle() !== 'Parsed') { throw new Error('detached title edit must not change getTitle, got: ' + document.getTitle()); } \
         const ghost2 = document.createElement('title'); \
         ghost2.textContent = ''; \
         if (document.title !== 'Parsed') { throw new Error('clearing a detached title must not clear document.title, got: ' + document.title); }",
    )
    .expect("detached title script must run");
}

#[test]
fn parsed_title_cleared_directly_via_text_content() {
    // PR #33 follow-up review 2 P2: clearing the untouched
    // parsed <title> through its textContent setter must clear
    // document.title — the setter's no-op check must compare
    // against the effective title, not the (empty) inner_text
    // of a not-yet-materialized parsed title.
    let mut doc = doc_with("<html><head><title>Parsed</title></head><body><p>Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "if (document.title !== 'Parsed') { throw new Error('document.title must start as Parsed'); } \
             const titleEl = document.getElementsByTagName('title')[0]; \
             titleEl.textContent = ''; \
             if (document.title !== '') { throw new Error('document.title must be cleared, got: ' + document.title); } \
             if (document.getTitle() !== '') { throw new Error('getTitle must be cleared, got: ' + document.getTitle()); }",
        )
        .expect("parsed title clear script must run");
    assert!(mutated, "clearing the parsed title must mark dom_mutated");
}

#[test]
fn element_toggle_attribute_and_get_attribute_names_work_accurately() {
    let mut doc = doc_with("<div id=\"card\" data-open=\"\">Hi</div>");
    let mut js = JsRuntime::new(100_000);
    // Read-only eval: the attribute names are sorted
    // ('data-open' < 'id') and reading never marks the DOM
    // dirty (Task 37).
    let mutated = js
        .eval_script(
            &mut doc,
            "const card = document.getElementById('card'); \
             const names = card.getAttributeNames(); \
             if (names.length !== 2 || names[0] !== 'data-open' || names[1] !== 'id') { throw new Error('getAttributeNames() must be [data-open, id] in order, got ' + names.join(',')); }",
        )
        .expect("getAttributeNames read script must run");
    assert!(!mutated, "getAttributeNames read must not mark dom_mutated");
    // Toggle without force flips presence: 'data-open' is
    // removed, 'hidden' is added with the empty value; the
    // name list follows the change and the DOM is dirty.
    // `card` (a top-level `const`) persists across evals.
    let mutated = js
        .eval_script(
            &mut doc,
            "if (card.toggleAttribute('data-open') !== false) { throw new Error('toggling present data-open must return false'); } \
             if (card.hasAttribute('data-open') !== false) { throw new Error('data-open must be gone after the toggle'); } \
             if (card.toggleAttribute('hidden') !== true) { throw new Error('toggling absent hidden must return true'); } \
             if (card.getAttribute('hidden') !== '') { throw new Error('toggled-in hidden must have the empty value'); } \
             const names2 = card.getAttributeNames(); \
             if (names2.length !== 2 || names2[0] !== 'hidden' || names2[1] !== 'id') { throw new Error('getAttributeNames() must be [hidden, id] after the toggles, got ' + names2.join(',')); }",
        )
        .expect("toggleAttribute script must run");
    assert!(
        mutated,
        "toggling attributes on a connected element must mark dom_mutated"
    );
    // Force no-ops: forcing 'hidden' on (already present)
    // and 'data-open' off (already absent) change nothing,
    // so the DOM stays clean. `card2` is a re-fetch under a
    // distinct name (top-level bindings persist across
    // evals).
    let mutated = js
        .eval_script(
            &mut doc,
            "const card2 = document.getElementById('card'); \
             if (card2.toggleAttribute('hidden', true) !== true) { throw new Error('forcing present hidden on must return true'); } \
             if (card2.toggleAttribute('data-open', false) !== false) { throw new Error('forcing absent data-open off must return false'); }",
        )
        .expect("force no-op script must run");
    assert!(!mutated, "force no-op toggles must not mark dom_mutated");
    // Forcing 'hidden' off removes it and marks the DOM
    // dirty again.
    let mutated = js
        .eval_script(
            &mut doc,
            "const card3 = document.getElementById('card'); \
             if (card3.toggleAttribute('hidden', false) !== false) { throw new Error('forcing present hidden off must return false'); } \
             if (card3.hasAttribute('hidden') !== false) { throw new Error('hidden must be gone after forcing it off'); }",
        )
        .expect("force removal script must run");
    assert!(mutated, "forcing hidden off must mark dom_mutated");
}

#[test]
fn element_toggle_attribute_handles_invalid_args_and_detached_nodes() {
    let mut doc = doc_with("<div id=\"card\">Hi</div>");
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments are safe no-ops returning `false`,
    // never an error, a coercion, or a dirty mark (Task 37).
    let mutated = js
        .eval_script(
            &mut doc,
            "const card = document.getElementById('card'); \
             if (card.toggleAttribute(123) !== false) { throw new Error('non-string toggleAttribute must return false'); } \
             if (card.toggleAttribute('') !== false) { throw new Error('empty toggleAttribute must return false'); } \
             if (card.toggleAttribute() !== false) { throw new Error('missing toggleAttribute argument must return false'); }",
        )
        .expect("invalid toggleAttribute script must run");
    assert!(
        !mutated,
        "invalid toggleAttribute calls must not mark dom_mutated"
    );
    // Detached element: a ghost button is created in one
    // eval and stashed on `globalThis` (Tasks 30/32
    // split-eval pattern); the toggles run in the next eval,
    // so the handle is re-fetched under a distinct name.
    // Toggling works on the detached node, but — because it
    // is not connected — never marks the DOM dirty.
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('button'); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             if (ghost2.toggleAttribute('disabled') !== true) { throw new Error('toggling absent disabled on the detached ghost must return true'); } \
             const ghostNames = ghost2.getAttributeNames(); \
             if (ghostNames.length !== 1 || ghostNames[0] !== 'disabled') { throw new Error('detached ghost getAttributeNames() must be [disabled], got ' + ghostNames.join(',')); } \
             if (ghost2.toggleAttribute('disabled') !== false) { throw new Error('toggling present disabled on the detached ghost must return false'); }",
        )
        .expect("detached ghost toggle script must run");
    assert!(
        !mutated,
        "toggles on a detached element must not mark dom_mutated"
    );
}

#[test]
fn element_before_and_after_insert_and_move_siblings() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"mid\">Mid</span></div>");
    let mut js = JsRuntime::new(100_000);
    // `before` inserts just before the target and `after`
    // just after it: [mid] -> [first, mid] -> [first, mid,
    // last]. Each insertion marks the DOM dirty (Task 38).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const mid = document.getElementById('mid'); \
             const first = document.createElement('span'); \
             first.setAttribute('id', 'first'); first.textContent = 'First'; \
             mid.before(first); \
             const kids1 = list.children; \
             if (kids1.length !== 2 || kids1[0].getAttribute('id') !== 'first' || kids1[1].getAttribute('id') !== 'mid') { throw new Error('mid.before(first) must give [first, mid]'); } \
             const last = document.createElement('span'); \
             last.setAttribute('id', 'last'); last.textContent = 'Last'; \
             mid.after(last); \
             const kids2 = list.children; \
             if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'first' || kids2[1].getAttribute('id') !== 'mid' || kids2[2].getAttribute('id') !== 'last') { throw new Error('mid.after(last) must give [first, mid, last]'); }",
        )
        .expect("before/after insert script must run");
    assert!(
        mutated,
        "before/after inserts on connected elements must mark dom_mutated"
    );
    // Moving `last` before `first` is a move, not a copy:
    // [first, mid, last] -> [last, first, mid] with the
    // child count still 3. The handles are re-fetched under
    // distinct names (top-level bindings persist across
    // evals).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list2 = document.getElementById('list'); \
             const first2 = document.getElementById('first'); \
             const last2 = document.getElementById('last'); \
             first2.before(last2); \
             const kids3 = list2.children; \
             if (kids3.length !== 3 || kids3[0].getAttribute('id') !== 'last' || kids3[1].getAttribute('id') !== 'first' || kids3[2].getAttribute('id') !== 'mid') { throw new Error('first.before(last) must move last to [last, first, mid]'); }",
        )
        .expect("before move script must run");
    assert!(mutated, "moving a sibling must mark dom_mutated");
}

#[test]
fn element_before_and_after_enforce_guards_and_detached_noop() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"mid\">Mid</span></div>");
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments, self-insertion, and inserting an
    // ancestor are all safe no-ops: the tree stays [mid]
    // and the DOM stays clean (Task 38).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const mid = document.getElementById('mid'); \
             mid.before(123); \
             mid.after(null); \
             mid.before(mid); \
             mid.after(mid); \
             mid.before(list); \
             const kids = list.children; \
             if (kids.length !== 1 || kids[0].getAttribute('id') !== 'mid') { throw new Error('guard no-ops must leave [mid] intact'); }",
        )
        .expect("before/after guard script must run");
    assert!(
        !mutated,
        "before/after guard no-ops must not mark dom_mutated"
    );
    // Detached elements: a ghost div and an extra span are
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern); the before/after
    // calls run in the next eval under distinct names.
    // `ghost2` has no parent, so both calls are safe no-ops
    // and never mark the DOM dirty.
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const extra = document.createElement('span'); \
         extra.setAttribute('id', 'extra'); \
         globalThis.__ghost = ghost; \
         globalThis.__extra = extra;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             const extra2 = globalThis.__extra; \
             ghost2.before(extra2); \
             ghost2.after(extra2);",
        )
        .expect("detached ghost before/after script must run");
    assert!(
        !mutated,
        "before/after on a detached element must not mark dom_mutated"
    );
}

#[test]
fn element_prepend_and_replace_with_update_dom_order() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"b\">B</span><span id=\"c\">C</span></div>");
    let mut js = JsRuntime::new(100_000);
    // `prepend` inserts at the front and moves an existing
    // child without duplicating it: [b, c] -> [a, b, c] ->
    // [c, a, b]. `replaceWith` swaps an element in place:
    // [c, a, b] -> [c, x, b] with `a` detached. Each
    // mutation marks the DOM dirty (Task 39).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const a = document.createElement('span'); \
             a.setAttribute('id', 'a'); a.textContent = 'A'; \
             list.prepend(a); \
             const kids1 = list.children; \
             if (kids1.length !== 3 || kids1[0].getAttribute('id') !== 'a' || kids1[1].getAttribute('id') !== 'b' || kids1[2].getAttribute('id') !== 'c') { throw new Error('list.prepend(a) must give [a, b, c]'); } \
             const c = document.getElementById('c'); \
             list.prepend(c); \
             const kids2 = list.children; \
             if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'c' || kids2[1].getAttribute('id') !== 'a' || kids2[2].getAttribute('id') !== 'b') { throw new Error('list.prepend(c) must move c to [c, a, b]'); } \
             const x = document.createElement('span'); \
             x.setAttribute('id', 'x'); x.textContent = 'X'; \
             a.replaceWith(x); \
             const kids3 = list.children; \
             if (kids3.length !== 3 || kids3[0].getAttribute('id') !== 'c' || kids3[1].getAttribute('id') !== 'x' || kids3[2].getAttribute('id') !== 'b') { throw new Error('a.replaceWith(x) must give [c, x, b]'); } \
             if (a.parentElement !== null) { throw new Error('replaced a must be detached (parentElement null)'); } \
             if (x.parentElement.getAttribute('id') !== 'list') { throw new Error('x parentElement must be list'); }",
        )
        .expect("prepend/replaceWith order script must run");
    assert!(
        mutated,
        "prepend/replaceWith on connected elements must mark dom_mutated"
    );
    // No-ops in a separate eval (handles re-fetched under
    // distinct names, top-level bindings persist across
    // evals): `c2` is already first, so `list2.prepend(c2)`
    // changes nothing, and `x2` replacing itself is a safe
    // self no-op. The DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const list2 = document.getElementById('list'); \
             const c2 = document.getElementById('c'); \
             const x2 = document.getElementById('x'); \
             list2.prepend(c2); \
             x2.replaceWith(x2); \
             const kids4 = list2.children; \
             if (kids4.length !== 3 || kids4[0].getAttribute('id') !== 'c' || kids4[1].getAttribute('id') !== 'x' || kids4[2].getAttribute('id') !== 'b') { throw new Error('prepend/replaceWith no-ops must leave [c, x, b] intact'); }",
        )
        .expect("prepend/replaceWith no-op script must run");
    assert!(
        !mutated,
        "prepend/replaceWith no-ops must not mark dom_mutated"
    );
}

#[test]
fn element_prepend_and_replace_with_enforce_guards_and_detached_noop() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"b\">B</span></div>");
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments, self-insertion, and inserting or
    // replacing with an ancestor are all safe no-ops: the
    // tree stays [b] and the DOM stays clean (Task 39).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const b = document.getElementById('b'); \
             list.prepend(123); \
             list.prepend(list); \
             b.prepend(list); \
             b.replaceWith(null); \
             b.replaceWith(list); \
             const kids = list.children; \
             if (kids.length !== 1 || kids[0].getAttribute('id') !== 'b') { throw new Error('guard no-ops must leave [b] intact'); }",
        )
        .expect("prepend/replaceWith guard script must run");
    assert!(
        !mutated,
        "prepend/replaceWith guard no-ops must not mark dom_mutated"
    );
    // Detached elements: a ghost div and an extra span are
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern); the calls run in the
    // next eval under distinct names. `ghost2` has no parent,
    // so `replaceWith` is a safe no-op; `prepend` succeeds
    // inside the detached subtree (extra becomes ghost's
    // child) but, because ghost is not connected, neither
    // call marks the DOM dirty.
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const extra = document.createElement('span'); \
         extra.setAttribute('id', 'extra'); \
         globalThis.__ghost = ghost; \
         globalThis.__extra = extra;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             const extra2 = globalThis.__extra; \
             ghost2.replaceWith(extra2); \
             ghost2.prepend(extra2);",
        )
        .expect("detached ghost prepend/replaceWith script must run");
    assert!(
        !mutated,
        "prepend/replaceWith on detached elements must not mark dom_mutated"
    );
    // The detached prepend really attached extra under ghost:
    // `children` / `parentElement` are gated by connectedness
    // (Task 27), so they read empty while detached — attach
    // ghost to the connected list in a final eval and the
    // subtree becomes observable as [extra].
    let mutated = js
        .eval_script(
            &mut doc,
            "const list2 = document.getElementById('list'); \
             const ghost3 = globalThis.__ghost; \
             list2.appendChild(ghost3); \
             const gkids = ghost3.children; \
             if (gkids.length !== 1 || gkids[0].getAttribute('id') !== 'extra') { throw new Error('detached ghost.prepend(extra) must leave ghost with [extra] once attached'); }",
        )
        .expect("detached ghost attach script must run");
    assert!(
        mutated,
        "attaching the ghost to the connected list must mark dom_mutated"
    );
}

#[test]
fn element_append_and_replace_children_update_dom_order() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>");
    let mut js = JsRuntime::new(100_000);
    // `append` adds at the end and moves an existing child
    // without duplicating it: [a, b] -> [a, b, c] -> [b, c,
    // a]. `replaceChildren` swaps the whole child list for
    // one new element: [b, c, a] -> [solo] with a, b, and c
    // all detached. Each mutation marks the DOM dirty
    // (Task 40).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const a = document.getElementById('a'); \
             const b = document.getElementById('b'); \
             const c = document.createElement('span'); \
             c.setAttribute('id', 'c'); c.textContent = 'C'; \
             list.append(c); \
             const kids1 = list.children; \
             if (kids1.length !== 3 || kids1[0].getAttribute('id') !== 'a' || kids1[1].getAttribute('id') !== 'b' || kids1[2].getAttribute('id') !== 'c') { throw new Error('list.append(c) must give [a, b, c]'); } \
             list.append(a); \
             const kids2 = list.children; \
             if (kids2.length !== 3 || kids2[0].getAttribute('id') !== 'b' || kids2[1].getAttribute('id') !== 'c' || kids2[2].getAttribute('id') !== 'a') { throw new Error('list.append(a) must move a to [b, c, a]'); } \
             const solo = document.createElement('span'); \
             solo.setAttribute('id', 'solo'); solo.textContent = 'Solo'; \
             list.replaceChildren(solo); \
             const kids3 = list.children; \
             if (kids3.length !== 1 || kids3[0].getAttribute('id') !== 'solo') { throw new Error('list.replaceChildren(solo) must give [solo]'); } \
             if (a.parentElement !== null || b.parentElement !== null || c.parentElement !== null) { throw new Error('replaced a, b, c must all be detached (parentElement null)'); }",
        )
        .expect("append/replaceChildren order script must run");
    assert!(
        mutated,
        "append/replaceChildren on connected elements must mark dom_mutated"
    );
    // No-ops in a separate eval (handles re-fetched under
    // distinct names, top-level bindings persist across
    // evals): `solo2` is already last, so `list2.append
    // (solo2)` changes nothing, and it is already the only
    // child, so `list2.replaceChildren(solo2)` is a safe
    // no-op too. The DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const list2 = document.getElementById('list'); \
             const solo2 = document.getElementById('solo'); \
             list2.append(solo2); \
             list2.replaceChildren(solo2); \
             const kids4 = list2.children; \
             if (kids4.length !== 1 || kids4[0].getAttribute('id') !== 'solo') { throw new Error('append/replaceChildren no-ops must leave [solo] intact'); }",
        )
        .expect("append/replaceChildren no-op script must run");
    assert!(
        !mutated,
        "append/replaceChildren no-ops must not mark dom_mutated"
    );
    // Emptying with no argument in a further eval:
    // `list3.replaceChildren()` clears [solo] and detaches
    // it, so the DOM is dirty.
    let mutated = js
        .eval_script(
            &mut doc,
            "const list3 = document.getElementById('list'); \
             const solo3 = document.getElementById('solo'); \
             list3.replaceChildren(); \
             if (list3.childElementCount !== 0) { throw new Error('list.replaceChildren() must empty the list'); } \
             if (solo3.parentElement !== null) { throw new Error('emptied solo must be detached (parentElement null)'); }",
        )
        .expect("replaceChildren() empty script must run");
    assert!(
        mutated,
        "replaceChildren() on a non-empty list must mark dom_mutated"
    );
    // Emptying an already-empty container is a no-op.
    let mutated = js
        .eval_script(
            &mut doc,
            "const list4 = document.getElementById('list'); \
             list4.replaceChildren(); \
             if (list4.childElementCount !== 0) { throw new Error('replaceChildren() on an empty list must stay empty'); }",
        )
        .expect("replaceChildren() empty no-op script must run");
    assert!(
        !mutated,
        "replaceChildren() on an empty list must not mark dom_mutated"
    );
}

#[test]
fn element_append_and_replace_children_enforce_guards_and_detached_noop() {
    let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>");
    let mut js = JsRuntime::new(100_000);
    // Invalid arguments, self-insertion, and inserting or
    // replacing with an ancestor are all safe no-ops: the
    // tree stays [a, b] and the DOM stays clean (Task 40).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list = document.getElementById('list'); \
             const a = document.getElementById('a'); \
             list.append(123); \
             list.append(list); \
             a.append(list); \
             list.replaceChildren(null); \
             list.replaceChildren(123); \
             a.replaceChildren(list); \
             const kids = list.children; \
             if (kids.length !== 2 || kids[0].getAttribute('id') !== 'a' || kids[1].getAttribute('id') !== 'b') { throw new Error('guard no-ops must leave [a, b] intact'); }",
        )
        .expect("append/replaceChildren guard script must run");
    assert!(
        !mutated,
        "append/replaceChildren guard no-ops must not mark dom_mutated"
    );
    // Detached elements: a ghost div and an extra span are
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern); the calls run in the
    // next eval under distinct names. `ghost2.append(extra2)`
    // succeeds inside the detached subtree (extra becomes
    // ghost's child) and `ghost2.replaceChildren()` empties
    // it again — but because ghost is not connected, neither
    // call marks the DOM dirty.
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const extra = document.createElement('span'); \
         extra.setAttribute('id', 'extra'); \
         globalThis.__ghost = ghost; \
         globalThis.__extra = extra;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             const extra2 = globalThis.__extra; \
             ghost2.append(extra2); \
             ghost2.replaceChildren();",
        )
        .expect("detached ghost append/replaceChildren script must run");
    assert!(
        !mutated,
        "append/replaceChildren on detached elements must not mark dom_mutated"
    );
    // The detached append really attached extra under ghost
    // and the detached replaceChildren really emptied it:
    // `children` / `parentElement` are gated by connectedness
    // (Task 27), so they read empty while detached — attach
    // ghost to the connected list in a final eval and the
    // subtree becomes observable as [] (Task 39 pattern).
    let mutated = js
        .eval_script(
            &mut doc,
            "const list2 = document.getElementById('list'); \
             const ghost3 = globalThis.__ghost; \
             list2.appendChild(ghost3); \
             const gkids = ghost3.children; \
             if (gkids.length !== 0) { throw new Error('detached ghost.replaceChildren() must leave ghost with no children once attached'); }",
        )
        .expect("detached ghost attach script must run");
    assert!(
        mutated,
        "attaching the ghost to the connected list must mark dom_mutated"
    );
}

#[test]
fn moving_connected_node_into_detached_subtree_marks_dom_dirty() {
    // PR #43 review P2: the modern mutation bindings checked
    // only the destination's connectivity, so moving a
    // connected node into a detached container changed the
    // live tree without marking the DOM dirty. Each binding
    // must mark dirty when either side affects the live tree,
    // while detached-to-detached moves stay clean.
    let cases: [(&str, &str); 6] = [
        // (setup eval, move eval)
        (
            "const g = document.createElement('div'); globalThis.__g = g;",
            "const g2 = globalThis.__g; \
             g2.append(document.getElementById('a'));",
        ),
        (
            "const g = document.createElement('div'); globalThis.__g = g;",
            "const g2 = globalThis.__g; \
             g2.prepend(document.getElementById('a'));",
        ),
        (
            "const g = document.createElement('div'); \
             const anchor = document.createElement('span'); \
             g.appendChild(anchor); globalThis.__anchor = anchor;",
            "const anchor2 = globalThis.__anchor; \
             anchor2.before(document.getElementById('a'));",
        ),
        (
            "const g = document.createElement('div'); \
             const anchor = document.createElement('span'); \
             g.appendChild(anchor); globalThis.__anchor = anchor;",
            "const anchor2 = globalThis.__anchor; \
             anchor2.after(document.getElementById('a'));",
        ),
        (
            "const g = document.createElement('div'); \
             const anchor = document.createElement('span'); \
             g.appendChild(anchor); globalThis.__anchor = anchor;",
            "const anchor2 = globalThis.__anchor; \
             anchor2.replaceWith(document.getElementById('a'));",
        ),
        (
            "const g = document.createElement('div'); globalThis.__g = g;",
            "const g2 = globalThis.__g; \
             g2.replaceChildren(document.getElementById('a'));",
        ),
    ];
    for (setup, mv) in cases {
        let mut doc =
            doc_with("<div id=\"list\"><span id=\"a\">A</span><span id=\"b\">B</span></div>");
        let mut js = JsRuntime::new(100_000);
        js.eval_script(&mut doc, setup)
            .expect("detached setup script must run");
        let mutated = js
            .eval_script(&mut doc, mv)
            .expect("connected-to-detached move script must run");
        assert!(
            mutated,
            "moving a connected node into a detached subtree must mark dom_mutated: {mv}"
        );
        // The live tree really lost #a.
        let mutated = js
            .eval_script(
                &mut doc,
                "if (document.getElementById('a') !== null) { throw new Error('moved node must leave the live tree'); }",
            )
            .expect("live tree check script must run");
        assert!(!mutated, "read-only check must not mark dom_mutated");
    }
    // Detached-to-detached stays clean.
    let mut doc = doc_with("<div id=\"list\"><span id=\"a\">A</span></div>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "const g = document.createElement('div'); \
         const extra = document.createElement('span'); \
         globalThis.__g = g; globalThis.__extra = extra;",
    )
    .expect("detached setup script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const g2 = globalThis.__g; \
             g2.append(globalThis.__extra);",
        )
        .expect("detached-to-detached move script must run");
    assert!(
        !mutated,
        "detached-to-detached move must not mark dom_mutated"
    );
}

#[test]
fn element_insert_adjacent_element_and_has_attributes_work_accurately() {
    let mut doc =
        doc_with("<div id=\"wrap\"><div id=\"box\"><span id=\"mid\">Mid</span></div></div>");
    let mut js = JsRuntime::new(100_000);
    // `hasAttributes()` reflects attribute presence on
    // connected and detached elements, and the four
    // `insertAdjacentElement` positions (two of them
    // mixed-case, proving the ASCII case-insensitive match)
    // place elements exactly where the standard API says,
    // each returning the inserted element's handle. The
    // creation/setAttribute calls mark the DOM dirty
    // unconditionally (Tasks 29–37), so this eval is dirty
    // by construction (Task 41).
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             const box = document.getElementById('box'); \
             if (box.hasAttributes() !== true) { throw new Error('box must have attributes (id)'); } \
             const plain = document.createElement('span'); \
             if (plain.hasAttributes() !== false) { throw new Error('plain span must have no attributes'); } \
             plain.setAttribute('data-k', '1'); \
             if (plain.hasAttributes() !== true) { throw new Error('plain must have attributes after setAttribute'); } \
             const pre = document.createElement('span'); \
             pre.setAttribute('id', 'pre'); pre.textContent = 'Pre'; \
             const first = document.createElement('span'); \
             first.setAttribute('id', 'first'); first.textContent = 'First'; \
             const last = document.createElement('span'); \
             last.setAttribute('id', 'last'); last.textContent = 'Last'; \
             const post = document.createElement('span'); \
             post.setAttribute('id', 'post'); post.textContent = 'Post'; \
             const rPre = box.insertAdjacentElement('beforebegin', pre); \
             if (rPre === null || rPre.getAttribute('id') !== 'pre') { throw new Error('beforebegin must return the pre handle'); } \
             const rFirst = box.insertAdjacentElement('AFTERBEGIN', first); \
             if (rFirst === null || rFirst.getAttribute('id') !== 'first') { throw new Error('AFTERBEGIN must return the first handle'); } \
             const rLast = box.insertAdjacentElement('beforeend', last); \
             if (rLast === null || rLast.getAttribute('id') !== 'last') { throw new Error('beforeend must return the last handle'); } \
             const rPost = box.insertAdjacentElement('AfterEnd', post); \
             if (rPost === null || rPost.getAttribute('id') !== 'post') { throw new Error('AfterEnd must return the post handle'); } \
             const wkids = wrap.children; \
             if (wkids.length !== 3 || wkids[0].getAttribute('id') !== 'pre' || wkids[1].getAttribute('id') !== 'box' || wkids[2].getAttribute('id') !== 'post') { throw new Error('wrap.children must be [pre, box, post]'); } \
             const bkids = box.children; \
             if (bkids.length !== 3 || bkids[0].getAttribute('id') !== 'first' || bkids[1].getAttribute('id') !== 'mid' || bkids[2].getAttribute('id') !== 'last') { throw new Error('box.children must be [first, mid, last]'); }",
        )
        .expect("insertAdjacentElement/hasAttributes script must run");
    assert!(
        mutated,
        "insertAdjacentElement on connected elements must mark dom_mutated"
    );
}

#[test]
fn element_insert_adjacent_element_enforces_guards_and_detached_behavior() {
    let mut doc =
        doc_with("<div id=\"wrap\"><div id=\"box\"><span id=\"mid\">Mid</span></div></div>");
    let mut js = JsRuntime::new(100_000);
    // The guard eval must not create anything itself:
    // `createElement` marks the DOM dirty unconditionally
    // (Tasks 29–37), so the `extra` handle is created in
    // this setup eval and stashed on `globalThis`.
    js.eval_script(
        &mut doc,
        "const guardExtra = document.createElement('span'); \
         guardExtra.setAttribute('id', 'extra'); \
         globalThis.__guardExtra = guardExtra;",
    )
    .expect("guard extra creation script must run");
    // Invalid positions, non-string arguments, self
    // insertion, and inserting an ancestor are all safe
    // no-ops returning null: the tree stays [box] / [mid]
    // and the DOM stays clean (Task 41).
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             const box = document.getElementById('box'); \
             const mid = document.getElementById('mid'); \
             const extra2 = globalThis.__guardExtra; \
             if (box.insertAdjacentElement('invalid', extra2) !== null) { throw new Error('invalid position must return null'); } \
             if (box.insertAdjacentElement(123, extra2) !== null) { throw new Error('non-string position must return null'); } \
             if (box.insertAdjacentElement('beforeend', 123) !== null) { throw new Error('non-handle element must return null'); } \
             if (box.insertAdjacentElement('afterbegin', box) !== null) { throw new Error('self insertion must return null'); } \
             if (mid.insertAdjacentElement('beforeend', box) !== null) { throw new Error('ancestor insertion must return null'); } \
             const wkids = wrap.children; \
             if (wkids.length !== 1 || wkids[0].getAttribute('id') !== 'box') { throw new Error('guard no-ops must leave wrap [box] intact'); } \
             const bkids = box.children; \
             if (bkids.length !== 1 || bkids[0].getAttribute('id') !== 'mid') { throw new Error('guard no-ops must leave box [mid] intact'); }",
        )
        .expect("insertAdjacentElement guard script must run");
    assert!(
        !mutated,
        "insertAdjacentElement guard no-ops must not mark dom_mutated"
    );
    // Detached elements: a ghost div (with an id, so
    // `hasAttributes()` is true) and a plain span (no
    // attributes) are created in one eval and stashed on
    // `globalThis` (Tasks 30/32 split-eval pattern).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const extra = document.createElement('span'); \
         globalThis.__ghost = ghost; \
         globalThis.__extra = extra;",
    )
    .expect("ghost creation script must run");
    // `beforebegin` on a parentless ghost returns null
    // (`insert_before_sibling` guard), while `beforeend`
    // succeeds inside the detached subtree and returns a
    // handle — but because ghost is not connected, neither
    // call marks the DOM dirty.
    // `extra3`, not `extra2`: top-level `const` bindings
    // persist across evals in the shared Boa global lexical
    // environment, and `extra2` was already declared in the
    // guard eval above — redeclaring it is a SyntaxError
    // (Tasks 29–40 pitfall).
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             const extra3 = globalThis.__extra; \
             if (ghost2.hasAttributes() !== true) { throw new Error('ghost must have attributes (id)'); } \
             if (extra3.hasAttributes() !== false) { throw new Error('plain extra must have no attributes'); } \
             if (ghost2.insertAdjacentElement('beforebegin', extra3) !== null) { throw new Error('beforebegin on a detached ghost must return null'); } \
             if (ghost2.insertAdjacentElement('beforeend', extra3) === null) { throw new Error('beforeend on a detached ghost must return a handle'); }",
        )
        .expect("detached ghost insertAdjacentElement script must run");
    assert!(
        !mutated,
        "insertAdjacentElement on detached elements must not mark dom_mutated"
    );
    // The detached `beforeend` really attached extra under
    // ghost: `children` / `parentElement` are gated by
    // connectedness (Task 27), so they read empty while
    // detached — attach ghost to the connected wrap in a
    // final eval and the subtree becomes observable as one
    // child (Task 39/40 pattern).
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap2 = document.getElementById('wrap'); \
             const ghost3 = globalThis.__ghost; \
             wrap2.appendChild(ghost3); \
             const gkids = ghost3.children; \
             if (gkids.length !== 1) { throw new Error('detached ghost insertAdjacentElement(beforeend) must leave ghost with one child once attached'); }",
        )
        .expect("detached ghost attach script must run");
    assert!(
        mutated,
        "attaching the ghost to the connected wrap must mark dom_mutated"
    );
}

#[test]
fn element_is_connected_node_type_and_node_name_track_lifecycle() {
    let mut doc = doc_with("<div id=\"wrap\"><button id=\"btn\">Go</button></div>");
    let mut js = JsRuntime::new(100_000);
    // Pure reads: the three accessors observe the live DOM
    // without mutating it — both elements are connected, and
    // `nodeName` reads the ASCII-uppercase tag (Task 42).
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             const btn = document.getElementById('btn'); \
             if (wrap.isConnected !== true) { throw new Error('wrap must be connected'); } \
             if (btn.isConnected !== true) { throw new Error('btn must be connected'); } \
             if (btn.nodeType !== 1) { throw new Error('btn.nodeType must be 1 (ELEMENT_NODE)'); } \
             if (btn.nodeName !== 'BUTTON') { throw new Error('btn.nodeName must be BUTTON'); } \
             if (wrap.nodeName !== 'DIV') { throw new Error('wrap.nodeName must be DIV'); }",
        )
        .expect("identity accessor read script must run");
    assert!(
        !mutated,
        "reading isConnected/nodeType/nodeName must not mark dom_mutated"
    );
    // Lifecycle: a created <span> starts detached, becomes
    // connected when appended, and detached again when
    // removed — `nodeType` / `nodeName` stay 1 / 'SPAN'
    // throughout. `appendChild` is the pre-existing binding
    // (Task 28), used here verbatim as the brief writes it;
    // `createElement` marks the DOM dirty unconditionally
    // (Tasks 29–37), so this eval is dirty by construction
    // (Task 42).
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap2 = document.getElementById('wrap'); \
             const dyn = document.createElement('span'); \
             dyn.setAttribute('id', 'dyn'); dyn.textContent = 'Hi'; \
             if (dyn.isConnected !== false) { throw new Error('created dyn must start detached'); } \
             if (dyn.nodeType !== 1) { throw new Error('dyn.nodeType must be 1 (ELEMENT_NODE)'); } \
             if (dyn.nodeName !== 'SPAN') { throw new Error('dyn.nodeName must be SPAN'); } \
             wrap2.appendChild(dyn); \
             if (dyn.isConnected !== true) { throw new Error('dyn must be connected after appendChild'); } \
             dyn.remove(); \
             if (dyn.isConnected !== false) { throw new Error('dyn must be detached after remove()'); } \
             if (dyn.nodeType !== 1) { throw new Error('dyn.nodeType must stay 1 after remove()'); } \
             if (dyn.nodeName !== 'SPAN') { throw new Error('dyn.nodeName must stay SPAN after remove()'); }",
        )
        .expect("identity accessor lifecycle script must run");
    assert!(
        mutated,
        "createElement/appendChild/remove() must mark dom_mutated"
    );
}

#[test]
fn element_identity_accessors_are_read_only_and_work_on_detached() {
    let mut doc = doc_with("<div id=\"wrap\"><button id=\"btn\">Go</button></div>");
    let mut js = JsRuntime::new(100_000);
    // A detached <section> is created in one eval and
    // stashed on `globalThis` (Tasks 30/32 split-eval
    // pattern).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('section'); \
         ghost.setAttribute('id', 'ghost'); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    // The accessors work on the detached ghost, and
    // non-strict assignments to the read-only accessors are
    // silently ignored by Boa (sloppy mode) without error:
    // the values stay `false` / `1` / `'SECTION'` and the
    // DOM stays clean (Task 42).
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             if (ghost2.isConnected !== false) { throw new Error('detached ghost must not be connected'); } \
             if (ghost2.nodeType !== 1) { throw new Error('ghost.nodeType must be 1 (ELEMENT_NODE)'); } \
             if (ghost2.nodeName !== 'SECTION') { throw new Error('ghost.nodeName must be SECTION'); } \
             ghost2.isConnected = true; \
             ghost2.nodeType = 9; \
             ghost2.nodeName = 'FAKE'; \
             if (ghost2.isConnected !== false) { throw new Error('isConnected assignment must be ignored (read-only)'); } \
             if (ghost2.nodeType !== 1) { throw new Error('nodeType assignment must be ignored (read-only)'); } \
             if (ghost2.nodeName !== 'SECTION') { throw new Error('nodeName assignment must be ignored (read-only)'); }",
        )
        .expect("detached identity accessor script must run");
    assert!(
        !mutated,
        "reading/writing identity accessors on a detached element must not mark dom_mutated"
    );
}

#[test]
fn element_focus_blur_and_document_active_element_track_state() {
    let mut doc =
        doc_with("<html><body><input id=\"first\" type=\"text\"><button id=\"second\">Go</button></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Initial read: nothing is focused yet, so the standard
    // DOM fallback applies and `document.activeElement` is
    // <body>; reading it never marks the DOM dirty (Task 43).
    let mutated = js
        .eval_script(
            &mut doc,
            "const ae = document.activeElement; \
             if (ae === null || ae.tagName !== 'BODY') { throw new Error('activeElement must start as BODY'); }",
        )
        .expect("activeElement initial read script must run");
    assert!(
        !mutated,
        "reading document.activeElement must not mark dom_mutated"
    );
    // `first.focus()` moves focus: `activeElement.id` is
    // 'first' and the DOM is dirty.
    let mutated = js
        .eval_script(
            &mut doc,
            "const first = document.getElementById('first'); \
             first.focus(); \
             if (document.activeElement.id !== 'first') { throw new Error('activeElement must be first after first.focus()'); }",
        )
        .expect("first.focus() script must run");
    assert!(mutated, "first.focus() must mark dom_mutated");
    // Re-focusing the already-focused element in a separate
    // eval is a no-op: focus does not move and the DOM stays
    // clean (Task 43).
    let mutated = js
        .eval_script(
            &mut doc,
            "const first2 = document.getElementById('first'); \
             first2.focus(); \
             if (document.activeElement.id !== 'first') { throw new Error('activeElement must stay first after a re-focus no-op'); }",
        )
        .expect("first re-focus script must run");
    assert!(
        !mutated,
        "re-focusing the already-focused element must not mark dom_mutated"
    );
    // Moving focus to #second: `activeElement.id` is
    // 'second' and the DOM is dirty.
    let mutated = js
        .eval_script(
            &mut doc,
            "const second2 = document.getElementById('second'); \
             second2.focus(); \
             if (document.activeElement.id !== 'second') { throw new Error('activeElement must be second after second.focus()'); }",
        )
        .expect("second.focus() script must run");
    assert!(mutated, "second.focus() must mark dom_mutated");
    // `second.blur()` drops focus: `activeElement` falls
    // back to <body> and the DOM is dirty.
    let mutated = js
        .eval_script(
            &mut doc,
            "const second3 = document.getElementById('second'); \
             second3.blur(); \
             if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must fall back to BODY after second.blur()'); }",
        )
        .expect("second.blur() script must run");
    assert!(mutated, "second.blur() must mark dom_mutated");
    // Blurring the already-blurred element in a separate
    // eval is a no-op: nothing changes and the DOM stays
    // clean (Task 43).
    let mutated = js
        .eval_script(
            &mut doc,
            "const second4 = document.getElementById('second'); \
             second4.blur(); \
             if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must stay BODY after a re-blur no-op'); }",
        )
        .expect("second re-blur script must run");
    assert!(
        !mutated,
        "re-blurring an unfocused element must not mark dom_mutated"
    );
}

#[test]
fn element_focus_and_blur_ignore_detached_and_non_focused_nodes() {
    let mut doc =
        doc_with("<html><body><input id=\"first\" type=\"text\"><button id=\"second\">Go</button></body></html>");
    let mut js = JsRuntime::new(100_000);
    // A detached <input> is created in one eval and stashed
    // on `globalThis` (Tasks 30/32 split-eval pattern).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('input'); \
         ghost.setAttribute('id', 'ghost'); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    // `focus()` and `blur()` on the detached ghost are both
    // safe no-ops: `activeElement` stays <body> (the
    // fallback) and the DOM stays clean (Task 43).
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             ghost2.focus(); \
             ghost2.blur(); \
             if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must stay BODY after detached focus/blur no-ops'); }",
        )
        .expect("detached ghost focus/blur script must run");
    assert!(
        !mutated,
        "focus()/blur() on a detached element must not mark dom_mutated"
    );
    // Removing the connected, focused element: `remove()`
    // detaches it but never clears its `focused` flag, yet
    // `activeElement` still falls back to <body> because
    // `active_element` checks `is_connected` first
    // (Task 43). Verified by reading `document.activeElement`
    // after the remove, in the same eval.
    let mutated = js
        .eval_script(
            &mut doc,
            "const first3 = document.getElementById('first'); \
             first3.focus(); \
             if (document.activeElement.id !== 'first') { throw new Error('activeElement must be first after first.focus()'); } \
             first3.remove(); \
             if (document.activeElement.tagName !== 'BODY') { throw new Error('activeElement must fall back to BODY after the focused element is removed'); }",
        )
        .expect("remove focused element script must run");
    assert!(
        mutated,
        "focus() + remove() on a connected element must mark dom_mutated"
    );
}

#[test]
fn element_class_list_add_remove_toggle_contains_work_accurately() {
    let mut doc = doc_with("<div id=\"box\" class=\"a b\"><span id=\"kid\">Kid</span></div>");
    let mut js = JsRuntime::new(100_000);
    // `classList` reads the live `class` attribute, and
    // `add` / `remove` / `toggle` rewrite it as
    // single-space-joined tokens (appended at the end, so
    // order is deterministic — but the assertions compare
    // sorted tokens anyway, as the brief suggests). The
    // mutations land on a connected element, so the eval
    // is dirty (Task 44).
    let mutated = js
        .eval_script(
            &mut doc,
            "const box = document.getElementById('box'); \
             if (box.classList.contains('a') !== true) { throw new Error('box must contain a'); } \
             if (box.classList.contains('b') !== true) { throw new Error('box must contain b'); } \
             if (box.classList.contains('c') !== false) { throw new Error('box must not contain c yet'); } \
             box.classList.add('c'); \
             if (box.classList.contains('c') !== true) { throw new Error('box must contain c after add'); } \
             if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,b,c') { throw new Error('class must hold tokens a, b, c after add'); } \
             box.classList.add('a'); \
             if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,b,c') { throw new Error('re-adding a must not change the class string'); } \
             box.classList.remove('b'); \
             if (box.classList.contains('b') !== false) { throw new Error('box must not contain b after remove'); } \
             if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,c') { throw new Error('class must hold tokens a, c after remove'); } \
             if (box.classList.toggle('d') !== true) { throw new Error('first toggle of d must return true (now present)'); } \
             if (box.classList.contains('d') !== true) { throw new Error('box must contain d after first toggle'); } \
             if (box.classList.toggle('d') !== false) { throw new Error('second toggle of d must return false (now absent)'); } \
             if (box.classList.contains('d') !== false) { throw new Error('box must not contain d after second toggle'); } \
             if (box.getAttribute('class').split(' ').sort().join(',') !== 'a,c') { throw new Error('class must hold tokens a, c after toggling d twice'); }",
        )
        .expect("classList accuracy script must run");
    assert!(
        mutated,
        "classList mutations on a connected element must mark dom_mutated"
    );
}

#[test]
fn element_class_list_enforces_guards_and_detached_behavior() {
    let mut doc = doc_with("<div id=\"wrap\"><div id=\"box\" class=\"a b\"></div></div>");
    let mut js = JsRuntime::new(100_000);
    // Invalid tokens (empty, or containing ASCII
    // whitespace) and non-string arguments are safe no-ops:
    // `toggle` returns false, `contains` returns false, the
    // `class` attribute stays exactly 'a b', and the DOM
    // stays clean (Task 44).
    let mutated = js
        .eval_script(
            &mut doc,
            "const box = document.getElementById('box'); \
             box.classList.add(''); \
             box.classList.add('x y'); \
             box.classList.add(123); \
             box.classList.remove(''); \
             if (box.classList.toggle('') !== false) { throw new Error('toggle of empty token must return false'); } \
             if (box.classList.toggle('x y') !== false) { throw new Error('toggle of whitespace token must return false'); } \
             if (box.classList.contains('') !== false) { throw new Error('contains of empty token must return false'); } \
             if (box.classList.contains(123) !== false) { throw new Error('contains of a non-string must return false'); } \
             if (box.getAttribute('class') !== 'a b') { throw new Error('invalid-token no-ops must leave class exactly a b'); }",
        )
        .expect("classList guard script must run");
    assert!(
        !mutated,
        "classList invalid-token no-ops must not mark dom_mutated"
    );
    // A detached ghost div (with an id and class g1) is
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         ghost.setAttribute('class', 'g1'); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    // `classList` works inside the detached subtree — `add`
    // really adds the token — but because ghost is not
    // connected, nothing marks the DOM dirty.
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             if (ghost2.classList.contains('g1') !== true) { throw new Error('detached ghost must contain g1'); } \
             ghost2.classList.add('g2'); \
             if (ghost2.classList.contains('g2') !== true) { throw new Error('detached add must make ghost contain g2'); } \
             if (ghost2.getAttribute('class').split(' ').sort().join(',') !== 'g1,g2') { throw new Error('detached class must hold tokens g1, g2'); }",
        )
        .expect("detached ghost classList script must run");
    assert!(
        !mutated,
        "classList mutations on a detached element must not mark dom_mutated"
    );
    // The detached `add` really mutated the ghost: attach
    // it to the connected wrap (Task 39/40 way) and read
    // its class back. That eval is dirty by construction
    // (connected append), so only the class is asserted.
    js.eval_script(
        &mut doc,
        "const wrap2 = document.getElementById('wrap'); \
         const ghost3 = globalThis.__ghost; \
         wrap2.appendChild(ghost3); \
         if (ghost3.getAttribute('class').split(' ').sort().join(',') !== 'g1,g2') { throw new Error('attached ghost class must still hold tokens g1, g2'); }",
    )
    .expect("attach ghost script must run");
}

#[test]
fn element_class_list_nonbreaking_space_token_round_trips() {
    // PR #44 review P2: a token containing a nonbreaking
    // space (U+00A0) is valid under ASCII-whitespace rules,
    // so add / contains / remove must all treat it as one
    // token (Unicode splitting would break the round trip).
    let mut doc = doc_with("<div id=\"box\" class=\"a\"></div>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "const box = document.getElementById('box'); \
             box.classList.add('x\u{00a0}y'); \
             if (box.classList.contains('x\u{00a0}y') !== true) { throw new Error('NBSP token must be found after add'); } \
             box.classList.remove('x\u{00a0}y'); \
             if (box.classList.contains('x\u{00a0}y') !== false) { throw new Error('NBSP token must be gone after remove'); } \
             if (box.getAttribute('class') !== 'a') { throw new Error('class must be back to a'); }",
        )
        .expect("NBSP classList script must run");
    assert!(mutated, "classList NBSP mutations must mark dom_mutated");
}

#[test]
fn element_first_child_last_child_next_sibling_previous_sibling_include_text_nodes() {
    let mut doc = doc_with("<div id=\"wrap\">Hello<span id=\"a\">A</span>World<b id=\"b\">B</b>!</div><div id=\"box\"><span id=\"s1\">x</span><span id=\"s2\">y</span></div>");
    let mut js = JsRuntime::new(100_000);
    // The accessors read the RAW children list, so text
    // nodes appear as siblings and boundary children
    // (Task 45) — unlike the Task 27/31 element-only
    // traversal. The DOM is written with no whitespace
    // between tags, and `parse_simple_html` drops
    // whitespace-only text chunks anyway, so no stray
    // whitespace text nodes can appear. Only `nodeType`
    // is asserted on text nodes (`nodeName` is `""` for
    // them, not `"#text"`); `nodeName` is asserted only on
    // element children. Pure reads, so the DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             if (wrap.firstChild.nodeType !== 3) { throw new Error('wrap.firstChild must be a text node (Hello)'); } \
             if (wrap.lastChild.nodeType !== 3) { throw new Error('wrap.lastChild must be a text node (!)'); } \
             const a = document.getElementById('a'); \
             if (a.previousSibling.nodeType !== 3) { throw new Error('a.previousSibling must be a text node (Hello)'); } \
             if (a.nextSibling.nodeType !== 3) { throw new Error('a.nextSibling must be a text node (World)'); } \
             const b = document.getElementById('b'); \
             if (b.previousSibling.nodeType !== 3) { throw new Error('b.previousSibling must be a text node (World)'); } \
             if (b.nextSibling.nodeType !== 3) { throw new Error('b.nextSibling must be a text node (!)'); } \
             if (a.firstChild.nodeType !== 3) { throw new Error('a.firstChild must be a text node (A)'); } \
             const box = document.getElementById('box'); \
             if (box.firstChild.nodeType !== 1) { throw new Error('box.firstChild must be an element'); } \
             if (box.firstChild.nodeName !== 'SPAN') { throw new Error('box.firstChild must be SPAN'); } \
             const s1 = document.getElementById('s1'); \
             if (s1.nextSibling.nodeType !== 1) { throw new Error('s1.nextSibling must be an element'); } \
             if (s1.nextSibling.nodeName !== 'SPAN') { throw new Error('s1.nextSibling must be SPAN'); } \
             const s2 = document.getElementById('s2'); \
             if (s1.previousSibling !== null) { throw new Error('s1.previousSibling must be null (first child)'); } \
             if (s2.nextSibling !== null) { throw new Error('s2.nextSibling must be null (last child)'); }",
        )
        .expect("firstChild/lastChild/nextSibling/previousSibling script must run");
    assert!(
        !mutated,
        "reading firstChild/lastChild/nextSibling/previousSibling must not mark dom_mutated"
    );
}

#[test]
fn element_sibling_and_child_accessors_ignore_detached_nodes() {
    let mut doc = doc_with("<div id=\"wrap\"><div id=\"empty\"></div></div>");
    let mut js = JsRuntime::new(100_000);
    // A detached ghost div with a real child span is
    // created in one eval and stashed on `globalThis`
    // (Tasks 30/32 split-eval pattern). Its accessors
    // must all read `null`: the Task 27 contract says a
    // detached subtree never leaks its tree relations,
    // even though the child really exists in the arena.
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         const inner = document.createElement('span'); \
         ghost.appendChild(inner); \
         globalThis.__ghost = ghost;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             if (ghost2.firstChild !== null) { throw new Error('detached ghost.firstChild must be null'); } \
             if (ghost2.lastChild !== null) { throw new Error('detached ghost.lastChild must be null'); } \
             if (ghost2.nextSibling !== null) { throw new Error('detached ghost.nextSibling must be null'); } \
             if (ghost2.previousSibling !== null) { throw new Error('detached ghost.previousSibling must be null'); }",
        )
        .expect("detached ghost child/sibling script must run");
    assert!(
        !mutated,
        "reading firstChild/lastChild/nextSibling/previousSibling on a detached element must not mark dom_mutated"
    );
    // An empty connected element has no children at all:
    // both boundary accessors read `null`, cleanly.
    let mutated = js
        .eval_script(
            &mut doc,
            "const empty = document.getElementById('empty'); \
             if (empty.firstChild !== null) { throw new Error('empty.firstChild must be null'); } \
             if (empty.lastChild !== null) { throw new Error('empty.lastChild must be null'); }",
        )
        .expect("empty element child script must run");
    assert!(
        !mutated,
        "reading firstChild/lastChild on an empty element must not mark dom_mutated"
    );
}

#[test]
fn document_create_text_node_creates_detached_text_nodes() {
    let mut doc =
        doc_with("<html><body><div id=\"wrap\"><span id=\"kid\">Kid</span></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // `document.createTextNode` creates a detached text node:
    // `nodeType` 3, `nodeName` '' (Task 45: not '#text'),
    // `isConnected` false. Creating a node marks the DOM
    // dirty unconditionally (same rule as `createElement`,
    // Task 17, verified in code), so this eval asserts
    // `dom_mutated == true`, never `false`.
    let mutated = js
        .eval_script(
            &mut doc,
            "const t = document.createTextNode('Hello'); \
             if (t === null) { throw new Error('createTextNode must return a handle'); } \
             if (t.nodeType !== 3) { throw new Error('text node.nodeType must be 3'); } \
             if (t.nodeName !== '') { throw new Error('text node.nodeName must be empty'); } \
             if (t.isConnected !== false) { throw new Error('new text node must be detached'); }",
        )
        .expect("createTextNode script must run");
    assert!(
        mutated,
        "document.createTextNode must mark dom_mutated (same rule as createElement)"
    );
    // An empty string is a valid argument: it creates an
    // empty text node (nodeType 3), not `null`.
    let mutated = js
        .eval_script(
            &mut doc,
            "const empty = document.createTextNode(''); \
             if (empty === null) { throw new Error('createTextNode(\"\") must return a handle'); } \
             if (empty.nodeType !== 3) { throw new Error('empty text node.nodeType must be 3'); }",
        )
        .expect("createTextNode('') script must run");
    assert!(mutated, "document.createTextNode('') must mark dom_mutated");
    // Appending the new text node to the connected #wrap
    // attaches it: `isConnected` becomes true, and
    // `wrap.textContent` gains the new text — `inner_text`
    // (Task 32) joins sibling text with a single space, so
    // the result is 'Kid World', not 'KidWorld' (verified
    // in `collect_text` before writing the assertion).
    let mutated = js
        .eval_script(
            &mut doc,
            "const t2 = document.createTextNode('World'); \
             const wrap = document.getElementById('wrap'); \
             wrap.appendChild(t2); \
             if (t2.isConnected !== true) { throw new Error('appended text node must be connected'); } \
             if (wrap.textContent !== 'Kid World') { throw new Error('wrap.textContent must be Kid World, got ' + wrap.textContent); }",
        )
        .expect("append text node script must run");
    assert!(
        mutated,
        "appending a text node to a connected element must mark dom_mutated"
    );
}

#[test]
fn document_create_text_node_rejects_non_string_arguments() {
    let mut doc = doc_with("<html><body><div id=\"wrap\">Hi</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Non-string and missing arguments are safe no-ops
    // returning `null` without creating a node — and this
    // eval creates nothing, so the DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "if (document.createTextNode(123) !== null) { throw new Error('createTextNode(123) must be null'); } \
             if (document.createTextNode(null) !== null) { throw new Error('createTextNode(null) must be null'); } \
             if (document.createTextNode() !== null) { throw new Error('createTextNode() must be null'); }",
        )
        .expect("createTextNode invalid args script must run");
    assert!(
        !mutated,
        "createTextNode with non-string/missing args must not mark dom_mutated"
    );
}

#[test]
fn node_value_reads_and_writes_text_nodes_only() {
    let mut doc =
        doc_with("<html><body><div id=\"wrap\">Hello<span id=\"a\">A</span></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Reads only: the text node reads its text, elements read
    // `null` (standard DOM), and `textContent` joins sibling
    // text with a single space (`collect_text`, Task 32) —
    // 'Hello A', not 'HelloA' (verified in code before
    // writing the assertion). Nothing mutates, so the DOM
    // stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             const a = document.getElementById('a'); \
             if (wrap.firstChild.nodeValue !== 'Hello') { throw new Error('wrap.firstChild.nodeValue must be Hello, got ' + wrap.firstChild.nodeValue); } \
             if (wrap.nodeValue !== null) { throw new Error('wrap.nodeValue must be null'); } \
             if (a.nodeValue !== null) { throw new Error('a.nodeValue must be null'); } \
             if (a.firstChild.nodeValue !== 'A') { throw new Error('a.firstChild.nodeValue must be A'); } \
             if (wrap.textContent !== 'Hello A') { throw new Error('wrap.textContent must be Hello A, got ' + wrap.textContent); }",
        )
        .expect("nodeValue read script must run");
    assert!(!mutated, "reading nodeValue must not mark dom_mutated");
    // Writing a new value to the connected text node changes
    // the text and marks the DOM dirty; `textContent` tracks
    // the change ('Hi A').
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap2 = document.getElementById('wrap'); \
             wrap2.firstChild.nodeValue = 'Hi'; \
             if (wrap2.firstChild.nodeValue !== 'Hi') { throw new Error('wrap.firstChild.nodeValue must be Hi after the write'); } \
             if (wrap2.textContent !== 'Hi A') { throw new Error('wrap.textContent must be Hi A after the write, got ' + wrap2.textContent); }",
        )
        .expect("nodeValue write script must run");
    assert!(
        mutated,
        "writing nodeValue on a connected text node must mark dom_mutated"
    );
    // Writing the same value again is a no-op (helper returns
    // `false`), so the DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap3 = document.getElementById('wrap'); \
             wrap3.firstChild.nodeValue = 'Hi'; \
             if (wrap3.firstChild.nodeValue !== 'Hi') { throw new Error('wrap.firstChild.nodeValue must stay Hi'); }",
        )
        .expect("nodeValue same-value script must run");
    assert!(
        !mutated,
        "writing the same nodeValue must not mark dom_mutated"
    );
    // Setting `nodeValue` on an element is a safe no-op (the
    // helper returns `false` for non-text nodes): it stays
    // `null` and the DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap4 = document.getElementById('wrap'); \
             wrap4.nodeValue = 'x'; \
             if (wrap4.nodeValue !== null) { throw new Error('wrap.nodeValue must stay null after a set on an element'); } \
             if (wrap4.textContent !== 'Hi A') { throw new Error('wrap.textContent must stay Hi A, got ' + wrap4.textContent); }",
        )
        .expect("nodeValue element-set script must run");
    assert!(
        !mutated,
        "setting nodeValue on an element must not mark dom_mutated"
    );
}

#[test]
fn node_value_ignores_non_string_and_detached_nodes() {
    let mut doc =
        doc_with("<html><body><div id=\"wrap\">Hello<span id=\"a\">A</span></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Non-string arguments are safe no-ops (`arg_string_strict`,
    // no `ToString` coercion): the text keeps its value and the
    // DOM stays clean.
    let mutated = js
        .eval_script(
            &mut doc,
            "const wrap = document.getElementById('wrap'); \
             const t = wrap.firstChild; \
             t.nodeValue = 123; \
             if (t.nodeValue !== 'Hello') { throw new Error('nodeValue = 123 must be a safe no-op'); } \
             t.nodeValue = null; \
             if (t.nodeValue !== 'Hello') { throw new Error('nodeValue = null must be a safe no-op'); }",
        )
        .expect("nodeValue non-string script must run");
    assert!(
        !mutated,
        "setting nodeValue to a non-string must not mark dom_mutated"
    );
    // A detached text node (split-eval + `globalThis` pattern,
    // Tasks 30/32/33/42): it reads its text, and writing a new
    // value sticks in the detached subtree — but the DOM stays
    // clean, because the dirty marking is gated on
    // connectedness. Creating the node marks the DOM dirty
    // unconditionally (same rule as `createElement`, Task 17),
    // so this eval asserts `dom_mutated == true`.
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost = document.createTextNode('Ghost'); \
             globalThis.__ghost = ghost; \
             if (ghost.nodeValue !== 'Ghost') { throw new Error('detached text node nodeValue must be Ghost'); }",
        )
        .expect("create detached text node script must run");
    assert!(mutated, "document.createTextNode must mark dom_mutated");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost2 = globalThis.__ghost; \
             ghost2.nodeValue = 'Boo'; \
             if (ghost2.nodeValue !== 'Boo') { throw new Error('detached nodeValue write must stick, got ' + ghost2.nodeValue); }",
        )
        .expect("detached nodeValue write script must run");
    assert!(
        !mutated,
        "writing nodeValue on a detached text node must not mark dom_mutated"
    );
    // Attaching the ghost to the connected #wrap proves the
    // detached mutation really happened (Task 39/40 pattern):
    // `textContent` joins sibling text with a single space
    // (`collect_text`, Task 32), so the result is 'Hello A
    // Boo' (verified in code before writing the assertion).
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost3 = globalThis.__ghost; \
             const wrap2 = document.getElementById('wrap'); \
             wrap2.appendChild(ghost3); \
             if (wrap2.textContent !== 'Hello A Boo') { throw new Error('wrap.textContent must be Hello A Boo after attaching the ghost, got ' + wrap2.textContent); }",
        )
        .expect("attach ghost script must run");
    assert!(
        mutated,
        "appending the ghost text node must mark dom_mutated"
    );
}

#[test]
fn node_value_edit_on_active_title_text_syncs_cached_title() {
    let mut doc =
        doc_with("<html><head><title>Initial</title></head><body><p id=\"p\">Hi</p></body></html>");
    let mut js = JsRuntime::new(100_000);
    // Materialize the title into a text node first (the parsed
    // title lives only in the cached field until then).
    js.eval_script(&mut doc, "document.title = 'Materialized';")
        .expect("materialize title script must run");
    // Editing the active title's text node through `nodeValue`
    // must refresh the cached field too, so both readers agree
    // (PR #45 review P2): `document.title` reads the element,
    // `document.getTitle()` reads the cached field.
    let mutated = js
        .eval_script(
            &mut doc,
            "const titleEl = document.getElementsByTagName('title')[0]; \
             titleEl.firstChild.nodeValue = 'Edited'; \
             if (document.title !== 'Edited') { throw new Error('document.title must be Edited'); } \
             if (document.getTitle() !== 'Edited') { throw new Error('getTitle must be Edited after nodeValue edit'); }",
        )
        .expect("title nodeValue edit script must run");
    assert!(mutated, "title text edit must mark dom_mutated");
    // An unrelated text-node edit must not touch the cache.
    js.eval_script(
        &mut doc,
        "document.getElementById('p').firstChild.nodeValue = 'Bye'; \
         if (document.getTitle() !== 'Edited') { throw new Error('unrelated edit must not change cached title'); }",
    )
    .expect("unrelated nodeValue edit script must run");
}

#[test]
fn dataset_reads_and_writes_data_attributes_live() {
    let mut doc = doc_with("<div id=\"box\" data-user-id=\"42\" data-role=\"admin\"></div>");
    let mut js = JsRuntime::new(100_000);
    // Parsed `data-*` attributes read back camelCased;
    // writing a camelCase property creates the kebab-case
    // attribute, and both directions stay live through
    // `getAttribute` / `setAttribute`. Non-string values
    // coerce with ToString (Task 48).
    let mutated = js
        .eval_script(
            &mut doc,
            "const box = document.getElementById('box'); \
             if (box.dataset.userId !== '42') { throw new Error('dataset.userId must read data-user-id'); } \
             if (box.dataset.role !== 'admin') { throw new Error('dataset.role must read data-role'); } \
             if (box.dataset.missing !== undefined) { throw new Error('missing dataset prop must be undefined'); } \
             box.dataset.userName = 'Rizky'; \
             if (box.getAttribute('data-user-name') !== 'Rizky') { throw new Error('dataset.userName must write data-user-name'); } \
             box.setAttribute('data-user-id', '43'); \
             if (box.dataset.userId !== '43') { throw new Error('setAttribute must be visible through dataset'); } \
             box.dataset.count = 7; \
             if (box.dataset.count !== '7') { throw new Error('dataset must coerce values to strings'); } \
             if (box.getAttribute('data-count') !== '7') { throw new Error('coerced value must land in data-count'); }",
        )
        .expect("dataset read/write script must run");
    assert!(
        mutated,
        "dataset writes on a connected element must mark dom_mutated"
    );
}

#[test]
fn dataset_keys_in_delete_and_descriptor_reflect_live_attributes() {
    let mut doc =
        doc_with("<div id=\"box\" data-user-id=\"42\" data-role=\"admin\" title=\"t\"></div>");
    let mut js = JsRuntime::new(100_000);
    // `Object.keys` lists only data properties (sorted),
    // `in` probes presence, the descriptor is writable /
    // enumerable / configurable, spread copies live values,
    // and `delete` removes the attribute (Task 48).
    let mutated = js
        .eval_script(
            &mut doc,
            "const box2 = document.getElementById('box'); \
             if (Object.keys(box2.dataset).join(',') !== 'role,userId') { throw new Error('Object.keys must list role,userId'); } \
             if (!('userId' in box2.dataset)) { throw new Error('userId must be in dataset'); } \
             if ('title' in box2.dataset) { throw new Error('non-data attributes must not be in dataset'); } \
             const desc = Object.getOwnPropertyDescriptor(box2.dataset, 'userId'); \
             if (!desc || desc.value !== '42' || desc.writable !== true || desc.enumerable !== true || desc.configurable !== true) { throw new Error('descriptor must be writable/enumerable/configurable with the live value'); } \
             if (Object.getOwnPropertyDescriptor(box2.dataset, 'missing') !== undefined) { throw new Error('missing descriptor must be undefined'); } \
             const copy = { ...box2.dataset }; \
             if (copy.userId !== '42' || copy.role !== 'admin') { throw new Error('spread must copy live dataset values'); } \
             if (delete box2.dataset.role !== true) { throw new Error('delete must return true'); } \
             if ('role' in box2.dataset) { throw new Error('deleted prop must leave dataset'); } \
             if (box2.hasAttribute('data-role')) { throw new Error('delete must remove the data-role attribute'); } \
             if (Object.keys(box2.dataset).join(',') !== 'userId') { throw new Error('keys must shrink after delete'); }",
        )
        .expect("dataset keys/in/delete script must run");
    assert!(
        mutated,
        "dataset delete on a connected element must mark dom_mutated"
    );
}

#[test]
fn dataset_invalid_name_throws_syntax_error_without_mutating() {
    let mut doc = doc_with("<div id=\"box\" data-user-id=\"42\"></div>");
    let mut js = JsRuntime::new(100_000);
    // A property name containing `-` + lowercase cannot
    // round-trip, so setting it throws `SyntaxError` and
    // creates no attribute. `-` + digit and leading
    // uppercase are valid and convert spec-exactly
    // (Task 48).
    let mutated = js
        .eval_script(
            &mut doc,
            "const box3 = document.getElementById('box'); \
             let caught = ''; \
             try { box3.dataset['user-id'] = 'x'; } catch (e) { caught = e.name; } \
             if (caught !== 'SyntaxError') { throw new Error('invalid dataset name must throw SyntaxError, got ' + caught); } \
             if (box3.getAttribute('data-user-id') !== '42') { throw new Error('rejected write must not touch data-user-id'); } \
             box3.dataset['x-1'] = 'digit'; \
             if (box3.getAttribute('data-x-1') !== 'digit') { throw new Error('dash-digit name must write data-x-1'); } \
             if (box3.dataset['x-1'] !== 'digit') { throw new Error('dash-digit name must read back'); }",
        )
        .expect("dataset invalid-name script must run");
    assert!(mutated, "the valid dash-digit write must mark dom_mutated");
    // The rejected write alone must not dirty the DOM.
    let mutated = js
        .eval_script(
            &mut doc,
            "const box4 = document.getElementById('box'); \
             try { box4.dataset['bad-name'] = 'y'; } catch (e) {} \
             if (box4.hasAttribute('data-bad-name')) { throw new Error('rejected write must create no attribute'); }",
        )
        .expect("dataset rejected-write script must run");
    assert!(
        !mutated,
        "a rejected dataset write must not mark dom_mutated"
    );
}

#[test]
fn dataset_detached_same_value_and_symbol_writes_behave() {
    let mut doc = doc_with("<div id=\"box\" data-state=\"on\"></div>");
    let mut js = JsRuntime::new(100_000);
    // Same-value writes and deleting a missing property are
    // no-ops that stay clean; symbol properties pass
    // through to the target without touching attributes
    // or `Object.keys` (Task 48). Each `dataset` access
    // builds a fresh proxy (identity not promised, the
    // classList pattern), so the symbol check holds one
    // reference.
    let mutated = js
        .eval_script(
            &mut doc,
            "const box5 = document.getElementById('box'); \
             box5.dataset.state = 'on'; \
             delete box5.dataset.absent; \
             const sym = Symbol('tag'); \
             const ds5 = box5.dataset; \
             ds5[sym] = 'kept'; \
             if (ds5[sym] !== 'kept') { throw new Error('symbol prop must pass through'); } \
             if (Object.keys(ds5).join(',') !== 'state') { throw new Error('symbol props must not appear in Object.keys'); } \
             const own = Reflect.ownKeys(ds5); \
             if (own.length !== 2 || own[0] !== 'state' || own[1] !== sym) { throw new Error('Reflect.ownKeys must list data keys plus target symbols'); } \
             const spread5 = { ...ds5 }; \
             if (spread5[sym] !== 'kept' || spread5.state !== 'on') { throw new Error('spread must copy symbol and data props'); } \
             if (box5.getAttribute('data-state') !== 'on') { throw new Error('data-state must stay on'); }",
        )
        .expect("dataset no-op script must run");
    assert!(
        !mutated,
        "same-value / missing-delete / symbol writes must not mark dom_mutated"
    );
    // A detached ghost's dataset works inside its subtree
    // but never dirties the live DOM (classList pattern).
    js.eval_script(
        &mut doc,
        "const ghost = document.createElement('div'); \
         ghost.setAttribute('id', 'ghost'); \
         globalThis.__ghost48 = ghost;",
    )
    .expect("ghost creation script must run");
    let mutated = js
        .eval_script(
            &mut doc,
            "const ghost48 = globalThis.__ghost48; \
             ghost48.dataset.mode = 'detached'; \
             if (ghost48.dataset.mode !== 'detached') { throw new Error('detached dataset must read back'); } \
             if (ghost48.getAttribute('data-mode') !== 'detached') { throw new Error('detached write must land in the attribute'); } \
             delete ghost48.dataset.mode; \
             if ('mode' in ghost48.dataset) { throw new Error('detached delete must remove the prop'); }",
        )
        .expect("detached dataset script must run");
    assert!(
        !mutated,
        "detached dataset writes must not mark dom_mutated"
    );
}

#[test]
fn textcontent_assignment_with_nested_element_replaces_all_children() {
    // Regression test for issue #49 (Dot static audit of main
    // 1c16052): assigning `textContent` must replace ALL
    // children — nested elements included — and clear the
    // parent link of every removed child, so saved references
    // report `isConnected === false`.
    let mut doc =
        doc_with("<html><body><div id=\"box\">Lead<span id=\"kid\">Old</span></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "let box49 = document.getElementById('box'); \
             let kid49 = document.getElementById('kid'); \
             let lead49 = box49.firstChild; \
             box49.textContent = 'Fresh'; \
             if (box49.textContent !== 'Fresh') { throw new Error('box.textContent must be Fresh, got ' + box49.textContent); } \
             if (box49.childElementCount !== 0) { throw new Error('nested span must be removed, childElementCount=' + box49.childElementCount); } \
             if (document.getElementById('kid') !== null) { throw new Error('removed span must not resolve via getElementById'); } \
             if (kid49.isConnected !== false) { throw new Error('saved span reference must report isConnected false'); } \
             if (lead49.isConnected !== false) { throw new Error('saved text reference must report isConnected false'); }",
        )
        .expect("textContent replacement script must run");
    assert!(mutated, "textContent assignment must mark dom_mutated");
}

#[test]
fn textcontent_same_text_with_nested_element_still_replaces_children() {
    // Issue #49 follow-through: the setter's same-value
    // no-op must not leave nested element children behind
    // when the assigned text equals the current inner text.
    let mut doc =
        doc_with("<html><body><div id=\"box\">Lead<span id=\"kid\">Old</span></div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let mutated = js
        .eval_script(
            &mut doc,
            "let box49s = document.getElementById('box'); \
             if (box49s.textContent !== 'Lead Old') { throw new Error('precondition inner text, got ' + box49s.textContent); } \
             box49s.textContent = 'Lead Old'; \
             if (box49s.childElementCount !== 0) { throw new Error('nested span must be removed on same-text assignment'); } \
             if (box49s.textContent !== 'Lead Old') { throw new Error('text must stay Lead Old, got ' + box49s.textContent); }",
        )
        .expect("same-text textContent script must run");
    assert!(mutated, "replacing nested children must mark dom_mutated");
}

#[test]
fn eval_script_at_max_script_bytes_succeeds() {
    let mut doc = doc_with("<html><body><div id=\"out\">Old</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let head = "document.getElementById('out').setText('Ran'); //";
    let script = format!("{head}{}", "a".repeat(MAX_SCRIPT_BYTES - head.len()));
    assert_eq!(script.len(), MAX_SCRIPT_BYTES);
    js.eval_script(&mut doc, &script)
        .expect("script exactly at the byte cap must run");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(doc.inner_text(out), "Ran");
}

#[test]
fn eval_script_over_max_script_bytes_rejected_without_side_effects() {
    let mut doc = doc_with("<html><body><div id=\"out\">Old</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let head = "document.getElementById('out').setText('Ran'); //";
    let script = format!("{head}{}", "a".repeat(MAX_SCRIPT_BYTES + 1 - head.len()));
    assert_eq!(script.len(), MAX_SCRIPT_BYTES + 1);
    let err = js
        .eval_script(&mut doc, &script)
        .expect_err("script one byte over the cap must be rejected");
    assert!(
        matches!(err, JsError::ResourceLimitExceeded(_)),
        "expected ResourceLimitExceeded, got {err:?}"
    );
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(doc.inner_text(out), "Old", "rejected script must not run");
    // The runtime stays usable after a cap rejection.
    js.eval_script(&mut doc, "document.getElementById('out').setText('After');")
        .expect("runtime must stay usable after cap rejection");
    assert_eq!(doc.inner_text(out), "After");
}

#[test]
fn enqueue_microtask_at_queue_cap_accepted_and_over_cap_rejected() {
    let mut js = JsRuntime::new(100_000);
    for _ in 0..MAX_MICROTASK_QUEUE_LEN {
        js.enqueue_microtask("1;".to_string())
            .expect("queueing up to the cap must succeed");
    }
    let err = js
        .enqueue_microtask("1;".to_string())
        .expect_err("one past the queue cap must be rejected");
    assert!(
        matches!(err, JsError::ResourceLimitExceeded(_)),
        "expected ResourceLimitExceeded, got {err:?}"
    );
    assert_eq!(
        js.drain_microtasks().expect("drain must succeed"),
        MAX_MICROTASK_QUEUE_LEN,
        "rejected microtask must not have been queued"
    );
    // Draining frees capacity again.
    js.enqueue_microtask("1;".to_string())
        .expect("queueing after drain must succeed");
}

#[test]
fn enqueue_microtask_over_total_bytes_cap_rejected() {
    let mut js = JsRuntime::new(10_000_000);
    js.enqueue_microtask("a".repeat(MAX_MICROTASK_TOTAL_BYTES))
        .expect("exactly the byte cap must be accepted");
    let err = js
        .enqueue_microtask("a".to_string())
        .expect_err("one byte over the total cap must be rejected");
    assert!(
        matches!(err, JsError::ResourceLimitExceeded(_)),
        "expected ResourceLimitExceeded, got {err:?}"
    );
    // A single oversized task is rejected even into an empty queue.
    let mut js = JsRuntime::new(10_000_000);
    assert!(matches!(
        js.enqueue_microtask("a".repeat(MAX_MICROTASK_TOTAL_BYTES + 1)),
        Err(JsError::ResourceLimitExceeded(_))
    ));
}

#[test]
fn add_event_listener_over_total_cap_registrations_dropped() {
    let mut doc =
        doc_with("<html><body><button id=\"btn\">Go</button><div id=\"out\">0</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let over = MAX_LISTENERS + 100;
    js.eval_script(
        &mut doc,
        &format!(
            "var n = 0; var b = document.getElementById('btn'); \
             for (var i = 0; i < {over}; i++) {{ \
               b.addEventListener('click', function() {{ n++; }}); \
             }}"
        ),
    )
    .expect("registration script must run");
    let target = doc
        .get_element_by_id("btn")
        .and_then(|id| doc.get(id).agent_id)
        .expect("button has an agent id");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("dispatch must succeed");
    js.eval_script(
        &mut doc,
        "document.getElementById('out').setText(String(n));",
    )
    .expect("readback script must run");
    let out = doc.get_element_by_id("out").expect("out node exists");
    assert_eq!(
        doc.inner_text(out),
        MAX_LISTENERS.to_string(),
        "only cap-many listeners may be live"
    );
}

#[test]
fn blur_focus_input_change_handlers_observe_host_dispatch_order() {
    // ADR-0073: the host dispatches blur(old) ->
    // focus(new) -> input -> change; handlers (listener
    // and inline) must observe exactly that order.
    let mut doc = doc_with(
        "<html><body><div id=\"log\"></div>\
         <input id=\"a\" type=\"text\">\
         <input id=\"b\" type=\"text\" onfocus=\"document.getElementById('log').setText(document.getElementById('log').textContent + 'focus-b;')\">\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('a').addEventListener('blur', function() { \
           document.getElementById('log').setText(document.getElementById('log').textContent + 'blur-a;'); }); \
         document.getElementById('b').addEventListener('input', function() { \
           document.getElementById('log').setText(document.getElementById('log').textContent + 'input-b;'); }); \
         document.getElementById('b').addEventListener('change', function() { \
           document.getElementById('log').setText(document.getElementById('log').textContent + 'change-b;'); });",
    )
    .expect("listener registration");
    let agent = |doc: &Document, id: &str| {
        doc.get_element_by_id(id)
            .and_then(|node| doc.get(node).agent_id)
            .expect("agent id")
    };
    let (a, b) = (agent(&doc, "a"), agent(&doc, "b"));
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Focus { target: a })
        .expect("focus a");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Blur { target: a })
        .expect("blur a");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Focus { target: b })
        .expect("focus b");
    js.dispatch_synthetic_event(
        &mut doc,
        SyntheticEvent::Input {
            target: b,
            new_value: "hello".to_string(),
        },
    )
    .expect("input b");
    js.dispatch_synthetic_event(&mut doc, SyntheticEvent::Change { target: b })
        .expect("change b");
    let log = doc.get_element_by_id("log").expect("log node");
    assert_eq!(
        doc.inner_text(log),
        "blur-a;focus-b;input-b;change-b;",
        "handlers observe blur -> focus -> input -> change"
    );
    let b_node = doc.get_element_by_id("b").expect("b node");
    assert!(doc.get(b_node).focused, "focus landed on b");
    assert_eq!(doc.get(b_node).value.as_deref(), Some("hello"));
}

#[test]
fn click_report_carries_default_prevented_for_submit_decision() {
    let mut doc = doc_with(
        "<html><body><form><button id=\"go\" type=\"submit\">Go</button></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('go').addEventListener('click', function(e) { e.preventDefault(); });",
    )
    .expect("listener registration");
    let target = doc
        .get_element_by_id("go")
        .and_then(|node| doc.get(node).agent_id)
        .expect("agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch");
    assert!(
        report.default_prevented,
        "host must see preventDefault to skip the submit default action"
    );
}

#[test]
fn submit_query_excludes_disabled_and_fieldset_disabled_fields() {
    let mut doc = doc_with(
        "<html><body><form id=\"f\" action=\"/search\">\
         <input id=\"q\" name=\"q\" type=\"text\" value=\"rust\">\
         <input name=\"off\" type=\"text\" value=\"no\" disabled>\
         <fieldset disabled><input name=\"nested\" type=\"text\" value=\"no2\"></fieldset>\
         <input name=\"ro\" type=\"text\" value=\"yes\" readonly>\
         </form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|node| doc.get(node).agent_id)
        .expect("agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch");
    assert_eq!(
        report.requested_navigation.as_deref(),
        Some("/search?q=rust&ro=yes"),
        "disabled fields excluded, readonly included"
    );
}

// --- ADR-0088 SPA history (append-only) ---

#[test]
fn history_push_replace_state_length_and_location() {
    let mut doc = doc_with(
        "<html><body><div id=\"out\">start</div>\
         <button id=\"go\">Go</button></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/start?x=1#top", None, 2, 1);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out');\
         out.setText(location.pathname + '|' + location.search + '|' + location.hash + '|' + \
           location.origin + '|' + history.length + '|' + history.state);\
         document.getElementById('go').addEventListener('click', function() {\
           history.pushState({route: 'two', n: 2}, 'ignored', '/two?y=2');\
           out.setText(location.href + '|' + history.length + '|' + history.state.route);\
           history.replaceState({route: 'two-b'}, '', 'two-b');\
           out.setText(out.getText() + '|' + location.pathname + '|' + history.length + \
             '|' + history.state.route + '|' + window.history.state.n);\
         });",
    )
    .expect("history script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "/start|?x=1|#top|https://example.test|2|null"
    );
    let target = doc
        .get_element_by_id("go")
        .and_then(|id| doc.get(id).agent_id)
        .expect("agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch");
    assert_eq!(
        doc.inner_text(out),
        "https://example.test/two?y=2|3|two|/two-b|3|two-b|undefined"
    );
    assert_eq!(report.requested_history_push.len(), 2);
    assert_eq!(
        report.requested_history_push[0].url,
        "https://example.test/two?y=2"
    );
    assert_eq!(
        report.requested_history_push[0].state.as_deref(),
        Some("{\"route\":\"two\",\"n\":2}")
    );
    assert!(!report.requested_history_push[0].replace);
    assert!(report.requested_history_push[1].replace);
    assert_eq!(report.requested_navigation, None);
    let drained = js.take_history_requests();
    assert_eq!(drained.len(), 2);
    assert!(js.take_history_requests().is_empty());
}

#[test]
fn history_cross_origin_userinfo_scheme_and_blank_throw_without_queueing() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/start", None, 2, 1);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out'); var log = [];\
         var attempts = [\
           'https://other.test/x', '//other.test/x', 'https://user@example.test/x',\
           'https://example.test:8443/x', 'javascript:alert(1)', 'data:text/html,x',\
           'ftp://example.test/x'];\
         for (var i = 0; i < attempts.length; i++) {\
           try { history.pushState(null, '', attempts[i]); log.push('allowed'); }\
           catch (e) { log.push('threw'); }\
         }\
         try { history.replaceState(null, '', 'https://other.test/y'); log.push('allowed'); }\
         catch (e) { log.push('threw'); }\
         out.setText(log.join(',') + '|' + location.pathname + '|' + history.length);",
    )
    .expect("attempt script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "threw,threw,threw,threw,threw,threw,threw,threw|/start|2"
    );
    assert!(
        js.take_history_requests().is_empty(),
        "refused pushes queue nothing"
    );
    // Opaque origin: pushState from about:blank throws.
    let mut blank = Document::parse_simple_html("about:blank", "<html><body></body></html>");
    let mut js = JsRuntime::new(100_000);
    let err = js
        .eval_script(&mut blank, "history.pushState(null, '', '/x');")
        .expect_err("about:blank pushState must throw");
    assert!(format!("{err}").contains("SecurityError"), "{err}");
    assert!(js.take_history_requests().is_empty());
}

#[test]
fn history_oversized_and_non_serializable_state_throw() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/start", None, 1, 0);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out'); var log = [];\
         var big = 'x'.repeat(70000);\
         var circ = {}; circ.self = circ;\
         var attempts = [\
           function() { history.pushState({blob: big}, '', '/a'); },\
           function() { history.pushState({fn: function() {}}, '', '/a'); },\
           function() { history.pushState(function() {}, '', '/a'); },\
           function() { history.pushState(circ, '', '/a'); },\
           function() { history.pushState({node: document.getElementById('out')}, '', '/a'); },\
           function() { history.pushState({n: 10n}, '', '/a'); },\
           function() { history.pushState({n: NaN}, '', '/a'); }];\
         for (var i = 0; i < attempts.length; i++) {\
           try { attempts[i](); log.push('allowed'); } catch (e) { log.push('threw'); }\
         }\
         out.setText(log.join(',') + '|' + location.pathname + '|' + history.length);",
    )
    .expect("state attempt script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "threw,threw,threw,threw,threw,threw,threw|/start|1"
    );
    assert!(js.take_history_requests().is_empty());
}

#[test]
fn history_state_is_a_clone_and_location_navigation_is_async() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/start", None, 1, 0);
    js.eval_script(
        &mut doc,
        "history.pushState({route: 'a'}, '', '/a');\
         var first = history.state; first.route = 'mutated';\
         var out = document.getElementById('out');\
         out.setText(history.state.route + '|' + typeof location.assign + '|' + \
           typeof location.reload + '|' + typeof history.back + '|' + \
           typeof history.forward + '|' + typeof history.go);\
         try { location.href = 'https://other.test/'; } catch (e) {}\
         out.setText(out.getText() + '|' + location.pathname);",
    )
    .expect("clone script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "a|function|undefined|function|function|undefined|/a"
    );
}

#[test]
fn popstate_duplicate_registration_preserves_order_and_capacity() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/two", None, 3, 2);
    js.eval_script(
        &mut doc,
        "var calls = '';\
         function first() { calls += 'a'; }\
         function second() { calls += 'b'; }\
         window.addEventListener('popstate', first);\
         addEventListener('popstate', first);\
         window.addEventListener('popstate', second);\
         window.addEventListener('another-event', first);",
    )
    .expect("register listeners");
    assert_eq!(js.bridge.listener_count.get(), 3);

    js.dispatch_popstate(&mut doc, None, None);
    js.eval_script(
        &mut doc,
        "document.getElementById('out').setText(calls);\
         removeEventListener('popstate', first);",
    )
    .expect("record calls and remove first listener");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "ab");
    assert_eq!(js.bridge.listener_count.get(), 2);

    js.dispatch_popstate(&mut doc, None, None);
    js.eval_script(&mut doc, "document.getElementById('out').setText(calls);")
        .expect("record calls after removal");
    assert_eq!(doc.inner_text(out), "abb");
}

#[test]
fn popstate_dispatch_state_clone_and_single_mutation_budget() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot(
        "https://example.test/two",
        Some("{\"route\":\"two\"}"),
        3,
        2,
    );
    js.eval_script(
        &mut doc,
        "window.addEventListener('popstate', function(e) {\
           var out = document.getElementById('out');\
           out.setText(e.type + '|' + e.state.route + '|' + location.pathname);\
           e.state.route = 'mutated';\
           history.pushState({route: 'three'}, '', '/three');\
           try { history.pushState({route: 'four'}, '', '/four'); }\
           catch (err) { out.setText(out.getText() + '|budget-threw'); }\
         });\
         window.addEventListener('popstate', function(e) {\
           var out = document.getElementById('out');\
           out.setText(out.getText() + '|' + e.state.route);\
         });",
    )
    .expect("popstate registration");
    // Host lands on the /two entry, then dispatches.
    let report = js.dispatch_popstate(&mut doc, Some("{\"route\":\"two\"}"), None);
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "popstate|two|/two|budget-threw|two");
    assert_eq!(report.requested_history_push.len(), 1);
    assert_eq!(
        report.requested_history_push[0].url,
        "https://example.test/three"
    );
    assert!(report.dom_mutated);
}

#[test]
fn history_mutate_rechecks_budget_and_queue_after_callbacks() {
    // Dot #120 loop1 P2: state getters run during
    // serialize_state and can re-enter pushState. Inside
    // a popstate dispatch the inner call consumes the
    // single budget; the outer call must throw (checked
    // subtraction), never panic or queue a second entry.
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/two", None, 3, 2);
    js.eval_script(
        &mut doc,
        "window.addEventListener('popstate', function(e) {\
           var out = document.getElementById('out');\
           var evil = {};\
           Object.defineProperty(evil, 'x', {enumerable: true, get: function() {\
             history.pushState({inner: 1}, '', '/inner');\
             return 1;\
           }});\
           try { history.pushState(evil, '', '/outer'); out.setText('outer allowed'); }\
           catch (err) { out.setText('outer threw|' + location.pathname); }\
         });",
    )
    .expect("popstate registration");
    let report = js.dispatch_popstate(&mut doc, None, None);
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "outer threw|/inner");
    assert_eq!(report.requested_history_push.len(), 1);
    assert_eq!(
        report.requested_history_push[0].url,
        "https://example.test/inner"
    );

    // Outside popstate: a getter that fills the pending
    // queue to the cap makes the outer call throw
    // instead of queueing past MAX_HISTORY_REQUESTS.
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/start", None, 1, 0);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out');\
         var evil = {};\
         Object.defineProperty(evil, 'x', {enumerable: true, get: function() {\
           for (var i = 0; i < 40; i++) {\
             try { history.pushState(null, '', '/fill' + i); } catch (e) {}\
           }\
           return 1;\
         }});\
         try { history.pushState(evil, '', '/outer'); out.setText('outer allowed'); }\
         catch (err) { out.setText('outer threw'); }",
    )
    .expect("queue fill script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "outer threw");
    assert_eq!(js.take_history_requests().len(), MAX_HISTORY_REQUESTS);
}

// --- ADR-0091 hashchange + history.back/forward (append-only) ---

#[test]
fn location_hash_set_diff_same_empty_and_prefix_queues_fragment_only() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot(
        "https://example.test/app?x=1",
        Some("{\"route\":\"a\"}"),
        2,
        1,
    );
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out');\
         location.hash = '#sec';\
         var first = location.href + '|' + location.hash + '|' + history.length + '|' + \
           history.state.route;\
         location.hash = 'sec'; location.hash = '#sec';\
         out.setText(first + '|' + history.length);",
    )
    .expect("hash set script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "https://example.test/app?x=1#sec|#sec|3|a|3",
        "diff set queues one entry; same-value sets are no-ops"
    );
    let drained = js.take_history_requests();
    assert_eq!(drained.len(), 1);
    assert!(drained[0].fragment, "hash set is a fragment request");
    assert!(!drained[0].replace);
    assert_eq!(drained[0].url, "https://example.test/app?x=1#sec");
    assert_eq!(
        drained[0].state.as_deref(),
        Some("{\"route\":\"a\"}"),
        "fragment request carries the preserved state"
    );
    // Empty / bare-# sets: clearing a set fragment queues
    // one entry whose hash reads back as ""; repeating
    // either spelling afterwards is a same-value no-op.
    js.eval_script(
        &mut doc,
        "location.hash = '';\
         var cleared = location.href + '|' + location.hash + '|' + history.length;\
         location.hash = '#'; location.hash = '';\
         document.getElementById('out').setText(cleared + '|' + history.length);",
    )
    .expect("hash clear script");
    assert_eq!(
        doc.inner_text(out),
        "https://example.test/app?x=1#||4|4",
        "empty set queues once; '#' and '' repeats are no-ops"
    );
    let drained = js.take_history_requests();
    assert_eq!(drained.len(), 1);
    assert!(drained[0].fragment);
    assert_eq!(drained[0].url, "https://example.test/app?x=1#");
}

#[test]
fn location_hash_oversize_and_blank_throw_without_queueing() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app", None, 1, 0);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out');\
         try { location.hash = 'x'.repeat(9000); out.setText('allowed'); }\
         catch (e) { out.setText('threw|' + location.href + '|' + history.length); }",
    )
    .expect("oversize hash script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "threw|https://example.test/app|1");
    assert!(js.take_history_requests().is_empty());
    // Opaque origin: hash set from about:blank throws.
    let mut blank = Document::parse_simple_html("about:blank", "<html><body></body></html>");
    let mut js = JsRuntime::new(100_000);
    let err = js
        .eval_script(&mut blank, "location.hash = 'sec';")
        .expect_err("about:blank hash set must throw");
    assert!(format!("{err}").contains("SecurityError"), "{err}");
    assert!(js.take_history_requests().is_empty());
}

#[test]
fn location_hash_setter_recomputes_url_after_tostring_reentrancy() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app", None, 1, 0);
    // The value's toString pushStates to a new path; the
    // outer hash set must land on the moved document,
    // never resurrect the pre-coercion URL.
    js.eval_script(
        &mut doc,
        "location.hash = { toString: function() {\
           history.pushState(null, '', '/moved'); return 'sec'; } };\
         document.getElementById('out').setText(location.href + '|' + history.length);",
    )
    .expect("reentrant hash script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "https://example.test/moved#sec|3");
    let drained = js.take_history_requests();
    assert_eq!(drained.len(), 2);
    assert!(!drained[0].fragment);
    assert!(drained[1].fragment);
    assert_eq!(drained[1].url, "https://example.test/moved#sec");
}

#[test]
fn location_hash_queue_cap_shared_with_pushstate() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app", None, 1, 0);
    js.eval_script(
        &mut doc,
        "var out = document.getElementById('out'); var log = [];\
         for (var i = 0; i < 40; i++) {\
           try { location.hash = 's' + i; } catch (e) { log.push('threw'); }\
         }\
         try { history.pushState(null, '', '/x'); log.push('push allowed'); }\
         catch (e) { log.push('push threw'); }\
         out.setText(log.join(','));",
    )
    .expect("hash cap script");
    let out = doc.get_element_by_id("out").expect("out node");
    // 32 queued, the remaining 8 hash sets throw, and a
    // pushState past the shared cap throws too.
    assert_eq!(
        doc.inner_text(out),
        "threw,threw,threw,threw,threw,threw,threw,threw,push threw"
    );
    assert_eq!(js.take_history_requests().len(), MAX_HISTORY_REQUESTS);
}

#[test]
fn pushstate_fragment_change_queues_no_fragment_request() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app#one", None, 1, 0);
    js.eval_script(
        &mut doc,
        "var calls = 0;\
         window.addEventListener('hashchange', function() { calls += 1; });\
         history.pushState(null, '', '/app#two');\
         history.replaceState(null, '', '/app#three');\
         document.getElementById('out').setText(calls + '|' + location.hash);",
    )
    .expect("push fragment script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "0|#three",
        "push/replace fire no hashchange"
    );
    let drained = js.take_history_requests();
    assert_eq!(drained.len(), 2);
    assert!(
        drained.iter().all(|request| !request.fragment),
        "push/replace requests are never fragment requests"
    );
}

#[test]
fn hashchange_dispatch_old_new_url_slot_and_dedupe() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app#two", None, 2, 1);
    js.eval_script(
        &mut doc,
        "var log = [];\
         window.onhashchange = function(e) {\
           log.push('slot:' + e.type + ':' + e.oldURL + '>' + e.newURL); };\
         function listener(e) { log.push('listener:' + e.oldURL + '>' + e.newURL); }\
         window.addEventListener('hashchange', listener);\
         addEventListener('hashchange', listener);\
         window.addEventListener('hashchange', listener);",
    )
    .expect("hashchange registration");
    let report = js.dispatch_hashchange(
        &mut doc,
        "https://example.test/app#one",
        "https://example.test/app#two",
    );
    assert!(report.requested_history_push.is_empty());
    js.eval_script(
        &mut doc,
        "document.getElementById('out').setText(log.join('|') + '|' + \
           (window.onhashchange === null));",
    )
    .expect("read log");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "slot:hashchange:https://example.test/app#one>https://example.test/app#two|\
         listener:https://example.test/app#one>https://example.test/app#two|false",
        "slot first, listener once despite triple registration (dedupe)"
    );
}

#[test]
fn popstate_then_hashchange_order_and_shared_budget() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app#two", None, 2, 1);
    js.eval_script(
        &mut doc,
        "var log = [];\
         window.addEventListener('popstate', function(e) {\
           log.push('pop');\
           history.pushState(null, '', '/pushed');\
         });\
         window.addEventListener('hashchange', function(e) {\
           log.push('hash:' + e.oldURL + '>' + e.newURL);\
           try { history.pushState(null, '', '/second'); log.push('push allowed'); }\
           catch (err) { log.push('push threw'); }\
           try { location.hash = 'third'; log.push('hash allowed'); }\
           catch (err) { log.push('hash threw'); }\
         });",
    )
    .expect("popstate/hashchange registration");
    let report = js.dispatch_popstate(
        &mut doc,
        None,
        Some((
            "https://example.test/app#one",
            "https://example.test/app#two",
        )),
    );
    js.eval_script(
        &mut doc,
        "document.getElementById('out').setText(log.join('|'));",
    )
    .expect("read log");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "pop|hash:https://example.test/app#one>https://example.test/app#two|\
         push threw|hash threw",
        "popstate THEN hashchange; one mutation total across both handlers"
    );
    assert_eq!(report.requested_history_push.len(), 1);
    assert_eq!(
        report.requested_history_push[0].url,
        "https://example.test/pushed"
    );
}

#[test]
fn hashchange_handler_hash_set_queues_next_fragment_round() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app#one", None, 1, 0);
    js.eval_script(
        &mut doc,
        "window.addEventListener('hashchange', function(e) {\
           if (location.hash === '#one') { location.hash = 'next'; }\
         });",
    )
    .expect("hashchange registration");
    let report = js.dispatch_hashchange(
        &mut doc,
        "https://example.test/app",
        "https://example.test/app#one",
    );
    assert_eq!(report.requested_history_push.len(), 1);
    assert!(report.requested_history_push[0].fragment);
    assert_eq!(
        report.requested_history_push[0].url,
        "https://example.test/app#next"
    );
}

#[test]
fn location_hash_encoded_equivalent_preserves_history_event_budget() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    let current = "http://127.0.0.1/app#hello%20world";
    let next = "http://127.0.0.1/app#goodbye%20world";
    js.set_history_snapshot(current, None, 2, 1);
    js.eval_script(
        &mut doc,
        "window.onhashchange = function() {\
           location.hash = 'hello world';\
           var before = location.href + '|' + history.length;\
           location.hash = 'goodbye world';\
           location.hash = '#goodbye world';\
           document.getElementById('out').setText(\
             before + '|' + location.href + '|' + history.length);\
         };",
    )
    .expect("register hashchange handler");
    let report = js.dispatch_hashchange(&mut doc, "http://127.0.0.1/app", current);
    assert_eq!(report.requested_history_push.len(), 1);
    assert!(report.requested_history_push[0].fragment);
    assert_eq!(report.requested_history_push[0].url, next);
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), format!("{current}|2|{next}|3"));
}

#[test]
fn history_back_forward_single_slot_no_sync_change() {
    use ipc_proto::messages::HistoryDirection;
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/two", None, 3, 2);
    js.eval_script(
        &mut doc,
        "history.back(); history.back(); history.forward();\
         document.getElementById('out').setText(\
           location.pathname + '|' + history.length + '|' + typeof history.go);",
    )
    .expect("back/forward script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(
        doc.inner_text(out),
        "/two|3|undefined",
        "no synchronous cursor/URL change; no go()"
    );
    assert_eq!(
        js.take_pending_page_request(),
        Some(PendingPageRequest::Traversal(HistoryDirection::Back))
    );
    assert_eq!(js.take_pending_page_request(), None, "single pending slot");
    js.eval_script(&mut doc, "history.forward();")
        .expect("forward script");
    assert_eq!(
        js.take_pending_page_request(),
        Some(PendingPageRequest::Traversal(HistoryDirection::Forward))
    );
    assert!(js.take_history_requests().is_empty());
}

#[test]
fn reset_for_navigation_clears_traversal_onhashchange_and_budget() {
    let mut doc = doc_with("<html><body><div id=\"out\">x</div></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("https://example.test/app", None, 2, 1);
    js.eval_script(
        &mut doc,
        "var log = 'alive';\
         window.onhashchange = function() { log = 'fired'; };\
         history.back();",
    )
    .expect("pre-reset script");
    js.reset_for_navigation();
    assert_eq!(js.take_pending_page_request(), None);
    let report = js.dispatch_hashchange(
        &mut doc,
        "https://example.test/app",
        "https://example.test/app#sec",
    );
    assert!(report.requested_history_push.is_empty());
    js.eval_script(
        &mut doc,
        "document.getElementById('out').setText(typeof log + '|' + window.onhashchange);",
    )
    .expect("post-reset script");
    let out = doc.get_element_by_id("out").expect("out node");
    assert_eq!(doc.inner_text(out), "undefined|null");
}

#[test]
fn location_navigation_resolution_and_single_slot() {
    use ipc_proto::messages::{HistoryDirection, PageNavigationKind::*};
    let mut doc = doc_with("<p>Fictional</p>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("http://127.0.0.1:8/start", None, 2, 1);
    for (script, kind, target) in [
        ("if (location.assign('next') !== undefined) throw Error(); location.assign('ignored'); history.back(); if (location.pathname !== '/start' || history.length !== 2) throw Error();", Assign, "http://127.0.0.1:8/next"),
        ("location.href = 'http://127.0.0.1:9/absolute';", Href, "http://127.0.0.1:9/absolute"),
        ("location.assign(null);", Assign, "http://127.0.0.1:8/null"),
        ("location.href = undefined;", Href, "http://127.0.0.1:8/undefined"),
        ("location.assign({toString() { history.pushState(null, '', '/dir/'); return 'land'; }});", Assign, "http://127.0.0.1:8/dir/land"),
    ] {
        js.eval_script(&mut doc, script).unwrap();
        assert_eq!(js.take_pending_page_request(), Some(PendingPageRequest::Navigation(PageNavigationRequest { kind, url: target.into() })));
        assert_eq!(js.take_pending_page_request(), None);
    }
    for script in [
        "history.back(); location.assign('ignored');",
        "location.assign({toString() { history.back(); return 'ignored'; }});",
    ] {
        js.eval_script(&mut doc, script).unwrap();
        assert_eq!(
            js.take_pending_page_request(),
            Some(PendingPageRequest::Traversal(HistoryDirection::Back))
        );
    }
    js.eval_script(&mut doc, "location.assign('queued'); if (typeof location.replace !== 'undefined' || typeof location.reload !== 'undefined') throw Error();").unwrap();
    js.reset_for_navigation();
    assert_eq!(js.take_pending_page_request(), None);
}

#[test]
fn location_navigation_event_report_is_distinct_from_default_navigation() {
    use ipc_proto::messages::PageNavigationKind;
    let mut doc = doc_with("<button id='go'>Go</button>");
    let target = doc
        .get_element_by_id("go")
        .and_then(|id| doc.get(id).agent_id)
        .unwrap();
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("http://127.0.0.1:8/start", None, 1, 0);
    js.eval_script(&mut doc, "document.getElementById('go').addEventListener('click', function() { location.href = '/next'; });").unwrap();
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .unwrap();
    assert!(report.requested_navigation.is_none());
    assert!(report.requested_traversal.is_none());
    let request = PageNavigationRequest {
        kind: PageNavigationKind::Href,
        url: "http://127.0.0.1:8/next".into(),
    };
    assert_eq!(report.requested_page_navigation, Some(request.clone()));
    assert_eq!(
        js.take_pending_page_request(),
        Some(PendingPageRequest::Navigation(request))
    );
}

#[test]
fn location_navigation_validation_and_opaque_origin_fast_fail() {
    let mut doc = doc_with("<p>Fictional</p>");
    let mut js = JsRuntime::new(100_000);
    js.set_history_snapshot("http://127.0.0.1:8/start", None, 1, 0);
    for script in [
        "location.assign()",
        "location.assign('javascript:1')",
        "location.href = 'data:,x'",
        "location.assign('file:///x')",
        "location.assign('about:blank')",
        "location.assign('http://user@127.0.0.1/')",
        "location.href = 'http://['",
        "location.assign('x'.repeat(8192))",
    ] {
        assert!(js.eval_script(&mut doc, script).is_err(), "{script}");
        assert_eq!(js.take_pending_page_request(), None);
    }
    js.set_history_snapshot("about:blank", None, 1, 0);
    js.eval_script(&mut doc, "var called = false; try { location.assign({toString() { called = true; return 'next'; }}); } catch(e) { if (!String(e).includes('SecurityError')) throw e; } if (called) throw Error();").unwrap();
    assert_eq!(js.take_pending_page_request(), None);
}

/// Neon #242 fixer: a trailing `//` comment in an inline
/// handler must not comment out the wrapper's closing
/// brace (handler silently became null), `return false`
/// from the handler slot / onsubmit cancels the default,
/// and `return false` from a plain addEventListener
/// callback does not.
#[test]
fn inline_handler_trailing_comment_and_return_false_matrix() {
    // Inline onclick ending in a line comment compiles,
    // runs, and its return false cancels navigation.
    let mut doc = doc_with(
        "<html><body><p id=\"out\">-</p>\
         <a id=\"lnk\" href=\"/next\" onclick=\"document.getElementById('out').setText('hit'); return false; // done\">go</a>\
         </body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("link agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch");
    let out = doc.get_element_by_id("out").expect("out exists");
    assert_eq!(
        doc.inner_text(out),
        "hit",
        "trailing-comment handler must run"
    );
    assert_eq!(
        report.requested_navigation, None,
        "return false must cancel"
    );
    assert!(report.default_prevented);

    // Plain addEventListener returning false does NOT cancel.
    let mut doc = doc_with("<html><body><a id=\"lnk\" href=\"/next\">go</a></body></html>");
    let mut js = JsRuntime::new(100_000);
    js.eval_script(
        &mut doc,
        "document.getElementById('lnk').addEventListener('click', function () { return false; });",
    )
    .expect("listener setup");
    let target = doc
        .get_element_by_id("lnk")
        .and_then(|id| doc.get(id).agent_id)
        .expect("link agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Click { target })
        .expect("click dispatch");
    assert_eq!(report.requested_navigation.as_deref(), Some("/next"));
    assert!(!report.default_prevented);

    // onsubmit ending in a line comment compiles and its
    // return false cancels the submission navigation.
    let mut doc = doc_with(
        "<html><body><p id=\"flag\">no</p>\
         <form id=\"f\" action=\"/results\" onsubmit=\"document.getElementById('flag').setText('ran'); return false; // stop\">\
         <input id=\"q\" name=\"q\" value=\"rust\"></form></body></html>",
    );
    let mut js = JsRuntime::new(100_000);
    let target = doc
        .get_element_by_id("q")
        .and_then(|id| doc.get(id).agent_id)
        .expect("q agent id");
    let report = js
        .dispatch_synthetic_event(&mut doc, SyntheticEvent::Submit { target })
        .expect("submit dispatch");
    let flag = doc.get_element_by_id("flag").expect("flag exists");
    assert_eq!(
        doc.inner_text(flag),
        "ran",
        "trailing-comment onsubmit must run"
    );
    assert_eq!(
        report.requested_navigation, None,
        "onsubmit return false must cancel"
    );
    assert!(report.default_prevented);
}
