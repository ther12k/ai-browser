use std::fmt::Write;

pub const CONTROL_COUNT: usize = 1_000;

pub fn html() -> String {
    let mut html = String::from("<html><body><form>");
    for i in 0..CONTROL_COUNT {
        match i {
            0..400 => write!(html, r#"<label for="c{i}">Field {i}</label><input id="c{i}" type="text">"#),
            400..600 => write!(html, r#"<label>Field {i}<input id="c{i}" type="text"></label>"#),
            600..800 => write!(html, r#"<span id="l{i}">Field {i}</span><input id="c{i}" type="text" aria-labelledby="l{i}">"#),
            800..900 => write!(html, r#"<button id="c{i}" aria-label="Field {i}">Button</button>"#),
            900..950 => write!(html, r#"<label for="c{i}">Field {i}</label><select id="c{i}"><option>One</option><option>Two</option><option>Three</option></select>"#),
            _ => write!(html, r#"<label>Field {i}<textarea id="c{i}"></textarea></label>"#),
        }
        .unwrap();
    }
    html.push_str("</form></body></html>");
    html
}
