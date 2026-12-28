use crate::*;

#[test]
fn script_with_less_than_operator_parses_intact() {
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><head><script>for (let i = 0; i < 3; i++) { total += i; }</script></head>\
         <body><p id=\"status\">Pending</p>\
         <SCRIPT>var x = 1 < 2;</SCRIPT></body></html>",
    );
    assert_eq!(
        doc.scripts.len(),
        2,
        "both scripts must be collected, got {:?}",
        doc.scripts
    );
    assert_eq!(
        doc.scripts[0],
        "for (let i = 0; i < 3; i++) { total += i; }"
    );
    assert_eq!(doc.scripts[1], "var x = 1 < 2;");
    // Script bodies are never visible DOM text, and elements after a
    // script still parse (the naive '<' scan used to swallow them).
    assert!(
        !doc.inner_text(doc.root).contains("for (let i"),
        "script body must not appear as visible text"
    );
    assert!(
        doc.get_element_by_id("status").is_some(),
        "element after <script> must still parse"
    );
}

#[test]
fn style_body_ignored_and_following_content_parses() {
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><head><style>p { color: red; } a < b { font-weight: bold; }</style></head>\
         <body><p>Hi</p></body></html>",
    );
    assert!(
        doc.scripts.is_empty(),
        "style must not be collected as a script"
    );
    assert_eq!(doc.inner_text(doc.root), "Hi");
}

#[test]
fn style_blocks_collected_in_stylesheets_not_dom_text() {
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><head><style>.a { color: red; }</style></head>\
         <body><p>Hi</p></body></html>",
    );
    assert_eq!(
        doc.stylesheets,
        vec![".a { color: red; }".to_string()],
        "the <style> body must be collected in doc.stylesheets, got {:?}",
        doc.stylesheets
    );
    assert!(
        !doc.inner_text(doc.root).contains(".a"),
        "style text must never appear as visible DOM text, got {:?}",
        doc.inner_text(doc.root)
    );
    assert!(
        !doc.inner_text(doc.root).contains("color: red"),
        "style declarations must never appear as visible DOM text, got {:?}",
        doc.inner_text(doc.root)
    );
    assert!(
        doc.scripts.is_empty(),
        "style must not be collected as a script"
    );
}

#[test]
fn create_append_and_remove_node_updates_tree_without_reusing_agent_ids() {
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><p>Hi</p></body></html>",
    );
    // Detached creation: parentless, but already has an agent id.
    let btn = doc.create_detached_element("button");
    assert_eq!(
        doc.get(btn).parent,
        None,
        "a freshly created element must start detached"
    );
    let first_agent = doc
        .get(btn)
        .agent_id
        .expect("a <button> must get an AgentNodeId on creation");

    // Append: visible under the root.
    doc.append_child(doc.root, btn);
    assert_eq!(doc.get(btn).parent, Some(doc.root));
    assert!(
        doc.get(doc.root).children.contains(&btn),
        "appended button must be in the root's children"
    );

    // Remove: detached again, agent id kept (never reused).
    doc.remove_node(btn);
    assert_eq!(doc.get(btn).parent, None, "removed node must be detached");
    assert!(
        !doc.get(doc.root).children.contains(&btn),
        "removed button must leave the root's children"
    );

    // A second creation allocates a strictly greater agent id.
    let btn2 = doc.create_detached_element("button");
    let second_agent = doc
        .get(btn2)
        .agent_id
        .expect("a second <button> must get an AgentNodeId");
    assert!(
        second_agent.0 > first_agent.0,
        "AgentNodeIds must be monotonic and never reused: first {first_agent:?}, second {second_agent:?}"
    );

    // Root removal and self-append are safe no-ops.
    let root_children_before = doc.get(doc.root).children.clone();
    doc.remove_node(doc.root);
    assert_eq!(doc.get(doc.root).parent, None, "root stays parentless");
    assert_eq!(
        doc.get(doc.root).children,
        root_children_before,
        "remove_node(root) must not touch the root's children"
    );
    doc.append_child(doc.root, doc.root);
    assert_eq!(
        doc.get(doc.root).children,
        root_children_before,
        "append_child(root, root) must be a safe no-op"
    );
    doc.append_child(btn2, btn2);
    assert_eq!(
        doc.get(btn2).parent,
        None,
        "append_child(node, node) must be a safe no-op"
    );
}

#[test]
fn named_anchor_lookup_is_exact_and_connected_in_document_order() {
    let mut doc = Document::parse_simple_html(
        "about:blank",
        "<div name='Spot'></div><a id='first' name='Spot'></a><a id='second' name='Spot'></a>",
    );
    let first = doc.get_element_by_id("first").unwrap();
    assert_eq!(doc.get_anchor_by_name("Spot"), Some(first));
    assert_eq!(doc.get_anchor_by_name("spot"), None);
    assert!(doc.remove_node(first));
    assert_eq!(
        doc.get_anchor_by_name("Spot"),
        doc.get_element_by_id("second")
    );
}

#[test]
fn get_element_by_id_ignores_detached_nodes_and_query_selector_finds_connected() {
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><div id=\"card\" class=\"card\">Box</div>\
         <p id=\"target\" class=\"note\">First</p>\
         <span class=\"note\">Second</span></body></html>",
    );
    let target = doc
        .get_element_by_id("target")
        .expect("connected #target must be found");
    assert_eq!(
        doc.query_selector("#target"),
        Some(target),
        "querySelector('#target') must find the connected node"
    );
    assert_eq!(
        doc.query_selector(".note"),
        Some(target),
        "querySelector('.note') must find the first .note in document order"
    );
    let card = doc.get_element_by_id("card").expect("connected #card");
    assert_eq!(
        doc.query_selector(".card"),
        Some(card),
        "querySelector('.card') must find #card"
    );
    assert_eq!(
        doc.query_selector("p"),
        Some(target),
        "querySelector('p') must find the <p>"
    );
    assert_eq!(
        doc.query_selector("P"),
        Some(target),
        "tag matching must be case-insensitive"
    );

    // Detached nodes are invisible to both queries: remove #target.
    doc.remove_node(target);
    assert_eq!(
        doc.get_element_by_id("target"),
        None,
        "get_element_by_id must not return a removed node (Task 17 quirk)"
    );
    assert_eq!(
        doc.query_selector("#target"),
        None,
        "querySelector('#target') must not return a removed node"
    );
    assert_eq!(
        doc.query_selector("p"),
        None,
        "querySelector('p') must not return a removed <p>"
    );
    let span = doc
        .query_selector(".note")
        .expect("the still-connected <span class=\"note\"> must be found");
    assert_ne!(
        span, target,
        "the remaining .note must be the <span>, not #target"
    );

    // A freshly created detached element is invisible until appended.
    let dyn_btn = doc.create_detached_element("button");
    doc.set_attribute(dyn_btn, "id".to_string(), "dyn".to_string());
    assert_eq!(
        doc.get_element_by_id("dyn"),
        None,
        "a detached element must not be found by id"
    );
    assert_eq!(
        doc.query_selector("#dyn"),
        None,
        "a detached element must not be found by querySelector"
    );
    doc.append_child(doc.root, dyn_btn);
    assert_eq!(
        doc.get_element_by_id("dyn"),
        Some(dyn_btn),
        "an appended element must become findable"
    );
    assert_eq!(
        doc.query_selector("#dyn"),
        Some(dyn_btn),
        "an appended element must become findable by querySelector"
    );

    // Empty and unsupported complex selectors return None cleanly.
    // (Compound `div.card` / `p.note` became supported in PR #72.)
    for bad in [
        "",
        "#",
        ".",
        "div p",
        "div > p",
        "[id=card]",
        "p:first-child",
        "*",
    ] {
        assert_eq!(
            doc.query_selector(bad),
            None,
            "unsupported selector {bad:?} must return None"
        );
    }
    assert_eq!(
        doc.query_selector("#missing"),
        None,
        "a missing id must return None"
    );
    assert_eq!(
        doc.query_selector(".missing"),
        None,
        "a missing class must return None"
    );
    assert_eq!(
        doc.query_selector("table"),
        None,
        "a missing tag must return None"
    );
}

#[test]
fn quoted_greater_than_in_attribute_does_not_truncate_tag() {
    // Bug #50: the start-tag scanner must find the closing '>'
    // outside quoted attribute values, for both quote styles,
    // and keep attributes that follow the quoted value.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <div title=\"2 > 1\" id=\"result\">Pass</div>\
         <p title='a > b' id='single'>Single</p>\
         </body></html>",
    );
    let result = doc
        .get_element_by_id("result")
        .expect("id after a double-quoted '>' must survive parsing");
    assert_eq!(
        doc.get_attribute(result, "title").as_deref(),
        Some("2 > 1"),
        "double-quoted attribute value must keep its '>'"
    );
    assert_eq!(doc.inner_text(result), "Pass");
    let single = doc
        .get_element_by_id("single")
        .expect("id after a single-quoted '>' must survive parsing");
    assert_eq!(
        doc.get_attribute(single, "title").as_deref(),
        Some("a > b"),
        "single-quoted attribute value must keep its '>'"
    );
    assert_eq!(doc.inner_text(single), "Single");
    // An apostrophe inside an unquoted value is part of the
    // value, not a quote opener (PR #67 review P2): the tag
    // must still end at its real '>' and the sibling parse.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><p id=\"name\" title=O'Reilly>Name</p>\
         <p id=\"after\">After</p></body></html>",
    );
    let name = doc
        .get_element_by_id("name")
        .expect("element with unquoted apostrophe value must parse");
    assert_eq!(
        doc.get_attribute(name, "title").as_deref(),
        Some("O'Reilly"),
        "unquoted value must keep its apostrophe"
    );
    assert!(
        doc.get_element_by_id("after").is_some(),
        "sibling after unquoted apostrophe value must survive"
    );
    // An '=' inside an unquoted value is also part of the
    // value; a quote after it must not open quote mode
    // either (PR #67 follow-up review).
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><p id=\"eq\" title=a='b>Eq</p>\
         <p id=\"after2\">After</p></body></html>",
    );
    let eq = doc
        .get_element_by_id("eq")
        .expect("element with '=' in unquoted value must parse");
    assert_eq!(
        doc.get_attribute(eq, "title").as_deref(),
        Some("a='b"),
        "unquoted value must keep its '=' and apostrophe"
    );
    assert!(
        doc.get_element_by_id("after2").is_some(),
        "sibling after '='-in-unquoted-value must survive"
    );
}

#[test]
fn character_references_decode_in_text_and_attributes_not_raw_text() {
    // Bug #64: named + numeric references decode in normal
    // text, title, and quoted attributes; script/style raw
    // bodies stay literal; unknown references stay literal.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><head><title>Tea &amp; Coffee</title>\
         <style>.x::after { content: \"&amp;\"; }</style>\
         <script>var s = \"&amp;\";</script></head>\
         <body><p id=\"label\" title=\"Fish &amp; Chips &#8212; &#x201C;best&#x201D;\">\
         Tea &amp; Coffee &lt;3 &#169; &unknown;</p></body></html>",
    );
    assert_eq!(doc.title, "Tea & Coffee", "title references must decode");
    let label = doc.get_element_by_id("label").expect("#label must parse");
    assert_eq!(
        doc.get_attribute(label, "title").as_deref(),
        Some("Fish & Chips \u{2014} \u{201C}best\u{201D}"),
        "quoted attribute references (named, decimal, hex) must decode"
    );
    assert_eq!(
        doc.inner_text(label),
        "Tea & Coffee <3 \u{00A9} &unknown;",
        "text references must decode; unknown ones stay literal"
    );
    assert!(
        doc.scripts.iter().any(|s| s.contains("\"&amp;\"")),
        "script raw text must not decode, got {:?}",
        doc.scripts
    );
    assert!(
        doc.stylesheets.iter().any(|s| s.contains("\"&amp;\"")),
        "style raw text must not decode, got {:?}",
        doc.stylesheets
    );
}

#[test]
fn nonbreaking_space_class_token_consistent_across_readers_and_writers() {
    // Bug #51: classList tokenizes on ASCII whitespace only
    // (PR #44), so "a\u{a0}b" is ONE token. Class-name
    // queries, selector matching, and legacy class edits
    // must agree instead of splitting on Unicode whitespace.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><div id=\"box\">Box</div></body></html>",
    );
    let box_id = doc.get_element_by_id("box").expect("#box must parse");
    assert!(doc.class_list_add(box_id, "a\u{a0}b"));
    assert!(doc.class_list_contains(box_id, "a\u{a0}b"));
    assert!(
        doc.get_elements_by_class_name(doc.root, "a").is_empty(),
        "half of an NBSP token must not match a class-name query"
    );
    assert_eq!(
        doc.get_elements_by_class_name(doc.root, "a\u{a0}b"),
        vec![box_id],
        "the whole NBSP token must match a class-name query"
    );
    assert_eq!(
        doc.query_selector(".a"),
        None,
        "half of an NBSP token must not match a class selector"
    );
    // An unrelated legacy edit must not split the token.
    doc.add_class(box_id, "other");
    assert!(
        doc.class_list_contains(box_id, "a\u{a0}b"),
        "legacy add_class must preserve the NBSP token, class={:?}",
        doc.get_attribute(box_id, "class")
    );
    assert!(doc.class_list_contains(box_id, "other"));
    doc.remove_class(box_id, "other");
    assert!(
        doc.class_list_contains(box_id, "a\u{a0}b"),
        "legacy remove_class must preserve the NBSP token, class={:?}",
        doc.get_attribute(box_id, "class")
    );
    assert!(!doc.class_list_contains(box_id, "other"));
}

#[test]
fn scoped_query_selector_stops_at_first_match_in_document_order() {
    // Bug #53: find_within must stop at the first match
    // instead of materializing the whole subtree first.
    // Document order is preserved (nested earlier match wins
    // over a later sibling), and a corrupted cycle after the
    // match is never walked.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><div id=\"scope\">\
         <section><span class=\"hit\" id=\"nested\">N</span></section>\
         <span class=\"hit\" id=\"later\">L</span>\
         <div id=\"loopy\"></div>\
         </div></body></html>",
    );
    let scope = doc.get_element_by_id("scope").expect("#scope");
    let nested = doc.get_element_by_id("nested").expect("#nested");
    assert_eq!(
        doc.query_selector_within(scope, ".hit"),
        Some(nested),
        "first match in document order must win"
    );
    // Corrupt the tree: #loopy becomes its own child. A
    // whole-subtree walk would never terminate; an
    // early-exit search returns before reaching it.
    let loopy = doc.get_element_by_id("loopy").expect("#loopy");
    doc.nodes[loopy.0].children.push(loopy);
    assert_eq!(
        doc.query_selector_within(scope, ".hit"),
        Some(nested),
        "search must return at the first match without walking the rest"
    );
    assert_eq!(
        doc.query_selector_within(scope, ".missing"),
        None,
        "no-match search must terminate even on a corrupted cycle"
    );
}

#[test]
fn removing_focused_element_clears_focus_before_reinsertion() {
    // Bug #48: removal (of the element or an ancestor) must
    // clear focus, so reinsertion without an explicit focus
    // call does not resurrect it. Ordinary connected moves
    // keep focus.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><div id=\"wrap\"><input id=\"field\" type=\"text\"></div>\
         <div id=\"elsewhere\"></div></body></html>",
    );
    let field = doc.get_element_by_id("field").expect("#field");
    let wrap = doc.get_element_by_id("wrap").expect("#wrap");
    let elsewhere = doc.get_element_by_id("elsewhere").expect("#elsewhere");
    let body = doc.body_element().expect("body");

    assert!(doc.focus_element(field));
    assert_eq!(doc.active_element(), Some(field));
    // Connected move: focus survives.
    doc.append_child(elsewhere, field);
    assert_eq!(
        doc.active_element(),
        Some(field),
        "moving within the connected tree must keep focus"
    );
    // Remove an ancestor of the focused element.
    doc.append_child(wrap, field);
    assert!(doc.remove_node(wrap));
    assert_eq!(
        doc.active_element(),
        Some(body),
        "removing a focused element's ancestor must clear focus"
    );
    // Reinsert without focus(): must stay unfocused.
    doc.append_child(body, wrap);
    assert_eq!(
        doc.active_element(),
        Some(body),
        "reinsertion must not restore old focus"
    );
    assert!(!doc.get(field).focused, "focused flag must be cleared");
    // Explicit focus works again; direct removal clears too.
    assert!(doc.focus_element(field));
    assert!(doc.remove_node(field));
    doc.append_child(body, field);
    assert_eq!(
        doc.active_element(),
        Some(body),
        "direct removal + reinsertion must not restore focus"
    );
    // Connected -> detached move clears focus too.
    assert!(doc.focus_element(field));
    let detached_parent = doc.create_detached_element("div");
    doc.append_child(detached_parent, field);
    doc.append_child(body, field);
    assert_eq!(
        doc.active_element(),
        Some(body),
        "connected-to-detached move must clear focus"
    );
    // detach_all_children path (replaceChildren) clears focus.
    assert!(doc.focus_element(field));
    assert!(doc.replace_children(body, None));
    doc.append_child(body, field);
    assert_eq!(
        doc.active_element(),
        Some(body),
        "replaceChildren detaching the focused element must clear focus"
    );
}

// ---- PR #71 Tier 1: HTML5 tree-construction quirks + DoS caps ----

fn tag_of(doc: &Document, id: DomNodeId) -> String {
    doc.tag_name(id).unwrap_or_default()
}

#[test]
fn implicit_structure_fragment_gets_html_head_body() {
    // A bare fragment gains the spec's implicit html/head/body;
    // content lands in body, documentElement/body/head resolve.
    let doc = Document::parse_simple_html("https://example.test/", "<p id=\"x\">Hi</p>");
    let html = doc.document_element().expect("implicit <html>");
    assert_eq!(tag_of(&doc, html), "HTML");
    let head = doc.head_element().expect("implicit <head>");
    assert_eq!(tag_of(&doc, head), "HEAD");
    let body = doc.body_element().expect("implicit <body>");
    assert_eq!(tag_of(&doc, body), "BODY");
    let p = doc.get_element_by_id("x").expect("#x must parse");
    assert_eq!(
        doc.get(p).parent,
        Some(body),
        "fragment content must land in body"
    );
    assert_eq!(doc.inner_text(body), "Hi");
}

#[test]
fn implicit_structure_head_content_moves_to_head() {
    // <title>/<meta> before any body content go to the implicit
    // head; the title still populates Document::title and does
    // not become visible body text.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<title>T &amp; C</title><meta charset=\"utf-8\"><p>Body</p>",
    );
    assert_eq!(doc.title, "T & C");
    let head = doc.head_element().expect("implicit <head>");
    assert!(
        doc.get_elements_by_tag_name(head, "title").len() == 1,
        "title element must be in head"
    );
    let body = doc.body_element().expect("implicit <body>");
    assert_eq!(doc.inner_text(body), "Body");
}

#[test]
fn void_elements_do_not_swallow_following_siblings() {
    // Void elements (br/img/input/hr) never become parents of
    // following content, and form state is derived as before.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<div id=\"d\">a<br>b<img id=\"i\" src=\"x.png\">c\
         <input id=\"cb\" type=\"checkbox\" checked><hr><span id=\"s\">tail</span></div>",
    );
    let d = doc.get_element_by_id("d").expect("#d");
    let span = doc.get_element_by_id("s").expect("#s");
    assert_eq!(
        doc.get(span).parent,
        Some(d),
        "span must be a child of the div, not of a void element"
    );
    let img = doc.get_element_by_id("i").expect("#i");
    assert!(
        doc.get(img).children.is_empty(),
        "img must have no children"
    );
    assert_eq!(doc.get_attribute(img, "src").as_deref(), Some("x.png"));
    let cb = doc.get_element_by_id("cb").expect("#cb");
    assert!(
        doc.node_checked(cb),
        "checked attribute must set checked state"
    );
    assert_eq!(doc.inner_text(d), "a b c tail");
}

#[test]
fn entities_named_numeric_and_nbsp_decode() {
    // Full WHATWG character references: named, decimal, hex,
    // and &nbsp; (U+00A0, preserved inside the text run).
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p id=\"e\">Fish &amp; Chips&nbsp;Menu &#169; &#x2014; &copy;</p>",
    );
    let e = doc.get_element_by_id("e").expect("#e");
    assert_eq!(
        doc.inner_text(e),
        "Fish & Chips\u{00A0}Menu \u{00A9} \u{2014} \u{00A9}"
    );
}

#[test]
fn malformed_nesting_recovers_without_losing_text() {
    // Misnested formatting elements (adoption agency) and
    // unclosed <p>/<li> (implied end tags) recover per spec:
    // all text survives, siblings are not swallowed.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p id=\"a\">one<p id=\"b\">two<ul><li>first<li>second</ul>\
         <b><i>bold-italic</b>italic-only</i><p id=\"c\">three",
    );
    let a = doc.get_element_by_id("a").expect("#a");
    let b = doc.get_element_by_id("b").expect("#b");
    assert_eq!(doc.inner_text(a), "one", "second <p> must close the first");
    assert_eq!(doc.inner_text(b), "two");
    let items = doc.query_selector_all("li");
    assert_eq!(items.len(), 2, "implied </li> must split items");
    assert_eq!(doc.inner_text(items[0]), "first");
    assert_eq!(doc.inner_text(items[1]), "second");
    let body = doc.body_element().expect("body");
    let text = doc.inner_text(body);
    assert!(
        text.contains("bold-italic"),
        "misnested text must survive: {text:?}"
    );
    assert!(
        text.contains("italic-only"),
        "misnested text must survive: {text:?}"
    );
    assert!(
        text.contains("three"),
        "unclosed trailing <p> text must survive: {text:?}"
    );
}

#[test]
fn duplicate_attributes_first_value_wins() {
    // Spec: later duplicates of an attribute are dropped.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p id=\"first\" id=\"second\" class=\"a\" class=\"b\">x</p>",
    );
    let p = doc.get_element_by_id("first").expect("first id must win");
    assert_eq!(doc.get_attribute(p, "class").as_deref(), Some("a"));
    assert!(doc.get_element_by_id("second").is_none());
}

#[test]
fn unclosed_tags_at_eof_still_produce_tree() {
    // EOF inside open elements (and inside a tag) must not
    // panic or lose the already-parsed content.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<div id=\"outer\"><span id=\"inner\">deep text",
    );
    let inner = doc.get_element_by_id("inner").expect("#inner");
    assert_eq!(doc.inner_text(inner), "deep text");
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p id=\"ok\">fine</p><div class=\"unterminated",
    );
    assert!(
        doc.get_element_by_id("ok").is_some(),
        "content before EOF-truncated tag must survive"
    );
}

#[test]
fn deep_nesting_hostile_input_is_capped_not_crashing() {
    // 100k nested divs: depth cap drops the deep subtree;
    // parsing, text collection, and queries complete without
    // stack overflow or panic, and shallow content survives.
    let mut html = String::from("<p id=\"shallow\">top</p>");
    for _ in 0..100_000 {
        html.push_str("<div>");
    }
    html.push_str("bottom");
    let doc = Document::parse_simple_html("https://example.test/", &html);
    assert!(doc.get_element_by_id("shallow").is_some());
    assert!(
        doc.nodes.len() <= MAX_HTML_ARENA_NODES + 1,
        "arena must stay bounded, got {}",
        doc.nodes.len()
    );
    // Attached depth never exceeds the cap (iterative walk).
    let mut max_depth = 0usize;
    let mut stack = vec![(doc.root, 0usize)];
    while let Some((id, d)) = stack.pop() {
        max_depth = max_depth.max(d);
        for &child in &doc.get(id).children {
            stack.push((child, d + 1));
        }
    }
    assert!(
        max_depth <= MAX_HTML_DEPTH,
        "attached depth {max_depth} exceeds cap"
    );
    let body = doc.body_element().expect("body");
    assert!(doc.inner_text(body).contains("top"));
}

#[test]
fn wide_sibling_flood_hostile_input_is_capped_not_crashing() {
    // 400k sibling elements: arena cap bounds allocation
    // (dummy aliasing past the cap); parse completes and the
    // early, attached content is queryable.
    let mut html = String::from("<p id=\"early\">early</p>");
    for _ in 0..400_000 {
        html.push_str("<span>x</span>");
    }
    let doc = Document::parse_simple_html("https://example.test/", &html);
    assert!(
        doc.nodes.len() <= MAX_HTML_ARENA_NODES + 1,
        "arena must stay bounded, got {}",
        doc.nodes.len()
    );
    assert!(doc.get_element_by_id("early").is_some());
    assert!(doc.body_element().is_some());
}

#[test]
fn foster_parenting_table_text_moves_before_table() {
    // Character data inside <table> but outside cells is
    // foster-parented before the table (spec), not lost and
    // not left inside the table.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<div id=\"wrap\">before<table id=\"t\">stray<tr><td>cell</td></tr></table>after</div>",
    );
    let wrap = doc.get_element_by_id("wrap").expect("#wrap");
    let text = doc.inner_text(wrap);
    assert_eq!(
        text, "before stray cell after",
        "foster-parented text order: {text:?}"
    );
    let table = doc.get_element_by_id("t").expect("#t");
    assert_eq!(
        doc.inner_text(table),
        "cell",
        "stray text must not stay in the table"
    );
}

#[test]
fn template_contents_are_inert_not_in_tree() {
    // <template> children live in detached template contents:
    // not queryable, not visible text, scripts not collected.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<template><p id=\"inside\">hidden</p><script>evil()</script></template><p id=\"outside\">shown</p>",
    );
    assert!(
        doc.get_element_by_id("inside").is_none(),
        "template content must not be in the tree"
    );
    assert!(doc.get_element_by_id("outside").is_some());
    assert!(
        doc.scripts.is_empty(),
        "template scripts must not be collected"
    );
    let body = doc.body_element().expect("body");
    assert_eq!(doc.inner_text(body), "shown");
}
#[test]
fn selector_unicode_id_class_query_matches_and_cascade_parse() {
    // Dot PR #71 P2: non-ASCII id/class must parse and match
    // everywhere the unified grammar is used.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<div id=\"café\" class=\"日本語 a\u{a0}b\">x</div>",
    );
    let node = doc.get_element_by_id("café").expect("unicode id node");
    assert_eq!(doc.query_selector("#café"), Some(node));
    assert_eq!(doc.query_selector(".日本語"), Some(node));
    assert_eq!(doc.query_selector(".a\u{a0}b"), Some(node));
    assert!(doc.matches_selector(node, "#café"));
    assert!(doc.matches_selector(node, ".日本語"));
    assert_eq!(doc.closest(node, ".日本語"), Some(node));
    // Cascade side: stylesheet selector parse accepts them too.
    assert!(crate::CssSelector::parse("#café").is_some());
    assert!(crate::CssSelector::parse(".日本語").is_some());
    let sheet = crate::style_parser::Stylesheet::parse(".日本語 { color: #ff0000; }");
    assert_eq!(sheet.rules.len(), 1);
    // ASCII punctuation still rejected.
    assert!(crate::CssSelector::parse("#a$b").is_none());
}

#[test]
fn selector_compound_tag_class_matches_only_both() {
    let sel = crate::CssSelector::parse("div.card").expect("compound parses");
    assert!(sel.matches("div", &["card", "wide"], None));
    assert!(!sel.matches("span", &["card"], None), "tag must match");
    assert!(!sel.matches("div", &["wide"], None), "class must match");
    let sel = crate::CssSelector::parse("div#hero.card").expect("compound parses");
    assert!(sel.matches("DIV", &["card"], Some("hero")));
    assert!(!sel.matches("div", &["card"], Some("other")));
    assert_eq!(sel.specificity(), (1, 1, 1));
    // Eleven classes must not beat one id (tuple, not 1/10/100).
    let many = crate::CssSelector::parse(".a.b.c.d.e.f.g.h.i.j.k").expect("classes parse");
    assert!(many.specificity() < crate::CssSelector::parse("#x").unwrap().specificity());
    assert!(
        crate::CssSelector::parse("div .card").is_none(),
        "combinators deferred"
    );
    assert!(
        crate::CssSelector::parse("a:hover").is_none(),
        "other pseudo-classes unsupported"
    );
}

#[test]
fn cascade_id_beats_class_beats_tag_regardless_of_order() {
    use crate::style_parser::{cascaded_style, Stylesheet};
    use std::collections::HashMap;
    // Highest specificity first in source order: order must not rescue tag/class.
    let sheet = Stylesheet::parse(
        "#cta { width: 160px; } .primary { width: 120px; } button { width: 80px; }",
    );
    let mut attrs = HashMap::new();
    attrs.insert("id".to_string(), "cta".to_string());
    attrs.insert("class".to_string(), "primary".to_string());
    let style = cascaded_style("button", &attrs, &sheet, 1280.0);
    assert_eq!(
        style.width,
        Some(crate::style_parser::DimensionSpec::Length(160.0))
    );
    attrs.remove("id");
    let style = cascaded_style("button", &attrs, &sheet, 1280.0);
    assert_eq!(
        style.width,
        Some(crate::style_parser::DimensionSpec::Length(120.0))
    );
    attrs.remove("class");
    let style = cascaded_style("button", &attrs, &sheet, 1280.0);
    assert_eq!(
        style.width,
        Some(crate::style_parser::DimensionSpec::Length(80.0))
    );
}

#[test]
fn cascade_equal_specificity_later_rule_wins() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(".a { width: 10px; } .b { width: 20px; }");
    let mut attrs = HashMap::new();
    attrs.insert("class".to_string(), "a b".to_string());
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(20.0))
    );
}

#[test]
fn cascade_inline_style_beats_stylesheet_id() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("#cta { width: 160px; }");
    let mut attrs = HashMap::new();
    attrs.insert("id".to_string(), "cta".to_string());
    attrs.insert("style".to_string(), "width: 42px".to_string());
    assert_eq!(
        cascaded_style("button", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(42.0))
    );
}

#[test]
fn query_selector_and_cascade_share_selector_grammar() {
    // Regression for the unification: a compound selector must
    // behave identically in querySelector and in the cascade.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<div class=\"card\">a</div><span class=\"card\">b</span>",
    );
    let div = doc
        .query_selector("div.card")
        .expect("compound query matches div");
    assert!(doc.matches_selector(div, "div.card"));
    assert_eq!(
        doc.query_selector("span.card").map(|n| n != div),
        Some(true)
    );
    let sheet = crate::style_parser::Stylesheet::parse("div.card { width: 33px; }");
    assert_eq!(sheet.rules.len(), 1);
    assert!(sheet.rules[0].selector.matches("div", &["card"], None));
    assert!(!sheet.rules[0].selector.matches("span", &["card"], None));
}

#[test]
fn stylesheet_brace_inside_string_does_not_end_rule() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    // A `}` inside a quoted string must not close the block:
    // the width after it still applies, and the next rule parses.
    let sheet = Stylesheet::parse("div { content: \"} ; {\"; width: 44px; } p { width: 55px; }");
    let attrs = HashMap::new();
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(44.0))
    );
    assert_eq!(
        cascaded_style("p", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(55.0))
    );
}

#[test]
fn stylesheet_comment_inside_declaration_is_ignored() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { width: /* wide */ 44px /* px */; /* height: 1px; */ height: 22px; }",
    );
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.width, Some(DimensionSpec::Length(44.0)));
    assert_eq!(style.height, Some(DimensionSpec::Length(22.0)));
}

#[test]
fn stylesheet_escaped_char_in_ident_is_decoded() {
    // `.a\:b` is the class literally named `a:b`; `.\63 afe`
    // is class `cafe`. Both must match via the cascade and
    // via querySelector's string grammar.
    let sheet =
        crate::style_parser::Stylesheet::parse(r".a\:b { width: 11px; } .\63 afe { width: 22px; }");
    assert_eq!(sheet.rules.len(), 2, "rules: {:?}", sheet.rules);
    assert!(sheet.rules[0].selector.matches("div", &["a:b"], None));
    assert!(sheet.rules[1].selector.matches("div", &["cafe"], None));
    let doc = Document::parse_simple_html("https://example.test/", "<div class=\"a:b\">x</div>");
    assert!(doc.query_selector(r".a\:b").is_some());
}

#[test]
fn stylesheet_unclosed_block_recovers_at_eof() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { width: 44px; height: 22px;");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.width, Some(DimensionSpec::Length(44.0)));
    assert_eq!(style.height, Some(DimensionSpec::Length(22.0)));
}

#[test]
fn stylesheet_invalid_declaration_skipped_siblings_apply() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { width: ; height: 22px; bogus; color: #ff0000; }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.width, None);
    assert_eq!(style.height, Some(DimensionSpec::Length(22.0)));
    assert_eq!(style.color.map(|c| c.r), Some(255));
}

#[test]
fn cascade_important_declaration_beats_inline_normal() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("#cta { width: 160px !important; }");
    let mut attrs = HashMap::new();
    attrs.insert("id".to_string(), "cta".to_string());
    attrs.insert("style".to_string(), "width: 42px".to_string());
    assert_eq!(
        cascaded_style("button", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(160.0)),
        "stylesheet !important beats normal inline"
    );
    attrs.insert("style".to_string(), "width: 42px !important".to_string());
    assert_eq!(
        cascaded_style("button", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(42.0)),
        "inline !important beats stylesheet !important"
    );
}

#[test]
fn selector_list_one_invalid_keeps_valid_siblings() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    // Deliberate deviation from CSS L3 (whole list dropped):
    // `a:hover` is outside the grammar, `a` still applies.
    let sheet = Stylesheet::parse("a:hover, a { width: 33px; }");
    assert_eq!(sheet.rules.len(), 1);
    assert_eq!(
        cascaded_style("a", &HashMap::new(), &sheet, 1280.0).width,
        Some(DimensionSpec::Length(33.0))
    );
}

#[test]
fn diagnostics_unknown_property_recorded_not_fatal() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use ipc_proto::types::DomEpoch;
    use std::collections::HashMap;
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let sheet = Stylesheet::parse_with_diagnostics(
        "div { frobnicate: yes; width: banana; width: 44px; } @import \"x.css\"; @font-face { font-family: x; }",
        DomEpoch(1),
        &mut diag,
    );
    // Parsing and cascade still work; nothing was fatal.
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).width,
        Some(DimensionSpec::Length(44.0))
    );
    assert_eq!(
        diag.count_of(DiagKind::UnsupportedProperty, "frobnicate"),
        1
    );
    assert_eq!(diag.count_of(DiagKind::InvalidDeclaration, "width"), 1);
    assert_eq!(diag.count_of(DiagKind::UnsupportedAtRule, "import"), 1);
    assert_eq!(diag.count_of(DiagKind::UnsupportedAtRule, "font-face"), 1);
    // @charset is silent.
    let mut diag2 = CssDiagnostics::new(DomEpoch(1));
    let _ = Stylesheet::parse_with_diagnostics(
        "@charset \"utf-8\"; div { width: 1px; }",
        DomEpoch(1),
        &mut diag2,
    );
    diag2.assert_no_diagnostics();
}

#[test]
fn diagnostics_cap_256_unique_keys_then_truncated_counter() {
    use crate::diagnostics::{CssDiagnostics, DiagKind, MAX_DIAGNOSTIC_ENTRIES};
    use ipc_proto::types::DomEpoch;
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    for i in 0..300 {
        diag.record(DiagKind::UnsupportedProperty, &format!("prop-{i}"));
    }
    // Duplicates bump count, not entries.
    diag.record(DiagKind::UnsupportedProperty, "prop-0");
    assert_eq!(diag.entries().len(), MAX_DIAGNOSTIC_ENTRIES);
    assert_eq!(diag.dropped(), 44);
    assert!(diag.is_truncated());
    assert_eq!(diag.count_of(DiagKind::UnsupportedProperty, "prop-0"), 2);
    // Keys are capped at 64 bytes.
    let mut diag2 = CssDiagnostics::new(DomEpoch(1));
    diag2.record(DiagKind::UnsupportedProperty, &"x".repeat(500));
    assert!(diag2.entries()[0].key.len() <= 64);
}

#[test]
fn diagnostics_reset_on_new_epoch() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::Stylesheet;
    use ipc_proto::types::DomEpoch;
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let _ = Stylesheet::parse_with_diagnostics("div { frobnicate: yes; }", DomEpoch(1), &mut diag);
    assert!(!diag.is_empty());
    // Same epoch accumulates.
    let _ = Stylesheet::parse_with_diagnostics("p { frobnicate: yes; }", DomEpoch(1), &mut diag);
    assert_eq!(
        diag.count_of(DiagKind::UnsupportedProperty, "frobnicate"),
        2
    );
    // New epoch resets: diagnostics do not cross navigation.
    let _ = Stylesheet::parse_with_diagnostics("div { width: 1px; }", DomEpoch(2), &mut diag);
    diag.assert_no_diagnostics();
    assert_eq!(diag.epoch(), DomEpoch(2));
}

#[test]
fn stylesheet_oversized_input_rejected_whole_with_diagnostic() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::{Stylesheet, MAX_CSS_RULES, MAX_STYLESHEET_BYTES};
    use ipc_proto::types::DomEpoch;
    // Hostile: one sheet past the byte cap (rejected whole,
    // not prefix-parsed) plus 100k tiny rules in a second
    // sheet (rule cap stops emission). Bounded throughout.
    let oversized = format!(
        "div {{ width: 1px; }} /* {} */",
        "x".repeat(MAX_STYLESHEET_BYTES)
    );
    let mut many_rules = String::new();
    for i in 0..100_000 {
        many_rules.push_str(&format!(".c{i} {{ width: 1px; }}"));
    }
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let sheet =
        Stylesheet::parse_all_with_diagnostics(&[oversized, many_rules], DomEpoch(1), &mut diag);
    assert!(
        sheet.rules.len() <= MAX_CSS_RULES,
        "rules capped, got {}",
        sheet.rules.len()
    );
    assert!(
        !sheet
            .rules
            .iter()
            .any(|r| r.selector == crate::CssSelector::Tag("div".into())),
        "oversized sheet rejected whole: its div rule must not appear"
    );
    assert!(diag.has_kind(DiagKind::Truncated));
    assert!(diag.entries().len() <= 256);
}

#[test]
fn media_max_width_matches_below_viewport_only() {
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { width: 100px; } \
         @media (max-width: 600px) { div { width: 50px; } } \
         @media (min-width: 601px) and (max-width: 900px) { div { height: 10px; } }",
    );
    let attrs = HashMap::new();
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 500.0).width,
        Some(DimensionSpec::Length(50.0)),
        "max-width rule applies below the breakpoint"
    );
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 1280.0).width,
        Some(DimensionSpec::Length(100.0)),
        "max-width rule does not apply above the breakpoint"
    );
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 800.0).height,
        Some(DimensionSpec::Length(10.0)),
        "and-combined range matches inside it"
    );
    assert_eq!(cascaded_style("div", &attrs, &sheet, 1280.0).height, None);
    assert_eq!(cascaded_style("div", &attrs, &sheet, 500.0).height, None);
}

#[test]
fn media_unknown_query_never_matches_and_reports_diagnostic() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use ipc_proto::types::DomEpoch;
    use std::collections::HashMap;
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let sheet = Stylesheet::parse_with_diagnostics(
        "@media (hover: hover) { div { width: 50px; } } div { width: 100px; }",
        DomEpoch(1),
        &mut diag,
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 500.0).width,
        Some(DimensionSpec::Length(100.0)),
        "unknown media feature never matches"
    );
    assert_eq!(diag.count_of(DiagKind::UnsupportedMediaQuery, "hover"), 1);
}

#[test]
fn margin_auto_horizontal_centers_via_spacing_auto() {
    use crate::style_parser::{cascaded_style, LengthSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { margin: 20px auto; max-width: 600px; } p { margin-left: auto; margin-right: auto; }",
    );
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(
        style.margin,
        [
            LengthSpec::Px(20.0),
            LengthSpec::Auto,
            LengthSpec::Px(20.0),
            LengthSpec::Auto
        ]
    );
    assert_eq!(
        style.max_width,
        Some(crate::style_parser::DimensionSpec::Length(600.0))
    );
    let style = cascaded_style("p", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.margin[1], LengthSpec::Auto);
    assert_eq!(style.margin[3], LengthSpec::Auto);
    // Padding auto is invalid and must not become Auto.
    let sheet = Stylesheet::parse("div { padding: auto; }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.padding, [LengthSpec::Px(0.0); 4]);
}

#[test]
fn length_em_resolves_against_parent_font_size() {
    use crate::style_parser::{parse_style, resolve_style, LengthSpec};
    use std::collections::HashMap;
    let mut parent_attrs = HashMap::new();
    parent_attrs.insert("style".to_string(), "font-size: 20px".to_string());
    let parent = resolve_style(parse_style(&parent_attrs), None);
    assert_eq!(parent.font_size_px, 20.0);
    // Inherited font size: margin 2em = 40px.
    let mut attrs = HashMap::new();
    attrs.insert("style".to_string(), "margin: 2em; width: 10rem".to_string());
    let child = resolve_style(parse_style(&attrs), Some(&parent));
    assert_eq!(child.parsed.margin, [LengthSpec::Px(40.0); 4]);
    assert_eq!(
        child.parsed.width,
        Some(crate::style_parser::DimensionSpec::Length(160.0)),
        "rem resolves against the 16px root"
    );
    // font-size em is relative to the parent; other em
    // lengths then use the element's own font size.
    let mut attrs = HashMap::new();
    attrs.insert(
        "style".to_string(),
        "font-size: 1.5em; margin: 1em".to_string(),
    );
    let child = resolve_style(parse_style(&attrs), Some(&parent));
    assert_eq!(child.font_size_px, 30.0);
    assert_eq!(child.parsed.margin, [LengthSpec::Px(30.0); 4]);
}

#[test]
fn border_radius_parsed_and_cascaded() {
    use crate::style_parser::{cascaded_style, LengthSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { border-radius: 8px; } .card { border-radius: 0.5em; }");
    let mut attrs = HashMap::new();
    attrs.insert("class".to_string(), "card".to_string());
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.border_radius, Some(LengthSpec::Em(0.5)));
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.border_radius, Some(LengthSpec::Px(8.0)));
}

#[test]
fn stylesheet_deeply_nested_media_capped_without_stack_overflow() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::{Stylesheet, MAX_MEDIA_DEPTH};
    use ipc_proto::types::DomEpoch;
    let depth = MAX_MEDIA_DEPTH + 40;
    let mut css = String::new();
    for _ in 0..depth {
        css.push_str("@media screen { ");
    }
    css.push_str("div { width: 1px; }");
    for _ in 0..depth {
        css.push_str(" }");
    }
    css.push_str(" p { width: 2px; }");
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let sheet = Stylesheet::parse_with_diagnostics(&css, DomEpoch(1), &mut diag);
    assert!(diag.has_kind(DiagKind::Truncated), "depth cap recorded");
    assert!(
        sheet
            .rules
            .iter()
            .any(|r| r.selector == crate::CssSelector::Tag("p".into())),
        "rule after the nested block still parses"
    );
    assert!(
        !sheet
            .rules
            .iter()
            .any(|r| r.selector == crate::CssSelector::Tag("div".into())),
        "rule past the depth cap is skipped"
    );
}

#[test]
fn selector_link_visited_example_com_rule_zero_diagnostics() {
    // Mailbox prep-#72 refinement: example.com literally uses
    // `a:link, a:visited { color: #38488f; }`. :link must
    // style <a href>, :visited is recognised but never
    // matches, and neither emits a diagnostic (the #73 golden
    // fixture gate is zero diagnostics).
    use crate::diagnostics::CssDiagnostics;
    use crate::style_parser::{cascaded_style, Stylesheet};
    use ipc_proto::types::DomEpoch;
    use std::collections::HashMap;
    let mut diag = CssDiagnostics::new(DomEpoch(1));
    let sheet = Stylesheet::parse_with_diagnostics(
        "a:link, a:visited { color: #38488f; }",
        DomEpoch(1),
        &mut diag,
    );
    diag.assert_no_diagnostics();
    assert_eq!(sheet.rules.len(), 2);
    let mut attrs = HashMap::new();
    attrs.insert("href".to_string(), "https://example.test/".to_string());
    let style = cascaded_style("a", &attrs, &sheet, 1280.0);
    assert_eq!(
        style.color.map(|c| (c.r, c.g, c.b)),
        Some((0x38, 0x48, 0x8f))
    );
    // No href: :link does not match, :visited never does.
    let style = cascaded_style("a", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.color, None);
    // querySelector shares the grammar.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<a href=\"/x\">link</a><a>plain</a>",
    );
    assert!(doc.query_selector("a:link").is_some());
    assert!(doc.query_selector("a:visited").is_none());
}

#[test]
fn cascade_invalid_declaration_preserves_valid_fallback() {
    // Dot PR #72 P2: invalid values are dropped, not applied
    // as resets — in stylesheet and inline paths alike.
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { width: 100px; max-width: 480px; color: #ff0000; } \
         .x { width: banana; max-width: banana; color: banana; }",
    );
    let mut attrs = HashMap::new();
    attrs.insert("class".to_string(), "x".to_string());
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.width, Some(DimensionSpec::Length(100.0)));
    assert_eq!(style.max_width, Some(DimensionSpec::Length(480.0)));
    assert_eq!(style.color.map(|c| c.r), Some(255));
    // Inline invalid does not erase the stylesheet winner.
    attrs.insert("style".to_string(), "width: banana".to_string());
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.width, Some(DimensionSpec::Length(100.0)));
    // Valid resets still reset.
    attrs.insert(
        "style".to_string(),
        "width: auto; max-width: none".to_string(),
    );
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.width, None);
    assert_eq!(style.max_width, None);
}

#[test]
fn selector_standalone_link_pseudo_matches_anchor_with_href() {
    // Dot PR #72 P2: `:link` alone is a valid compound.
    use crate::style_parser::{cascaded_style, Stylesheet};
    use std::collections::HashMap;
    let sel = crate::CssSelector::parse(":link").expect("standalone :link parses");
    assert!(sel.matches_element("a", &[], None, true));
    assert!(!sel.matches_element("a", &[], None, false));
    assert!(!sel.matches_element("div", &[], None, true));
    let visited = crate::CssSelector::parse(":visited").expect(":visited parses");
    assert!(!visited.matches_element("a", &[], None, true));
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<a href=\"/x\">link</a><a>plain</a>",
    );
    let found = doc.query_selector(":link").expect("querySelector :link");
    assert_eq!(doc.inner_text(found), "link");
    assert!(doc.query_selector(":visited").is_none());
    let sheet = Stylesheet::parse(":link { color: #38488f; }");
    assert_eq!(sheet.rules.len(), 1);
    let mut attrs = HashMap::new();
    attrs.insert("href".to_string(), "/x".to_string());
    let style = cascaded_style("a", &attrs, &sheet, 1280.0);
    assert_eq!(
        style.color.map(|c| (c.r, c.g, c.b)),
        Some((0x38, 0x48, 0x8f))
    );
    let style = cascaded_style("a", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.color, None);
}

#[test]
fn stylesheet_deeply_nested_value_rejected_siblings_apply() {
    // Dot PR #72 re-review P2: value reconstruction recursion
    // is explicitly bounded; over-limit input is rejected
    // cleanly and subsequent declarations/rules still apply.
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let deep = format!("{}1px{}", "f(".repeat(1000), ")".repeat(1000));
    let css = format!("div {{ width: {deep}; height: 22px; }} p {{ width: 33px; }}");
    let sheet = Stylesheet::parse(&css);
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.width, None, "over-limit nested value rejected");
    assert_eq!(
        style.height,
        Some(DimensionSpec::Length(22.0)),
        "sibling declaration still applies"
    );
    assert_eq!(
        cascaded_style("p", &HashMap::new(), &sheet, 1280.0).width,
        Some(DimensionSpec::Length(33.0)),
        "subsequent rule still applies"
    );
    // Reasonable nesting (rgb()) is unaffected.
    let sheet = Stylesheet::parse("div { color: rgb(255, 0, 0); }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.color.map(|c| c.r), Some(255));
}

#[test]
fn z_index_auto_after_numeric_resets_to_none() {
    // Issue #73: `z-index: auto` is the valid initial value and
    // must reset an earlier numeric winner, not be dropped.
    use crate::style_parser::{cascaded_style, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { z-index: 5; } div { z-index: auto; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).z_index,
        None,
        "later z-index:auto resets the earlier numeric value"
    );
    // Keyword case is insignificant.
    let sheet = Stylesheet::parse("div { z-index: 5; z-index: AUTO; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).z_index,
        None,
        "z-index:AUTO also resets"
    );
    // An invalid value still keeps the earlier winner.
    let sheet = Stylesheet::parse("div { z-index: 5; z-index: bogus; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).z_index,
        Some(5),
        "invalid z-index keeps the fallback"
    );
}

#[test]
fn media_query_mixed_case_and_matches_inside_range() {
    // Issue #74: the `and` keyword is ASCII case-insensitive;
    // mixed-case forms must conjoin conditions like `and`/`AND`.
    use crate::style_parser::{cascaded_style, DimensionSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { width: 100px; } \
         @media (min-width: 601px) AnD (max-width: 900px) { div { width: 50px; } } \
         @media screen aNd (max-width: 600px) { div { height: 10px; } }",
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 800.0).width,
        Some(DimensionSpec::Length(50.0)),
        "AnD-combined range matches inside it"
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).width,
        Some(DimensionSpec::Length(100.0)),
        "AnD-combined range does not match above it"
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 500.0).height,
        Some(DimensionSpec::Length(10.0)),
        "screen aNd (max-width) matches below the breakpoint"
    );
    // Every spelling behaves identically on both sides of the
    // range thresholds.
    for spelling in ["and", "AND", "AnD", "aNd"] {
        let css = format!(
            "div {{ width: 100px; }} \
             @media (min-width: 601px) {spelling} (max-width: 900px) \
             {{ div {{ width: 50px; }} }}"
        );
        let sheet = Stylesheet::parse(&css);
        assert_eq!(
            cascaded_style("div", &HashMap::new(), &sheet, 800.0).width,
            Some(DimensionSpec::Length(50.0)),
            "{spelling}: matches inside the range"
        );
        assert_eq!(
            cascaded_style("div", &HashMap::new(), &sheet, 500.0).width,
            Some(DimensionSpec::Length(100.0)),
            "{spelling}: no match below the range"
        );
        assert_eq!(
            cascaded_style("div", &HashMap::new(), &sheet, 1280.0).width,
            Some(DimensionSpec::Length(100.0)),
            "{spelling}: no match above the range"
        );
    }
    // Unknown features still never match, mixed-case `and` or not,
    // and `and` inside a longer ident is not a conjunction.
    let sheet = Stylesheet::parse(
        "div { width: 100px; } \
         @media (hover: hover) AnD (max-width: 600px) { div { width: 50px; } } \
         @media (orientation: landscape) { div { height: 10px; } }",
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 500.0).width,
        Some(DimensionSpec::Length(100.0)),
        "unknown feature with AnD still never matches"
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 500.0).height,
        None
    );
}

#[test]
fn opacity_percentage_value_applies_as_fraction() {
    // Issue #75: `opacity: 50%` is a valid <alpha-value> and
    // must apply as 0.5, not validate-then-drop.
    use crate::style_parser::{cascaded_style, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { opacity: 50%; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(0.5),
        "opacity:50% applies as 0.5"
    );
    // Percentage overrides an earlier numeric winner and clamps
    // to 0..=1 like the numeric form.
    let sheet = Stylesheet::parse("div { opacity: 0.9; opacity: 25%; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(0.25)
    );
    let sheet = Stylesheet::parse("div { opacity: 150%; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(1.0)
    );
    let sheet = Stylesheet::parse("div { opacity: 0%; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(0.0)
    );
    // Inline cascade: an inline percentage beats the stylesheet
    // numeric winner (same apply_declaration path).
    let sheet = Stylesheet::parse("div { opacity: 0.9; }");
    let mut attrs = HashMap::new();
    attrs.insert("style".to_string(), "opacity: 50%".to_string());
    assert_eq!(
        cascaded_style("div", &attrs, &sheet, 1280.0).opacity,
        Some(0.5),
        "inline opacity:50% wins over stylesheet opacity:0.9"
    );
    // Non-finite values are not valid <alpha-value>s: they must
    // not apply (a NaN effective opacity would slip past the
    // low-opacity taint check, whose comparisons are all false).
    let sheet = Stylesheet::parse("div { opacity: 0.2; opacity: NaN; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(0.2)
    );
    // An invalid percentage keeps the earlier winner.
    let sheet = Stylesheet::parse("div { opacity: 0.2; opacity: bogus%; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).opacity,
        Some(0.2),
        "invalid opacity keeps the fallback"
    );
}

// --- PR2 taffy bridge: flex/box-model parsing (ADR-0066) ---

fn inline_style(css: &str) -> crate::style_parser::ParsedStyle {
    use std::collections::HashMap;
    let mut attrs = HashMap::new();
    attrs.insert("style".to_string(), css.to_string());
    crate::style_parser::parse_style(&attrs)
}

#[test]
fn flex_wrap_wrap_value_parses_and_applies() {
    use crate::style_parser::FlexWrapValue;
    assert_eq!(
        inline_style("flex-wrap: wrap").flex_wrap,
        FlexWrapValue::Wrap
    );
    assert_eq!(
        inline_style("flex-wrap: wrap-reverse").flex_wrap,
        FlexWrapValue::WrapReverse
    );
    // flex-flow sets direction + wrap together, any order.
    let style = inline_style("flex-flow: wrap column");
    assert_eq!(style.flex_wrap, FlexWrapValue::Wrap);
    assert_eq!(
        style.flex_direction,
        crate::style_parser::FlexDirectionValue::Column
    );
}

#[test]
fn justify_content_space_between_parses_and_applies() {
    use crate::style_parser::AlignValue;
    assert_eq!(
        inline_style("justify-content: space-between").justify_content,
        Some(AlignValue::SpaceBetween)
    );
    assert_eq!(
        inline_style("align-content: space-evenly").align_content,
        Some(AlignValue::SpaceEvenly)
    );
    // `normal` is a valid reset, not an invalid value.
    assert_eq!(
        inline_style("justify-content: center; justify-content: normal").justify_content,
        None
    );
}

#[test]
fn align_items_invalid_value_keeps_cascade_winner() {
    use crate::style_parser::AlignValue;
    // space-between is distribution, invalid for align-items.
    let style = inline_style("align-items: center; align-items: space-between");
    assert_eq!(style.align_items, Some(AlignValue::Center));
    let style = inline_style("align-self: flex-end; align-self: banana");
    assert_eq!(style.align_self, Some(AlignValue::FlexEnd));
    // align-self: auto resets to inheriting align-items.
    assert_eq!(
        inline_style("align-self: center; align-self: auto").align_self,
        None
    );
}

#[test]
fn flex_shorthand_grow_only_sets_basis_zero_percent() {
    use crate::style_parser::{DimensionSpec, FlexBasisValue};
    let style = inline_style("flex: 2");
    assert_eq!(style.flex_grow, 2.0);
    assert_eq!(style.flex_shrink, 1.0);
    assert_eq!(
        style.flex_basis,
        FlexBasisValue::Dimension(DimensionSpec::Percent(0.0))
    );
    let style = inline_style("flex: none");
    assert_eq!((style.flex_grow, style.flex_shrink), (0.0, 0.0));
    assert_eq!(style.flex_basis, FlexBasisValue::Auto);
    let style = inline_style("flex: 1 0 120px");
    assert_eq!(
        style.flex_basis,
        FlexBasisValue::Dimension(DimensionSpec::Length(120.0))
    );
}

#[test]
fn flex_shorthand_basis_first_matches_factor_first() {
    use crate::style_parser::{DimensionSpec, FlexBasisValue};
    for value in ["flex: 120px 2 0", "flex: 2 0 120px"] {
        let style = inline_style(value);
        assert_eq!((style.flex_grow, style.flex_shrink), (2.0, 0.0), "{value}");
        assert_eq!(
            style.flex_basis,
            FlexBasisValue::Dimension(DimensionSpec::Length(120.0)),
            "{value}"
        );
    }
    // Two-token basis-first: shrink defaults to 1.
    let style = inline_style("flex: 120px 2");
    assert_eq!((style.flex_grow, style.flex_shrink), (2.0, 1.0));
    assert_eq!(
        style.flex_basis,
        FlexBasisValue::Dimension(DimensionSpec::Length(120.0))
    );
    // Invalid basis-first declarations keep the cascade winner.
    let style = inline_style("flex: 3 1 40px; flex: 120px -1");
    assert_eq!((style.flex_grow, style.flex_shrink), (3.0, 1.0));
    assert_eq!(
        style.flex_basis,
        FlexBasisValue::Dimension(DimensionSpec::Length(40.0))
    );
    let style = inline_style("flex: 3 1 40px; flex: banana 2 0");
    assert_eq!((style.flex_grow, style.flex_shrink), (3.0, 1.0));
    // Percentage and keyword bases also work basis-first.
    let style = inline_style("flex: 50% 2 0");
    assert_eq!((style.flex_grow, style.flex_shrink), (2.0, 0.0));
    assert_eq!(
        style.flex_basis,
        FlexBasisValue::Dimension(DimensionSpec::Percent(0.5))
    );
    assert_eq!(
        inline_style("flex: content 2").flex_basis,
        FlexBasisValue::Content
    );
    // Non-finite basis tokens are invalid, never a winner
    // (shared length parser would clamp inf% / pass infpx).
    for bad in ["flex: inf% 2 0", "flex: infpx 2 0", "flex: 2 0 infpx"] {
        let style = inline_style(&format!("flex: 3 1 40px; {bad}"));
        assert_eq!((style.flex_grow, style.flex_shrink), (3.0, 1.0), "{bad}");
        assert_eq!(
            style.flex_basis,
            FlexBasisValue::Dimension(DimensionSpec::Length(40.0)),
            "{bad}"
        );
    }
}

#[test]
fn flex_grow_negative_value_is_rejected() {
    let style = inline_style("flex-grow: 3; flex-grow: -1");
    assert_eq!(style.flex_grow, 3.0, "negative grow keeps the winner");
    let style = inline_style("flex-shrink: 2; flex: -1");
    assert_eq!(style.flex_shrink, 2.0, "invalid shorthand keeps winners");
}

#[test]
fn box_sizing_border_box_parses_and_applies() {
    use crate::style_parser::BoxSizingValue;
    // CSS initial value is content-box (not taffy's default).
    assert_eq!(inline_style("").box_sizing, BoxSizingValue::ContentBox);
    assert_eq!(
        inline_style("box-sizing: border-box").box_sizing,
        BoxSizingValue::BorderBox
    );
    assert_eq!(
        inline_style("box-sizing: border-box; box-sizing: banana").box_sizing,
        BoxSizingValue::BorderBox,
        "invalid value keeps the winner"
    );
}

#[test]
fn border_shorthand_none_style_zeroes_width() {
    use crate::style_parser::LengthSpec;
    let style = inline_style("border: 4px solid #ff0000");
    assert_eq!(style.border_width, [LengthSpec::Px(4.0); 4]);
    assert_eq!(style.border_color.map(|c| c.r), Some(255));
    // Style none/hidden (or omitted) => effective width 0,
    // while the authored width is preserved for a later
    // style change.
    let style = inline_style("border: 4px none red");
    assert_eq!(style.border_width, [LengthSpec::Px(4.0); 4]);
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
    assert_eq!(
        inline_style("border: 4px").effective_border_width(),
        [LengthSpec::Px(0.0); 4]
    );
    // Omitted width with a style resets to medium (3px).
    assert_eq!(
        inline_style("border: solid blue").border_width,
        [LengthSpec::Px(3.0); 4]
    );
    // Per-side shorthand only touches that side.
    let style = inline_style("border: 1px solid black; border-top: 6px solid red");
    assert_eq!(style.border_width[0], LengthSpec::Px(6.0));
    assert_eq!(style.border_width[1], LengthSpec::Px(1.0));
}

#[test]
fn border_width_alone_initial_style_none_effective_zero() {
    use crate::style_parser::LengthSpec;
    // Dot PR #79 P2: the initial border-style is none, so a
    // width (and color) without a style is inert.
    let style = inline_style("border-width: 4px; border-color: #ff0000");
    assert_eq!(style.border_width, [LengthSpec::Px(4.0); 4]);
    assert_eq!(style.border_style_enabled, [false; 4]);
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
    let style = inline_style("border-top-width: 4px");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
}

#[test]
fn border_none_then_width_override_stays_zero() {
    use crate::style_parser::LengthSpec;
    // A later width override must not resurrect a border
    // whose style is none; only a style change can.
    let style = inline_style("border: none; border-width: 4px");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
    let style = inline_style("border: 2px solid red; border-style: none; border-width: 6px");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
    let style = inline_style("border: none; border-width: 4px; border-style: solid");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(4.0); 4]);
}

#[test]
fn border_width_then_style_solid_applies_authored_width() {
    use crate::style_parser::LengthSpec;
    let style = inline_style("border-width: 4px; border-style: solid");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(4.0); 4]);
    // Style alone uses the initial medium width.
    let style = inline_style("border-style: solid");
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(3.0); 4]);
    // Per-side style state: only the top side is disabled.
    let style = inline_style("border: 4px solid red; border-top-style: none");
    assert_eq!(
        style.effective_border_width(),
        [
            LengthSpec::Px(0.0),
            LengthSpec::Px(4.0),
            LengthSpec::Px(4.0),
            LengthSpec::Px(4.0)
        ]
    );
    // 1-4 value border-style expansion matches spacing.
    let style = inline_style("border-width: 4px; border-style: solid none");
    assert_eq!(
        style.effective_border_width(),
        [
            LengthSpec::Px(4.0),
            LengthSpec::Px(0.0),
            LengthSpec::Px(4.0),
            LengthSpec::Px(0.0)
        ]
    );
}

#[test]
fn border_style_state_survives_stylesheet_cascade() {
    use crate::style_parser::{cascaded_style, LengthSpec, Stylesheet};
    // The style-enabled state is part of the cascaded style:
    // a width from a later rule cannot resurrect `none`,
    // and a width override keeps an enabled border enabled.
    let sheet = Stylesheet::parse(".a { border: none; } .a { border-width: 4px; }");
    let mut attrs = std::collections::HashMap::new();
    attrs.insert("class".to_string(), "a".to_string());
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(0.0); 4]);
    let sheet = Stylesheet::parse(".a { border: 2px solid red; } .a { border-width: 6px; }");
    let style = cascaded_style("div", &attrs, &sheet, 1280.0);
    assert_eq!(style.effective_border_width(), [LengthSpec::Px(6.0); 4]);
}

#[test]
fn border_width_negative_value_is_rejected() {
    use crate::style_parser::LengthSpec;
    let style = inline_style("border-width: 2px; border-width: -3px");
    assert_eq!(style.border_width, [LengthSpec::Px(2.0); 4]);
    // Percentages are not valid border widths either.
    let style = inline_style("border-width: 2px; border-top-width: 10%");
    assert_eq!(style.border_width[0], LengthSpec::Px(2.0));
    // 1-4 value expansion matches the spacing shorthand.
    let style = inline_style("border-width: 1px 2px");
    assert_eq!(
        style.border_width,
        [
            LengthSpec::Px(1.0),
            LengthSpec::Px(2.0),
            LengthSpec::Px(1.0),
            LengthSpec::Px(2.0)
        ]
    );
}

#[test]
fn margin_negative_length_parses_and_applies() {
    use crate::style_parser::LengthSpec;
    let style = inline_style("margin: -10px 5%");
    assert_eq!(style.margin[0], LengthSpec::Px(-10.0));
    assert_eq!(style.margin[1], LengthSpec::Percent(0.05));
    assert_eq!(
        inline_style("margin-left: -2em").margin[3],
        LengthSpec::Em(-2.0)
    );
    assert_eq!(
        inline_style("margin-top: -5%").margin[0],
        LengthSpec::Percent(-0.05)
    );
}

#[test]
fn padding_negative_length_is_rejected() {
    use crate::style_parser::LengthSpec;
    let style = inline_style("padding: 8px; padding: -4px");
    assert_eq!(style.padding, [LengthSpec::Px(8.0); 4]);
    let style = inline_style("padding-left: 8px; padding-left: -4px");
    assert_eq!(style.padding[3], LengthSpec::Px(8.0));
}

#[test]
fn display_grid_reports_unsupported_diagnostic() {
    use crate::diagnostics::{CssDiagnostics, DiagKind};
    use crate::style_parser::{parse_declaration_list_with_diagnostics, DisplayValue};
    let mut diag = CssDiagnostics::default();
    let decls = parse_declaration_list_with_diagnostics("display: grid", &mut diag);
    assert_eq!(decls.len(), 1);
    assert!(
        diag.entries()
            .iter()
            .any(|d| d.kind == DiagKind::UnsupportedProperty && d.key == "display"),
        "grid must be an unsupported diagnostic, got {:?}",
        diag.entries()
    );
    // And it is never silently approximated as block: the
    // element keeps its UA/author display.
    assert_eq!(
        inline_style("display: inline; display: grid").display,
        DisplayValue::Inline
    );
    assert_eq!(
        inline_style("display: inline-flex").display,
        DisplayValue::InlineFlex
    );
}

#[test]
fn ua_display_default_span_is_inline_author_rule_wins() {
    use crate::style_parser::{cascaded_style, DisplayValue, Stylesheet};
    use std::collections::HashMap;
    let empty = Stylesheet::parse("");
    assert_eq!(
        cascaded_style("span", &HashMap::new(), &empty, 1280.0).display,
        DisplayValue::Inline
    );
    assert_eq!(
        cascaded_style("button", &HashMap::new(), &empty, 1280.0).display,
        DisplayValue::InlineBlock
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &empty, 1280.0).display,
        DisplayValue::Block
    );
    // Any author rule beats the UA tier.
    let sheet = Stylesheet::parse("span { display: block; }");
    assert_eq!(
        cascaded_style("span", &HashMap::new(), &sheet, 1280.0).display,
        DisplayValue::Block
    );
}

#[test]
fn ua_display_default_head_is_none() {
    use crate::style_parser::{cascaded_style, DisplayValue, Stylesheet};
    use std::collections::HashMap;
    let empty = Stylesheet::parse("");
    for tag in ["head", "title", "style", "script", "meta", "link"] {
        assert_eq!(
            cascaded_style(tag, &HashMap::new(), &empty, 1280.0).display,
            DisplayValue::None,
            "{tag} must default to display:none"
        );
    }
}

#[test]
fn gap_axes_and_min_max_height_parse_and_apply() {
    use crate::style_parser::{DimensionSpec, LengthSpec};
    let style = inline_style("gap: 10px 20px");
    assert_eq!(style.row_gap, Some(LengthSpec::Px(10.0)));
    assert_eq!(style.column_gap, Some(LengthSpec::Px(20.0)));
    let style = inline_style("row-gap: 4px; column-gap: 8px; gap: normal");
    assert_eq!(style.row_gap, None);
    assert_eq!(style.column_gap, None);
    let style = inline_style("min-height: 40px; max-height: 50%");
    assert_eq!(style.min_height, Some(DimensionSpec::Length(40.0)));
    assert_eq!(style.max_height, Some(DimensionSpec::Percent(0.5)));
    assert_eq!(
        inline_style("max-height: 90px; max-height: none").max_height,
        None,
        "max-height: none resets like max-width"
    );
}

#[test]
fn inline_boundary_whitespace_preserved_as_single_space() {
    // Inline layout needs the separation between text and an
    // adjacent inline element; snapshot normalization trims
    // it back off, inner_text stays clean.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p>Hello <a href=\"/x\">link</a> world</p>",
    );
    let p = doc.query_selector("p").expect("p");
    assert_eq!(doc.inner_text(p), "Hello link world");
    let texts: Vec<String> = doc
        .get(p)
        .children
        .iter()
        .filter_map(|&c| match &doc.get(c).kind {
            NodeKind::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["Hello ".to_string(), " world".to_string()]);
}

#[test]
fn inline_sibling_separator_space_preserved_as_single_space_node() {
    // Dot PR #79 P3: whitespace-only text between adjacent
    // inline elements must survive parsing (collapsed to
    // one space) or layout can never render the gap.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<p><span>alpha</span> <span>beta</span></p>\
         <p><span>gamma</span>\n   <span>delta</span></p>\
         <p><span>one</span><span>two</span></p>",
    );
    let separators: Vec<String> = doc
        .nodes
        .iter()
        .filter_map(|node| match &node.kind {
            NodeKind::Text(t) if t.trim().is_empty() => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        separators,
        vec![" ".to_string(), " ".to_string()],
        "one collapsed separator per spaced pair, none for the unspaced pair"
    );
    // inner_text still reads as separated words.
    let p = doc.query_selector("p").expect("p");
    assert_eq!(doc.inner_text(p), "alpha beta");
}

#[test]
fn inset_shorthand_two_values_expands_vertical_horizontal() {
    use crate::style_parser::{cascaded_style, LengthSpec, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse("div { inset: 10px 20%; }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(
        style.inset,
        [
            Some(LengthSpec::Px(10.0)),
            Some(LengthSpec::Percent(0.2)),
            Some(LengthSpec::Px(10.0)),
            Some(LengthSpec::Percent(0.2)),
        ],
        "two values expand to [vertical, horizontal, vertical, horizontal]"
    );
    // Longhands after the shorthand override one side; `auto`
    // is a valid reset back to the initial value.
    let sheet = Stylesheet::parse("div { inset: 10px; left: -5px; top: auto; }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(style.inset[0], None, "top:auto resets the shorthand");
    assert_eq!(
        style.inset[3],
        Some(LengthSpec::Px(-5.0)),
        "negative inset lengths are valid CSS"
    );
    assert_eq!(style.inset[1], Some(LengthSpec::Px(10.0)));
}

#[test]
fn inset_invalid_value_keeps_cascade_winner() {
    use crate::style_parser::{cascaded_style, LengthSpec, Stylesheet};
    use std::collections::HashMap;
    // An invalid later declaration is dropped whole; the
    // earlier winner survives (Dot PR #72 rule), for both
    // the shorthand and a longhand.
    let sheet =
        Stylesheet::parse("div { inset: 10px 20px; inset: bogus; left: 30px; left: 12qw; }");
    let style = cascaded_style("div", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(
        style.inset,
        [
            Some(LengthSpec::Px(10.0)),
            Some(LengthSpec::Px(20.0)),
            Some(LengthSpec::Px(10.0)),
            Some(LengthSpec::Px(30.0)),
        ]
    );
}

#[test]
fn isolation_isolate_parses_and_auto_resets() {
    use crate::style_parser::{cascaded_style, Stylesheet};
    use std::collections::HashMap;
    let sheet =
        Stylesheet::parse("div { isolation: isolate; } p { isolation: isolate; isolation: auto; }");
    assert!(cascaded_style("div", &HashMap::new(), &sheet, 1280.0).isolation_isolate);
    assert!(
        !cascaded_style("p", &HashMap::new(), &sheet, 1280.0).isolation_isolate,
        "isolation:auto resets an earlier isolate"
    );
}

#[test]
fn visibility_inherits_through_resolve_style_and_explicit_visible_wins() {
    use crate::style_parser::{parse_style, resolve_style, VisibilityValue};
    use std::collections::HashMap;
    let attrs = |css: &str| {
        let mut m = HashMap::new();
        m.insert("style".to_string(), css.to_string());
        m
    };
    let parent = resolve_style(parse_style(&attrs("visibility: hidden")), None);
    assert!(parent.visibility_hidden);
    // Undeclared (the text-node shape) inherits hidden.
    let child = resolve_style(parse_style(&HashMap::new()), Some(&parent));
    assert_eq!(child.parsed.visibility, None);
    assert!(child.visibility_hidden, "undeclared child inherits hidden");
    // Explicit visible is real CSS semantics: it re-shows.
    let shown = resolve_style(parse_style(&attrs("visibility: visible")), Some(&parent));
    assert_eq!(shown.parsed.visibility, Some(VisibilityValue::Visible));
    assert!(!shown.visibility_hidden);
    // collapse hides outside table internals.
    let collapsed = resolve_style(parse_style(&attrs("visibility: collapse")), None);
    assert!(collapsed.visibility_hidden);
}

#[test]
fn inset_em_resolves_against_own_font_size_percent_stays() {
    use crate::style_parser::{parse_style, resolve_style, LengthSpec};
    use std::collections::HashMap;
    let mut attrs = HashMap::new();
    attrs.insert(
        "style".to_string(),
        "font-size: 20px; top: 1em; left: 50%; right: 1rem".to_string(),
    );
    let resolved = resolve_style(parse_style(&attrs), None);
    assert_eq!(resolved.parsed.inset[0], Some(LengthSpec::Px(20.0)));
    assert_eq!(
        resolved.parsed.inset[3],
        Some(LengthSpec::Percent(0.5)),
        "percent inset resolves against the containing block in layout, not here"
    );
    assert_eq!(resolved.parsed.inset[1], Some(LengthSpec::Px(16.0)));
}

#[test]
fn pointer_events_none_parses_and_auto_resets() {
    use crate::style_parser::{cascaded_style, PointerEventsValue, Stylesheet};
    use std::collections::HashMap;
    let sheet = Stylesheet::parse(
        "div { pointer-events: none; } p { pointer-events: none; pointer-events: auto; }",
    );
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).pointer_events,
        Some(PointerEventsValue::None)
    );
    assert_eq!(
        cascaded_style("p", &HashMap::new(), &sheet, 1280.0).pointer_events,
        Some(PointerEventsValue::Auto),
        "pointer-events:auto resets an earlier none"
    );
    // Undeclared stays distinct from auto so inheritance can
    // tell "not declared" apart from an explicit re-enable.
    assert_eq!(
        cascaded_style("span", &HashMap::new(), &sheet, 1280.0).pointer_events,
        None
    );
}

#[test]
fn pointer_events_invalid_value_keeps_cascade_winner() {
    use crate::style_parser::{cascaded_style, PointerEventsValue, Stylesheet};
    use std::collections::HashMap;
    // SVG-only values are invalid for HTML boxes here; the
    // earlier winner survives (Dot PR #72 rule).
    let sheet = Stylesheet::parse("div { pointer-events: none; pointer-events: visiblePainted; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).pointer_events,
        Some(PointerEventsValue::None)
    );
}

#[test]
fn pointer_events_inherits_through_resolve_style_and_explicit_auto_wins() {
    use crate::style_parser::{parse_style, resolve_style, PointerEventsValue};
    use std::collections::HashMap;
    let attrs = |css: &str| {
        let mut m = HashMap::new();
        m.insert("style".to_string(), css.to_string());
        m
    };
    let parent = resolve_style(parse_style(&attrs("pointer-events: none")), None);
    assert!(parent.pointer_events_none);
    // Undeclared (the text-node shape) inherits none.
    let child = resolve_style(parse_style(&HashMap::new()), Some(&parent));
    assert_eq!(child.parsed.pointer_events, None);
    assert!(child.pointer_events_none, "undeclared child inherits none");
    // Explicit auto is real CSS semantics: it re-blocks.
    let shown = resolve_style(parse_style(&attrs("pointer-events: auto")), Some(&parent));
    assert_eq!(shown.parsed.pointer_events, Some(PointerEventsValue::Auto));
    assert!(!shown.pointer_events_none);
}

#[test]
fn overflow_shorthand_two_values_sets_axes_independently() {
    use crate::style_parser::{parse_style, OverflowValue};
    use std::collections::HashMap;
    let attrs = |css: &str| {
        let mut m = HashMap::new();
        m.insert("style".to_string(), css.to_string());
        m
    };
    assert_eq!(
        parse_style(&attrs("overflow: hidden auto")).overflow,
        [OverflowValue::Hidden, OverflowValue::Auto]
    );
    assert_eq!(
        parse_style(&attrs("overflow: scroll")).overflow,
        [OverflowValue::Scroll, OverflowValue::Scroll]
    );
    // Longhands are independent: overflow-y can undo what
    // overflow-x set (the old sticky bool could not).
    assert_eq!(
        parse_style(&attrs("overflow-x: hidden; overflow-y: visible")).overflow,
        [OverflowValue::Hidden, OverflowValue::Visible]
    );
    assert_eq!(
        parse_style(&attrs("overflow: hidden; overflow-y: auto")).overflow,
        [OverflowValue::Hidden, OverflowValue::Auto]
    );
}

#[test]
fn overflow_x_hidden_y_visible_computes_y_auto() {
    use crate::style_parser::{parse_style, resolve_style, OverflowValue};
    use std::collections::HashMap;
    let attrs = |css: &str| {
        let mut m = HashMap::new();
        m.insert("style".to_string(), css.to_string());
        m
    };
    // CSS Overflow computed-value adjustment: visible beside
    // hidden becomes auto; clip beside hidden becomes hidden;
    // visible beside clip is left alone.
    let resolved = resolve_style(
        parse_style(&attrs("overflow-x: hidden; overflow-y: visible")),
        None,
    );
    assert_eq!(
        resolved.parsed.overflow,
        [OverflowValue::Hidden, OverflowValue::Auto]
    );
    let resolved = resolve_style(
        parse_style(&attrs("overflow-x: clip; overflow-y: scroll")),
        None,
    );
    assert_eq!(
        resolved.parsed.overflow,
        [OverflowValue::Hidden, OverflowValue::Scroll]
    );
    let resolved = resolve_style(
        parse_style(&attrs("overflow-x: clip; overflow-y: visible")),
        None,
    );
    assert_eq!(
        resolved.parsed.overflow,
        [OverflowValue::Clip, OverflowValue::Visible]
    );
}

#[test]
fn overflow_invalid_value_keeps_cascade_winner() {
    use crate::style_parser::{cascaded_style, OverflowValue, Stylesheet};
    use std::collections::HashMap;
    let sheet =
        Stylesheet::parse("div { overflow: hidden; overflow: banana; overflow-x: hidden auto; }");
    assert_eq!(
        cascaded_style("div", &HashMap::new(), &sheet, 1280.0).overflow,
        [OverflowValue::Hidden, OverflowValue::Hidden],
        "invalid overflow values must not erase the winner"
    );
}

#[test]
fn ua_form_control_tier_applies_below_author_cascade() {
    use crate::style_parser::{
        cascaded_style, BoxSizingValue, LengthSpec, Stylesheet, UA_CONTROL_FONT_SIZE_PX,
    };
    use std::collections::HashMap;
    let empty = Stylesheet::parse("");
    // Unstyled controls get the UA tier (ADR-0073).
    let button = cascaded_style("button", &HashMap::new(), &empty, 1280.0);
    assert_eq!(button.box_sizing, BoxSizingValue::BorderBox);
    assert_eq!(button.padding[1], LengthSpec::Px(6.0));
    assert_eq!(button.border_width, [LengthSpec::Px(1.0); 4]);
    assert_eq!(button.border_style_enabled, [true; 4]);
    assert_eq!(button.font_size_px, Some(UA_CONTROL_FONT_SIZE_PX));
    let input = cascaded_style("input", &HashMap::new(), &empty, 1280.0);
    assert_eq!(input.padding[1], LengthSpec::Px(2.0));
    // Hidden/checkbox inputs and plain elements get no tier.
    let mut hidden_attrs = HashMap::new();
    hidden_attrs.insert("type".to_string(), "hidden".to_string());
    let hidden = cascaded_style("input", &hidden_attrs, &empty, 1280.0);
    assert_eq!(hidden.box_sizing, BoxSizingValue::ContentBox);
    assert_eq!(hidden.border_style_enabled, [false; 4]);
    let div = cascaded_style("div", &HashMap::new(), &empty, 1280.0);
    assert_eq!(div.box_sizing, BoxSizingValue::ContentBox);
    assert_eq!(div.font_size_px, None);

    // Any author declaration wins over the tier, per side.
    let sheet = Stylesheet::parse(
        "button { padding-left: 20px; box-sizing: content-box; font-size: 20px; border: none; }",
    );
    let styled = cascaded_style("button", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(styled.padding[3], LengthSpec::Px(20.0));
    assert_eq!(
        styled.padding[1],
        LengthSpec::Px(6.0),
        "UA right padding remains"
    );
    assert_eq!(styled.box_sizing, BoxSizingValue::ContentBox);
    assert_eq!(styled.font_size_px, Some(20.0));
    assert_eq!(styled.border_style_enabled, [false; 4]);
}

#[test]
fn ua_form_control_colour_and_background_do_not_inherit_page() {
    use crate::style_parser::{
        cascaded_style, resolve_style, Rgba, Stylesheet, DEFAULT_TEXT_COLOR,
    };
    use std::collections::HashMap;
    // 2026-12-25 laptop test: white body text inherited
    // into the button, passed contrast against the dark
    // body, then painted white on the light control fill.
    // The UA tier seeds buttontext/buttonface (and a white
    // field for text inputs) below the author cascade.
    let empty = Stylesheet::parse("");
    let button = cascaded_style("button", &HashMap::new(), &empty, 1280.0);
    assert_eq!(button.color, Some(DEFAULT_TEXT_COLOR));
    assert_eq!(
        button.background_color,
        Some(Rgba {
            r: 240,
            g: 240,
            b: 240,
            a: 1.0
        })
    );
    let input = cascaded_style("input", &HashMap::new(), &empty, 1280.0);
    assert_eq!(input.color, Some(DEFAULT_TEXT_COLOR));
    assert_eq!(
        input.background_color,
        Some(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 1.0
        })
    );
    // Resolution against a white-on-dark parent keeps the
    // control colours, so contrast is judged against the
    // painted fill.
    let mut body_attrs = HashMap::new();
    body_attrs.insert(
        "style".to_string(),
        "background:#123456;color:#ffffff".to_string(),
    );
    let body = resolve_style(cascaded_style("body", &body_attrs, &empty, 1280.0), None);
    let resolved = resolve_style(button, Some(&body));
    assert_eq!(resolved.text_color, DEFAULT_TEXT_COLOR);
    assert_eq!(
        resolved.effective_bg_color,
        Rgba {
            r: 240,
            g: 240,
            b: 240,
            a: 1.0
        }
    );
    // Author colour/background win; an invalid author
    // colour keeps the UA winner instead of clobbering it.
    let sheet = Stylesheet::parse(
        "button { color: #ff0000; background-color: #00ff00; } \
         input { color: banana; background: banana; }",
    );
    let styled = cascaded_style("button", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(
        styled.color,
        Some(Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 1.0
        })
    );
    assert_eq!(
        styled.background_color,
        Some(Rgba {
            r: 0,
            g: 255,
            b: 0,
            a: 1.0
        })
    );
    let invalid = cascaded_style("input", &HashMap::new(), &sheet, 1280.0);
    assert_eq!(invalid.color, Some(DEFAULT_TEXT_COLOR));
    assert_eq!(
        invalid.background_color,
        Some(Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: 1.0
        })
    );
}

#[test]
fn disabled_and_readonly_semantics_cover_fieldset_and_legend() {
    let doc = Document::parse_simple_html(
        "https://example.test",
        "<fieldset disabled><legend><span><button id=\"legend-btn\">L</button></span></legend>\
         <button id=\"inside\">I</button><input id=\"ro\" type=\"text\" readonly>\
         <a id=\"link\" href=\"/x\">Link</a></fieldset>\
         <fieldset disabled><legend>first</legend><legend><button id=\"second-legend\">S</button></legend></fieldset>\
         <button id=\"aria\" aria-disabled=\"true\">A</button>\
         <textarea id=\"note\" readonly>text</textarea>",
    );
    let by_id = |id: &str| doc.get_element_by_id(id).expect("element");
    assert!(!doc.is_disabled(by_id("legend-btn")), "first legend exempt");
    assert!(doc.is_disabled(by_id("inside")), "fieldset propagates");
    assert!(doc.is_disabled(by_id("ro")) && doc.is_readonly(by_id("ro")));
    assert!(
        !doc.is_disabled(by_id("link")),
        "link is not a form control"
    );
    assert!(
        doc.is_disabled(by_id("second-legend")),
        "only the first legend is exempt"
    );
    assert!(doc.is_disabled(by_id("aria")), "aria-disabled counts");
    assert!(doc.is_readonly(by_id("note")) && !doc.is_disabled(by_id("note")));
}

#[test]
fn select_duplicate_option_values_advance_by_identity() {
    // #109: a, a, b — advancing must reach b, and the
    // painted label follows the chosen duplicate.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<select id=\"s\" name=\"s\">\
         <option value=\"a\">First A</option>\
         <option value=\"a\">Second A</option>\
         <option value=\"b\">Bee</option></select>",
    );
    let sel = doc.get_element_by_id("s").expect("select");
    assert_eq!(doc.selected_option_index(sel), Some(0));
    assert_eq!(doc.select_label(sel), "First A");
    assert_eq!(doc.advance_select(sel).as_deref(), Some("a"));
    assert_eq!(doc.selected_option_index(sel), Some(1));
    assert_eq!(doc.select_label(sel), "Second A");
    assert_eq!(doc.advance_select(sel).as_deref(), Some("b"));
    assert_eq!(doc.selected_option_index(sel), Some(2));
    assert_eq!(doc.select_value(sel), "b");
    // Wrap to first; programmatic value write resets
    // identity to the first matching duplicate.
    assert_eq!(doc.advance_select(sel).as_deref(), Some("a"));
    assert_eq!(doc.selected_option_index(sel), Some(0));
    doc.advance_select(sel);
    assert_eq!(doc.selected_option_index(sel), Some(1));
    assert!(doc.set_node_value(sel, "a".to_string()));
    assert_eq!(doc.selected_option_index(sel), Some(0));
}

#[test]
fn select_identity_survives_option_list_mutation() {
    // Dot #170 P2: identity is the option NODE, not its
    // position — inserting/removing/reordering earlier
    // duplicates must not rebind the selection, and
    // fallback applies only when the chosen node is
    // removed or disabled.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<select id=\"s\" name=\"s\">\
         <option id=\"a1\" value=\"a\">First A</option>\
         <option id=\"a2\" value=\"a\">Second A</option>\
         <option id=\"b\" value=\"b\">Bee</option></select>",
    );
    let sel = doc.get_element_by_id("s").expect("select");
    let a1 = doc.get_element_by_id("a1").expect("a1");
    let a2 = doc.get_element_by_id("a2").expect("a2");
    doc.advance_select(sel);
    assert_eq!(doc.select_label(sel), "Second A");
    // Insert a new duplicate before everything.
    let a0 = doc.create_detached_element("option");
    doc.set_attribute(a0, "value".to_string(), "a".to_string());
    doc.set_text_content(a0, "Zeroth A".to_string());
    assert!(doc.insert_before(sel, a0, Some(a1)));
    assert_eq!(doc.select_label(sel), "Second A", "insert keeps identity");
    assert_eq!(doc.selected_option_index(sel), Some(2));
    // Advance from the true identity reaches b.
    assert_eq!(doc.advance_select(sel).as_deref(), Some("b"));
    // Back to Second A, then remove the earlier a1.
    doc.select_option_by_value(sel, "a");
    doc.advance_select(sel);
    doc.advance_select(sel);
    assert_eq!(doc.select_label(sel), "Second A");
    assert!(doc.remove_node(a1));
    assert_eq!(doc.select_label(sel), "Second A", "removal keeps identity");
    // Reorder: move Second A to the front.
    assert!(doc.insert_before(sel, a2, Some(a0)));
    assert_eq!(doc.select_label(sel), "Second A", "reorder keeps identity");
    assert_eq!(doc.selected_option_index(sel), Some(0));
    // Removing the chosen node falls back to first
    // enabled match of the stored value.
    assert!(doc.remove_node(a2));
    assert_eq!(doc.select_label(sel), "Zeroth A", "fallback after removal");
}

#[test]
fn select_live_identity_value_change_and_disabled_fallback() {
    // Dot #170 loop1 P2/P3: changing the chosen option's
    // value keeps that node selected (current value
    // derived, serialized); disabling it falls back.
    let mut doc = Document::parse_simple_html(
        "https://example.test/",
        "<form id=\"f\" action=\"/go\"><select id=\"s\" name=\"s\">\
         <option id=\"a1\" value=\"a\">First A</option>\
         <option id=\"a2\" value=\"a\">Second A</option>\
         <option id=\"b\" value=\"b\">Bee</option></select></form>",
    );
    let sel = doc.get_element_by_id("s").expect("select");
    let a2 = doc.get_element_by_id("a2").expect("a2");
    doc.advance_select(sel);
    assert_eq!(doc.select_label(sel), "Second A");
    // App code rewrites the chosen option's value.
    doc.set_attribute(a2, "value".to_string(), "a2-new".to_string());
    assert_eq!(doc.select_label(sel), "Second A", "identity kept");
    assert_eq!(doc.select_value(sel), "a2-new", "current value derived");
    let form = doc.get_element_by_id("f").expect("form");
    let entries: Vec<(String, String)> = doc
        .form_data_entries(form)
        .into_iter()
        .map(|e| (e.name, e.value))
        .collect();
    assert_eq!(entries, vec![("s".to_string(), "a2-new".to_string())]);
    // Disabling the chosen node falls back to the first
    // enabled option matching the stored value... stored
    // value is still "a", so First A.
    doc.set_attribute(a2, "disabled".to_string(), String::new());
    assert_eq!(doc.select_label(sel), "First A", "disabled fallback");
    assert_eq!(doc.select_value(sel), "a");
}

#[test]
fn form_data_entries_shared_collector_textarea_and_select_empty() {
    // Dot #105 loop3 P2: one collector for submission
    // and fingerprint — textarea text fallback is an
    // entry, no-enabled-option select is NO entry,
    // enabled empty-value select is name=, password
    // (any case) never appears.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><form id=\"f\" action=\"/go\">\
         <textarea name=\"note\">hello world</textarea>\
         <select name=\"none\"><option value=\"x\" disabled>X</option></select>\
         <select name=\"empty\"><option value=\"\">None</option></select>\
         <input type=\"PASSWORD\" name=\"pw\" value=\"secret\">\
         <input type=\"checkbox\" name=\"off\" value=\"1\">\
         <input name=\"q\" value=\"1\"></form></body></html>",
    );
    let form = doc.get_element_by_id("f").expect("form");
    let entries: Vec<(String, String)> = doc
        .form_data_entries(form)
        .into_iter()
        .map(|e| (e.name, e.value))
        .collect();
    assert_eq!(
        entries,
        vec![
            ("note".to_string(), "hello world".to_string()),
            ("empty".to_string(), String::new()),
            ("q".to_string(), "1".to_string()),
        ]
    );
}

#[test]
fn form_data_entries_aria_disabled_only_field_still_submits() {
    // #91: aria-disabled is an accessibility state, not
    // HTML-disabled — the field stays unsuccessful only
    // under native `disabled` / `fieldset[disabled]`,
    // while interaction refusal (is_disabled) is kept.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><form id=\"f\" action=\"/go\">\
         <input id=\"aria\" name=\"ref\" value=\"R1\" aria-disabled=\"true\">\
         <input name=\"native\" value=\"N\" disabled>\
         <fieldset disabled><input name=\"fs\" value=\"F\">\
         <legend><input name=\"legend\" value=\"L\"></legend></fieldset>\
         <input type=\"password\" name=\"pw\" value=\"secret\" aria-disabled=\"true\">\
         </form></body></html>",
    );
    let form = doc.get_element_by_id("f").expect("form");
    let entries: Vec<(String, String)> = doc
        .form_data_entries(form)
        .into_iter()
        .map(|e| (e.name, e.value))
        .collect();
    assert_eq!(
        entries,
        vec![
            ("ref".to_string(), "R1".to_string()),
            ("legend".to_string(), "L".to_string()),
        ],
        "aria-only submits; native/fieldset/password excluded"
    );
    let aria = doc.get_element_by_id("aria").expect("aria field");
    assert!(doc.is_disabled(aria), "interaction still refused");
    assert!(!doc.is_html_disabled(aria), "not HTML-disabled");
}

#[test]
fn form_submission_url_appends_encoded_fields_before_fragment() {
    // Dot #107 loop1 P2: policy must measure the final
    // encoded query, fields included — one shared
    // builder for submission and policy evaluation.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <form id=\"a\" action=\"https://other.test/go?src=ad#frag\">\
         <input name=\"q\" value=\"a b&amp;c\">\
         <input name=\"uni\" value=\"é\">\
         <input type=\"password\" name=\"pw\" value=\"secret\"></form>\
         <form id=\"b\" action=\"/plain\"><input name=\"x\" value=\"1\"></form>\
         <form id=\"c\" action=\"/post\" method=\"post\">\
         <input name=\"x\" value=\"1\"></form>\
         <form id=\"d\"><input name=\"x\" value=\"1\"></form>\
         </body></html>",
    );
    let url = |id: &str| doc.form_submission_url(doc.get_element_by_id(id).expect("form"));
    assert_eq!(
        url("a").as_deref(),
        Some("https://other.test/go?src=ad&q=a+b%26c&uni=%C3%A9#frag")
    );
    assert_eq!(url("b").as_deref(), Some("/plain?x=1"));
    assert_eq!(url("c"), None, "POST never submits as GET");
    assert_eq!(url("d"), None, "action-less form does not navigate");
}

#[test]
fn form_submission_post_urlencoded_body_exact_encoding() {
    // ADR-0085: POST body from the shared collector,
    // urlencoded exactly — space to +, reserved and
    // unicode percent-encoded UTF-8, empty value as
    // name=, select absent-vs-empty preserved,
    // password/disabled/unchecked excluded.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body><form id=\"f\" action=\"/collect?src=ad\" method=\"POST\">\
         <input name=\"q\" value=\"a b&amp;c=d\">\
         <input name=\"uni\" value=\"é\">\
         <input name=\"empty\" value=\"\">\
         <select name=\"none\"><option value=\"x\" disabled>X</option></select>\
         <select name=\"blank\"><option value=\"\">None</option></select>\
         <input type=\"password\" name=\"pw\" value=\"secret\">\
         <input name=\"off\" value=\"1\" disabled>\
         <input type=\"checkbox\" name=\"unchecked\" value=\"1\">\
         <input type=\"checkbox\" name=\"checked\" value=\"yes\" checked>\
         </form></body></html>",
    );
    let submission = doc
        .form_submission(doc.get_element_by_id("f").expect("form"))
        .expect("POST submission");
    assert_eq!(submission.method, crate::FormMethod::Post);
    assert_eq!(submission.destination, "/collect?src=ad");
    assert_eq!(
        submission.body.as_deref(),
        Some("q=a+b%26c%3Dd&uni=%C3%A9&empty=&blank=&checked=yes")
    );
    assert_eq!(submission.body_len, submission.body.expect("body").len());
}

#[test]
fn form_submission_unsupported_enctype_and_dialog_refused() {
    // ADR-0085 fail-safe: multipart/text-plain/unknown
    // enctypes and method=dialog produce no submission
    // at all; the explicit urlencoded spelling (any
    // case, padded) submits.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <form id=\"a\" action=\"/x\" method=\"post\" enctype=\"multipart/form-data\"><input name=\"q\" value=\"1\"></form>\
         <form id=\"b\" action=\"/x\" method=\"post\" enctype=\"text/plain\"><input name=\"q\" value=\"1\"></form>\
         <form id=\"c\" action=\"/x\" method=\"post\" enctype=\"application/json\"><input name=\"q\" value=\"1\"></form>\
         <form id=\"d\" action=\"/x\" method=\"dialog\"><input name=\"q\" value=\"1\"></form>\
         <form id=\"e\" action=\"/x\" method=\"post\" enctype=\" Application/X-Www-Form-Urlencoded \"><input name=\"q\" value=\"1\"></form>\
         </body></html>",
    );
    let submission = |id: &str| doc.form_submission(doc.get_element_by_id(id).expect("form"));
    for id in ["a", "b", "c", "d"] {
        assert_eq!(submission(id), None, "form {id} must not submit");
    }
    assert_eq!(
        submission("e").expect("urlencoded submits").body.as_deref(),
        Some("q=1")
    );
}

#[test]
fn form_submission_oversize_post_body_withheld_with_exact_len() {
    // ADR-0085 cap: an over-cap body is withheld
    // (body None, nothing sendable) while the exact
    // encoded length still rides for policy to deny.
    let big = "x".repeat(ipc_proto::types::MAX_FORM_POST_BODY_BYTES);
    let html = format!(
        "<html><body><form id=\"f\" action=\"/x\" method=\"post\">\
         <input name=\"q\" value=\"{big}\"></form></body></html>"
    );
    let doc = Document::parse_simple_html("https://example.test/", &html);
    let submission = doc
        .form_submission(doc.get_element_by_id("f").expect("form"))
        .expect("submission shape");
    assert_eq!(submission.body, None, "over-cap body must be withheld");
    assert_eq!(
        submission.body_len,
        ipc_proto::types::MAX_FORM_POST_BODY_BYTES + 2,
        "q= plus the value, exact"
    );
}

#[test]
fn form_post_serializes_only_activated_submitter_both_markup_forms() {
    // Dot #114 loop1 P2 (GitHub): a named
    // Save-draft/Publish pair sends exactly the
    // activated submitter's intent — <button> and
    // <input type=submit> alike — never neither,
    // never both. Implicit submission carries the
    // default (first) button.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <form id=\"buttons\" action=\"/save\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"1\">\
         <button id=\"draft\" type=\"submit\" name=\"intent\" value=\"draft\">Save draft</button>\
         <button id=\"publish\" type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
         </form>\
         <form id=\"inputs\" action=\"/save\" method=\"post\">\
         <input name=\"q\" value=\"1\">\
         <input id=\"draft2\" type=\"submit\" name=\"intent\" value=\"draft\">\
         <input id=\"publish2\" type=\"submit\" name=\"intent\" value=\"publish\">\
         </form></body></html>",
    );
    let body = |form: &str, target: &str| {
        let form_id = doc.get_element_by_id(form).expect("form");
        let target_id = doc.get_element_by_id(target).expect("target");
        let submitter = doc.effective_submitter(form_id, target_id).submitter();
        doc.form_submission_with_submitter(form_id, submitter)
            .expect("POST submission")
            .body
            .expect("body within cap")
    };
    assert_eq!(body("buttons", "draft"), "q=1&intent=draft");
    assert_eq!(body("buttons", "publish"), "q=1&intent=publish");
    assert_eq!(body("inputs", "draft2"), "q=1&intent=draft");
    assert_eq!(body("inputs", "publish2"), "q=1&intent=publish");
    // Implicit submission from the text field
    // activates the default button (first submit
    // control), per HTML.
    assert_eq!(body("buttons", "q"), "q=1&intent=draft");
    // No submitter: no submit control is successful.
    let form_id = doc.get_element_by_id("inputs").expect("form");
    assert_eq!(
        doc.form_submission(form_id)
            .expect("POST submission")
            .body
            .as_deref(),
        Some("q=1")
    );
}

#[test]
fn effective_submitter_disabled_default_distinct_from_no_default() {
    // Dot #114 loop2 P2: implicit submission must
    // distinguish "no default button" (submit with
    // no submitter entry) from "disabled default
    // button" (submit nothing — never intent-less,
    // never via a later enabled button). Explicit
    // activation of the later enabled button still
    // resolves to it; explicit activation of a
    // disabled control is blocked the same way.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <form id=\"none\" action=\"/save\" method=\"post\">\
         <input id=\"q0\" name=\"q\" value=\"1\"></form>\
         <form id=\"buttons\" action=\"/save\" method=\"post\">\
         <input id=\"q\" name=\"q\" value=\"1\">\
         <button id=\"draft\" type=\"submit\" name=\"intent\" value=\"draft\" disabled>Save draft</button>\
         <button id=\"publish\" type=\"submit\" name=\"intent\" value=\"publish\">Publish</button>\
         </form>\
         <form id=\"inputs\" action=\"/save\" method=\"post\">\
         <input id=\"q2\" name=\"q\" value=\"1\">\
         <input id=\"draft2\" type=\"submit\" name=\"intent\" value=\"draft\" disabled>\
         <input id=\"publish2\" type=\"submit\" name=\"intent\" value=\"publish\">\
         </form>\
         <form id=\"fieldset\" action=\"/save\" method=\"post\">\
         <input id=\"q3\" name=\"q\" value=\"1\">\
         <fieldset disabled><button id=\"send\" type=\"submit\" name=\"intent\" value=\"send\">Send</button></fieldset>\
         </form></body></html>",
    );
    let resolve = |form: &str, target: &str| {
        doc.effective_submitter(
            doc.get_element_by_id(form).expect("form"),
            doc.get_element_by_id(target).expect("target"),
        )
    };
    let id = |name: &str| doc.get_element_by_id(name).expect("node");
    assert_eq!(resolve("none", "q0"), EffectiveSubmitter::NoDefaultButton);
    assert_eq!(
        resolve("buttons", "q"),
        EffectiveSubmitter::DisabledSubmitter(id("draft")),
        "disabled default button blocks implicit submission"
    );
    assert_eq!(
        resolve("inputs", "q2"),
        EffectiveSubmitter::DisabledSubmitter(id("draft2")),
        "input[type=submit] default button likewise"
    );
    assert_eq!(
        resolve("fieldset", "q3"),
        EffectiveSubmitter::DisabledSubmitter(id("send")),
        "fieldset[disabled] default button likewise"
    );
    assert_eq!(
        resolve("buttons", "publish"),
        EffectiveSubmitter::Activated(id("publish")),
        "explicit later enabled button still activates"
    );
    assert_eq!(
        resolve("buttons", "draft"),
        EffectiveSubmitter::DisabledSubmitter(id("draft")),
        "explicit disabled control is blocked too"
    );
}

#[test]
fn accessible_name_labelledby_label_alt_value_precedence_bounded() {
    // ADR-0090: one shared name for snapshot + identity.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <span id=\"a\">Fictional</span><span id=\"b\">  Plan </span>\
         <label for=\"plan\">Ignored label</label>\
         <select id=\"plan\" aria-labelledby=\"a b missing a\" aria-label=\"Ignored aria\">\
         <option value=\"x\">X</option></select>\
         <label>Fictional agree <input id=\"agree\" type=\"checkbox\"></label>\
         <label for=\"q\">Fictional query</label>\
         <input id=\"q\" type=\"text\" placeholder=\"Placeholder loses\">\
         <input id=\"send\" type=\"submit\" value=\"Fictional send\">\
         <img id=\"pic\" alt=\"Fictional picture\">\
         <button id=\"empty\" aria-label=\"   \">Fictional content</button>\
         <input id=\"hint\" type=\"text\" placeholder=\"Fictional hint\">\
         </body></html>",
    );
    let name = |id: &str| doc.accessible_name(doc.get_element_by_id(id).expect(id));
    assert_eq!(name("plan"), "Fictional Plan Fictional");
    assert_eq!(name("agree"), "Fictional agree");
    assert_eq!(name("q"), "Fictional query");
    assert_eq!(name("send"), "Fictional send");
    assert_eq!(name("pic"), "Fictional picture");
    assert_eq!(name("empty"), "Fictional content");
    assert_eq!(name("hint"), "Fictional hint");
}

#[test]
fn accessible_name_mixed_explicit_implicit_labels_tree_order() {
    // Dot #126 P2: explicit + implicit labels coexist,
    // a wrapper pointing elsewhere is not this field's
    // label, and wrap+for on one label counts once.
    let doc = Document::parse_simple_html(
        "https://example.test/",
        "<html><body>\
         <label for=\"q\">Fictional first</label>\
         <label>Fictional second <input id=\"q\" type=\"text\"></label>\
         <label for=\"other\">Fictional other <input id=\"wrapped\" type=\"text\"></label>\
         <input id=\"other\" type=\"text\">\
         <label for=\"both\">Fictional both <input id=\"both\" type=\"text\"></label>\
         </body></html>",
    );
    let name = |id: &str| doc.accessible_name(doc.get_element_by_id(id).expect(id));
    assert_eq!(name("q"), "Fictional first Fictional second");
    assert_eq!(
        name("wrapped"),
        "",
        "wrapper labels #other, not the wrapped field"
    );
    assert_eq!(name("other"), "Fictional other");
    assert_eq!(name("both"), "Fictional both");
}

#[path = "../tests/support/dense_accessible_name.rs"]
mod dense_accessible_name_fixture;

#[test]
fn accessible_names_dense_form_parity_and_fresh_index() {
    use dense_accessible_name_fixture::{html, CONTROL_COUNT};

    let mut doc = Document::parse_simple_html("https://example.test/", &html());
    let batch = doc.accessible_names();
    assert_eq!(batch.len(), doc.nodes.len());
    for i in 0..CONTROL_COUNT {
        let control_id = format!("c{i}");
        let id = doc.get_element_by_id(&control_id).expect(&control_id);
        // Exact, non-empty names for every control, including both ends of each group.
        assert_eq!(batch[id.0], format!("Field {i}"), "{control_id}");
        assert_eq!(batch[id.0], doc.accessible_name(id), "{control_id}");
    }

    // Change an indexed label association and a direct name after both paths ran.
    let field = doc.get_element_by_id("c0").unwrap();
    let button = doc.get_element_by_id("c800").unwrap();
    doc.set_attribute(field, "aria-labelledby".into(), "l600".into());
    doc.set_attribute(button, "aria-label".into(), "Updated button".into());
    let updated = doc.accessible_names();
    for (id, expected) in [(field, "Field 600"), (button, "Updated button")] {
        assert_eq!(updated[id.0], expected);
        assert_eq!(doc.accessible_name(id), expected);
    }
}

#[test]
fn accessible_names_batch_large_form_matches_single() {
    // Dot #126 r2 P2: batch index path must agree with
    // the single-node identity path on a large form.
    let mut html = String::from("<html><body><form>");
    for i in 0..200 {
        html.push_str(&format!(
            "<label for=\"f{i}\">Fictional field {i}</label><input id=\"f{i}\" type=\"text\">"
        ));
    }
    html.push_str("</form></body></html>");
    let doc = Document::parse_simple_html("https://example.test/", &html);
    let batch = doc.accessible_names();
    assert_eq!(batch.len(), doc.nodes.len());
    for i in [0, 1, 99, 199] {
        let id = doc.get_element_by_id(&format!("f{i}")).expect("field");
        assert_eq!(batch[id.0], format!("Fictional field {i}"));
        assert_eq!(batch[id.0], doc.accessible_name(id));
    }
}

#[test]
fn ua_readonly_field_seed_matches_readonly_fill_and_parse_color_multibyte() {
    use crate::style_parser::{cascaded_style, parse_color, Rgba, Stylesheet};
    use std::collections::HashMap;
    // Neon #242: readonly fields paint READONLY_FILL
    // (243,244,246); the UA seed must match so contrast
    // is not judged against #ffffff.
    let empty = Stylesheet::parse("");
    let mut attrs = HashMap::new();
    attrs.insert("readonly".to_string(), String::new());
    let input = cascaded_style("input", &attrs, &empty, 1280.0);
    assert_eq!(
        input.background_color,
        Some(Rgba {
            r: 243,
            g: 244,
            b: 246,
            a: 1.0
        })
    );
    let textarea = cascaded_style("textarea", &attrs, &empty, 1280.0);
    assert_eq!(
        textarea.background_color,
        Some(Rgba {
            r: 243,
            g: 244,
            b: 246,
            a: 1.0
        })
    );
    // Multibyte hex must be None, never a slicing panic.
    assert_eq!(parse_color("#a\u{e9}"), None);
    assert_eq!(parse_color("#\u{e9}\u{e9}\u{e9}"), None);
    assert!(parse_color("transparent").is_some_and(|c| c.a == 0.0));
}
