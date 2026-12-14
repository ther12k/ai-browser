use ipc_proto::messages::{AgentAction, KeyboardKey, MouseButton, ScrollAlignment};
use ipc_proto::types::AgentNodeId;
use serde_json::{json, Value};

use crate::provider::CanonicalToolDef;

/// Single delegation tool exposed to the main side-panel Orchestrator.
pub fn orchestrator_delegation_tool() -> CanonicalToolDef {
    CanonicalToolDef {
        name: "delegate_browser_task".into(),
        description: "Spawn an isolated BrowserSubagent to execute a bounded multi-step web task and return a compact artifact.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "goal": { "type": "string", "description": "Concrete user objective for the browser subagent." },
                "done_condition": { "type": "string", "description": "Verifiable condition indicating task completion." },
                "start_url": { "type": "string", "description": "Optional starting HTTP(S) URL." },
                "allowed_domains": { "type": "array", "items": { "type": "string" } },
                "max_steps": { "type": "integer", "minimum": 1, "maximum": 40, "default": 15 }
            },
            "required": ["goal", "done_condition"]
        }),
    }
}

/// Narrow primitive tool surface exposed exclusively inside `BrowserSubagent`.
pub fn subagent_browser_tools() -> Vec<CanonicalToolDef> {
    vec![
        CanonicalToolDef {
            name: "click".into(),
            description: "Click a visible interactive element by its AgentNodeId (#id).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
                },
                "required": ["node_id"]
            }),
        },
        CanonicalToolDef {
            name: "type_text".into(),
            description: "Type text into a visible non-password text input or textarea.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "text": { "type": "string" },
                    "clear_first": { "type": "boolean", "default": true },
                    "press_enter": { "type": "boolean", "default": false }
                },
                "required": ["node_id", "text"]
            }),
        },
        CanonicalToolDef {
            name: "select_option".into(),
            description: "Select a dropdown option value on a <select> control.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "option_value": { "type": "string" }
                },
                "required": ["node_id", "option_value"]
            }),
        },
        CanonicalToolDef {
            name: "scroll".into(),
            description: "Scroll to a specific AgentNodeId (node_id), scroll an overflow container by pixel deltas (container_node_id, e.g. a GenericInteractive scroll container from the snapshot, with delta_x/delta_y), or scroll the document by pixel deltas.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "container_node_id": { "type": "integer", "minimum": 1 },
                    "delta_x": { "type": "number", "default": 0.0 },
                    "delta_y": { "type": "number", "default": 480.0 }
                }
            }),
        },
        CanonicalToolDef {
            name: "scroll_into_view".into(),
            description: "Scroll a node into view with block/inline alignment (start|center|end|nearest, default nearest), through nested scroll containers then the document. Does not change focus; password/hidden targets are refused.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "block": { "type": "string", "enum": ["start", "center", "end", "nearest"], "default": "nearest" },
                    "inline": { "type": "string", "enum": ["start", "center", "end", "nearest"], "default": "nearest" }
                },
                "required": ["node_id"]
            }),
        },
        CanonicalToolDef {
            name: "press_key".into(),
            description: "Press Tab, Shift+Tab, Enter, Escape, or Space on the focused element (deterministic keyboard traversal/activation; Space activates button/checkbox/radio and advances a select, never inserts text).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "enum": ["tab", "shift_tab", "enter", "escape", "space"] }
                },
                "required": ["key"]
            }),
        },
        CanonicalToolDef {
            name: "navigate_history".into(),
            description: "Go back or forward one entry in the tab session history, or reload the current document. Policy-gated on the exact destination; returns the fresh observation.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "direction": { "type": "string", "enum": ["back", "forward", "reload"] }
                },
                "required": ["direction"]
            }),
        },
        CanonicalToolDef {
            name: "finish_task".into(),
            description: "Complete the delegated task once done_condition is verified and return structured results.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "result": { "type": "object" }
                },
                "required": ["summary"]
            }),
        },
        CanonicalToolDef {
            name: "request_human_takeover".into(),
            description: "Pause and ask the user to take over for logins, 2FA, CAPTCHAs, or payments.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "reason": { "type": "string" }
                },
                "required": ["reason"]
            }),
        },
    ]
}

/// Session-history direction for the
/// `navigate_history` tool (ADR-0082). Not an
/// `AgentAction`: traversal is policy-gated on the
/// peeked destination, not on a snapshot node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryToolDirection {
    Back,
    Forward,
    Reload,
}

pub fn parse_history_direction(args: &Value) -> Result<HistoryToolDirection, String> {
    match args["direction"].as_str() {
        Some("back") => Ok(HistoryToolDirection::Back),
        Some("forward") => Ok(HistoryToolDirection::Forward),
        Some("reload") => Ok(HistoryToolDirection::Reload),
        _ => Err("navigate_history direction must be back|forward|reload".to_string()),
    }
}

/// Converts a canonical LLM tool call into a strongly typed `AgentAction`.
pub fn parse_agent_action(tool_name: &str, args: &Value) -> Result<AgentAction, String> {
    match tool_name {
        "click" => {
            let id = required_node_id(args)?;
            let button = match args["button"].as_str().unwrap_or("left") {
                "right" => MouseButton::Right,
                "middle" => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            Ok(AgentAction::Click {
                node_id: id,
                button,
            })
        }
        "type_text" => {
            let id = required_node_id(args)?;
            let text = args["text"]
                .as_str()
                .ok_or_else(|| "missing string `text`".to_string())?
                .to_string();
            Ok(AgentAction::TypeText {
                node_id: id,
                text,
                clear_first: args["clear_first"].as_bool().unwrap_or(true),
                press_enter: args["press_enter"].as_bool().unwrap_or(false),
            })
        }
        "select_option" => {
            let id = required_node_id(args)?;
            let option_value = args["option_value"]
                .as_str()
                .ok_or_else(|| "missing string `option_value`".to_string())?
                .to_string();
            Ok(AgentAction::SelectOption {
                node_id: id,
                option_value,
            })
        }
        "scroll" => {
            let node_id = args.get("node_id").and_then(|v| v.as_u64());
            let container_id = args.get("container_node_id").and_then(|v| v.as_u64());
            if node_id.is_some() && container_id.is_some() {
                return Err(
                    "scroll takes either node_id or container_node_id, not both".to_string()
                );
            }
            let delta = |key: &str, default: f64| -> Result<f32, String> {
                let value = args[key].as_f64().unwrap_or(default) as f32;
                if value.is_finite() {
                    Ok(value)
                } else {
                    Err(format!("scroll {key} must be finite"))
                }
            };
            if let Some(raw_id) = container_id {
                Ok(AgentAction::ScrollContainer {
                    node_id: AgentNodeId(
                        u32::try_from(raw_id)
                            .map_err(|_| "container_node_id out of u32 range".to_string())?,
                    ),
                    delta_x: delta("delta_x", 0.0)?,
                    delta_y: delta("delta_y", 480.0)?,
                })
            } else if let Some(raw_id) = node_id {
                Ok(AgentAction::ScrollToNode {
                    node_id: AgentNodeId(
                        u32::try_from(raw_id)
                            .map_err(|_| "node_id out of u32 range".to_string())?,
                    ),
                })
            } else {
                Ok(AgentAction::ScrollBy {
                    delta_x: delta("delta_x", 0.0)?,
                    delta_y: delta("delta_y", 480.0)?,
                })
            }
        }
        "scroll_into_view" => {
            let id = required_node_id(args)?;
            let alignment = |key: &str| -> Result<ScrollAlignment, String> {
                match args.get(key) {
                    None => Ok(ScrollAlignment::Nearest),
                    Some(value) => {
                        value
                            .as_str()
                            .and_then(ScrollAlignment::parse)
                            .ok_or_else(|| {
                                format!("scroll_into_view {key} must be start|center|end|nearest")
                            })
                    }
                }
            };
            Ok(AgentAction::ScrollIntoView {
                node_id: id,
                block: alignment("block")?,
                inline: alignment("inline")?,
            })
        }
        "press_key" => {
            let key = match args["key"].as_str() {
                Some("tab") => KeyboardKey::Tab,
                Some("shift_tab") => KeyboardKey::ShiftTab,
                Some("enter") => KeyboardKey::Enter,
                Some("escape") => KeyboardKey::Escape,
                Some("space") => KeyboardKey::Space,
                _ => {
                    return Err("press_key key must be tab|shift_tab|enter|escape|space".to_string())
                }
            };
            Ok(AgentAction::PressKey { key })
        }
        other => Err(format!("unknown browser tool `{other}`")),
    }
}

fn required_node_id(args: &Value) -> Result<AgentNodeId, String> {
    let raw = args["node_id"]
        .as_u64()
        .ok_or_else(|| "missing integer `node_id`".to_string())?;
    u32::try_from(raw)
        .map(AgentNodeId)
        .map_err(|_| "node_id out of u32 range".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_tool_container_node_id_maps_to_scroll_container() {
        let action = parse_agent_action(
            "scroll",
            &json!({"container_node_id": 42, "delta_x": 0.0, "delta_y": 300.0}),
        )
        .expect("scroll container action");
        assert!(matches!(
            action,
            AgentAction::ScrollContainer {
                node_id: AgentNodeId(42),
                delta_x,
                delta_y,
            } if delta_x == 0.0 && delta_y == 300.0
        ));
    }

    #[test]
    fn scroll_tool_both_node_ids_is_rejected() {
        assert!(
            parse_agent_action("scroll", &json!({"node_id": 1, "container_node_id": 2}),).is_err()
        );
    }
    #[test]
    fn scroll_into_view_tool_defaults_nearest_and_validates_alignment() {
        // Defaults: both axes nearest (minimal reveal).
        let action = parse_agent_action("scroll_into_view", &json!({"node_id": 7}))
            .expect("scroll_into_view parses");
        assert!(matches!(
            action,
            AgentAction::ScrollIntoView {
                node_id: AgentNodeId(7),
                block: ScrollAlignment::Nearest,
                inline: ScrollAlignment::Nearest,
            }
        ));
        // Explicit alignments map through.
        let action = parse_agent_action(
            "scroll_into_view",
            &json!({"node_id": 7, "block": "center", "inline": "end"}),
        )
        .expect("aligned scroll_into_view parses");
        assert!(matches!(
            action,
            AgentAction::ScrollIntoView {
                block: ScrollAlignment::Center,
                inline: ScrollAlignment::End,
                ..
            }
        ));
        // Invalid / non-string alignment and missing node
        // id refuse; the tool is exposed to the subagent.
        assert!(parse_agent_action(
            "scroll_into_view",
            &json!({"node_id": 7, "block": "middle"})
        )
        .is_err());
        assert!(
            parse_agent_action("scroll_into_view", &json!({"node_id": 7, "inline": 3})).is_err()
        );
        assert!(parse_agent_action("scroll_into_view", &json!({"block": "center"})).is_err());
        assert!(
            subagent_browser_tools()
                .iter()
                .any(|tool| tool.name == "scroll_into_view"),
            "scroll_into_view tool is exposed to the subagent"
        );
        // The existing scroll tool is unchanged.
        assert!(matches!(
            parse_agent_action("scroll", &json!({"node_id": 7})).expect("scroll parses"),
            AgentAction::ScrollToNode {
                node_id: AgentNodeId(7)
            }
        ));
    }

    #[test]
    fn navigate_history_direction_parses_back_forward_reload_only() {
        for (raw, want) in [
            ("back", HistoryToolDirection::Back),
            ("forward", HistoryToolDirection::Forward),
            ("reload", HistoryToolDirection::Reload),
        ] {
            assert_eq!(
                parse_history_direction(&json!({"direction": raw})).expect("direction parses"),
                want
            );
        }
        assert!(parse_history_direction(&json!({"direction": "sideways"})).is_err());
        assert!(parse_history_direction(&json!({})).is_err());
        assert!(
            subagent_browser_tools()
                .iter()
                .any(|tool| tool.name == "navigate_history"),
            "navigate_history tool is exposed to the subagent"
        );
    }
}
