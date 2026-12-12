use ipc_proto::messages::{AgentAction, MouseButton};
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
            description: "Scroll either to a specific AgentNodeId or by pixel deltas.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "integer", "minimum": 1 },
                    "delta_x": { "type": "number", "default": 0.0 },
                    "delta_y": { "type": "number", "default": 480.0 }
                }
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
            if let Some(raw_id) = args.get("node_id").and_then(|v| v.as_u64()) {
                Ok(AgentAction::ScrollToNode {
                    node_id: AgentNodeId(raw_id as u32),
                })
            } else {
                Ok(AgentAction::ScrollBy {
                    delta_x: args["delta_x"].as_f64().unwrap_or(0.0) as f32,
                    delta_y: args["delta_y"].as_f64().unwrap_or(480.0) as f32,
                })
            }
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
