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
    assert!(doc.scripts.is_empty(), "style must not be collected as a script");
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
    assert!(doc.scripts.is_empty(), "style must not be collected as a script");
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
        doc.get(doc.root).children, root_children_before,
        "remove_node(root) must not touch the root's children"
    );
    doc.append_child(doc.root, doc.root);
    assert_eq!(
        doc.get(doc.root).children, root_children_before,
        "append_child(root, root) must be a safe no-op"
    );
    doc.append_child(btn2, btn2);
    assert_eq!(
        doc.get(btn2).parent, None,
        "append_child(node, node) must be a safe no-op"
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
    assert_ne!(span, target, "the remaining .note must be the <span>, not #target");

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
    for bad in ["", "#", ".", "div.card", "div p", "div > p", "p.note", "[id=card]", "p:first-child", "*"] {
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
