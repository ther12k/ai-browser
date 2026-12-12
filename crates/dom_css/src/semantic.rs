//! Semantic role inference for elements (agent snapshot roles).

use ipc_proto::types::SemanticRole;
use std::collections::HashMap;

pub(crate) fn infer_semantic_role(
    tag: &str,
    attrs: &HashMap<String, String>,
) -> Option<SemanticRole> {
    if let Some(aria_role) = attrs.get("role") {
        match aria_role.as_str() {
            "button" => return Some(SemanticRole::Button),
            "link" => return Some(SemanticRole::Link),
            "dialog" => return Some(SemanticRole::Dialog),
            "navigation" => return Some(SemanticRole::Navigation),
            _ => {}
        }
    }
    match tag {
        "button" => Some(SemanticRole::Button),
        "a" if attrs.contains_key("href") => Some(SemanticRole::Link),
        "input" => {
            let input_type = attrs.get("type").map(|s| s.as_str()).unwrap_or("text");
            match input_type {
                "password" => Some(SemanticRole::TextInput { is_password: true }),
                "checkbox" => Some(SemanticRole::Checkbox),
                "radio" => Some(SemanticRole::Radio),
                "submit" | "button" => Some(SemanticRole::Button),
                "hidden" => None,
                _ => Some(SemanticRole::TextInput { is_password: false }),
            }
        }
        "textarea" => Some(SemanticRole::TextArea),
        "select" => Some(SemanticRole::Select),
        "dialog" => Some(SemanticRole::Dialog),
        "nav" => Some(SemanticRole::Navigation),
        "img" => Some(SemanticRole::Image),
        "canvas" => Some(SemanticRole::Canvas),
        "h1" => Some(SemanticRole::Heading { level: 1 }),
        "h2" => Some(SemanticRole::Heading { level: 2 }),
        "h3" => Some(SemanticRole::Heading { level: 3 }),
        "p" | "span" | "li" | "label" => Some(SemanticRole::Text),
        _ => None,
    }
}
