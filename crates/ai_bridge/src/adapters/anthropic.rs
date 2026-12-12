use async_trait::async_trait;
use serde_json::{json, Value};

use crate::provider::{
    CompletionRequest, CompletionResponse, ContentPart, LlmProvider, MessageRole,
    ModelCapabilities, ProviderError, ReasoningEffort,
};

/// Wire adapter for Anthropic Messages API and Anthropic-compatible endpoints (e.g. Claude, MiniMax M4).
pub struct AnthropicProvider {
    id: String,
    base_url: String,
    api_key: String,
    caps: ModelCapabilities,
    http: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(
        id: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        caps: ModelCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            caps,
            http: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut system_blocks = Vec::new();
        let mut messages = Vec::new();

        for msg in &req.messages {
            if msg.role == MessageRole::System {
                for p in &msg.parts {
                    if let ContentPart::Text(t) = p {
                        let mut blk = json!({ "type": "text", "text": t });
                        if msg.cache_breakpoint && self.caps.supports_prompt_cache {
                            blk["cache_control"] = json!({ "type": "ephemeral" });
                        }
                        system_blocks.push(blk);
                    }
                }
                continue;
            }

            let role = match msg.role {
                MessageRole::Assistant => "assistant",
                MessageRole::User | MessageRole::Tool => "user",
                MessageRole::System => unreachable!(),
            };

            let content: Vec<Value> = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(t) => Some(json!({ "type": "text", "text": t })),
                    ContentPart::ImagePng { base64 } if self.caps.supports_vision => Some(json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": "image/png", "data": base64 }
                    })),
                    ContentPart::ToolCall {
                        id,
                        name,
                        arguments,
                    } => Some(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": arguments
                    })),
                    ContentPart::ToolResult {
                        call_id,
                        content,
                        is_error,
                    } => Some(json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                        "is_error": is_error
                    })),
                    _ => None,
                })
                .collect();

            messages.push(json!({ "role": role, "content": content }));
        }

        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema
                });
                if idx + 1 == req.tools.len() && self.caps.supports_prompt_cache {
                    tool["cache_control"] = json!({ "type": "ephemeral" });
                }
                tool
            })
            .collect();

        let mut body = json!({
            "model": req.model_id,
            "max_tokens": req.max_output_tokens,
            "system": system_blocks,
            "messages": messages,
            "tools": tools,
        });

        if self.caps.supports_reasoning_effort {
            if let Some(effort) = req.effort {
                body["effort"] = json!(match effort {
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                });
            }
        }

        let endpoint = format!("{}/v1/messages", self.base_url);
        let resp = self
            .http
            .post(endpoint)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?;

        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?;

        if status == 429 {
            return Err(ProviderError::RateLimited {
                retry_after_ms: Some(1500),
            });
        }
        if !(200..300).contains(&status) {
            return Err(ProviderError::HttpStatus { status, body: text });
        }

        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| ProviderError::InvalidToolCall(e.to_string()))?;
        let mut parts = Vec::new();
        if let Some(blocks) = parsed["content"].as_array() {
            for blk in blocks {
                match blk["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = blk["text"].as_str() {
                            parts.push(ContentPart::Text(t.to_string()));
                        }
                    }
                    Some("tool_use") => {
                        let id = blk["id"].as_str().unwrap_or("toolu_0").to_string();
                        let name = blk["name"]
                            .as_str()
                            .ok_or_else(|| ProviderError::InvalidToolCall("missing name".into()))?
                            .to_string();
                        let arguments = blk.get("input").cloned().unwrap_or_else(|| json!({}));
                        parts.push(ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        });
                    }
                    _ => {}
                }
            }
        }

        Ok(CompletionResponse {
            parts,
            input_tokens: parsed["usage"]["input_tokens"].as_u64().unwrap_or(0) as u32,
            cached_input_tokens: parsed["usage"]["cache_read_input_tokens"]
                .as_u64()
                .unwrap_or(0) as u32,
            output_tokens: parsed["usage"]["output_tokens"].as_u64().unwrap_or(0) as u32,
        })
    }
}
