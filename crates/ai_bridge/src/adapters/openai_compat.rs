use async_trait::async_trait;
use serde_json::{json, Value};

use crate::provider::{
    CompletionRequest, CompletionResponse, ContentPart, LlmProvider, MessageRole,
    ModelCapabilities, ProviderError, ReasoningEffort,
};

/// Wire adapter supporting OpenAI, MiniMax, DeepSeek, OpenRouter, Ollama, vLLM, and llama.cpp.
pub struct OpenAiCompatProvider {
    id: String,
    base_url: String,
    api_key: Option<String>,
    caps: ModelCapabilities,
    http: reqwest::Client,
}

impl OpenAiCompatProvider {
    pub fn new(
        id: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
        caps: ModelCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            caps,
            http: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut messages = Vec::new();
        for msg in &req.messages {
            match msg.role {
                MessageRole::System => {
                    let text = join_text(&msg.parts);
                    messages.push(json!({ "role": "system", "content": text }));
                }
                MessageRole::User => {
                    let content: Vec<Value> = msg
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Text(t) => Some(json!({ "type": "text", "text": t })),
                            ContentPart::ImagePng { base64 } if self.caps.supports_vision => {
                                Some(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("data:image/png;base64,{base64}") }
                                }))
                            }
                            _ => None,
                        })
                        .collect();
                    messages.push(json!({ "role": "user", "content": content }));
                }
                MessageRole::Assistant => {
                    let text = join_text(&msg.parts);
                    let tool_calls: Vec<Value> = msg
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::ToolCall {
                                id,
                                name,
                                arguments,
                            } => Some(json!({
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": arguments.to_string() }
                            })),
                            _ => None,
                        })
                        .collect();
                    let mut obj = json!({ "role": "assistant" });
                    if !text.is_empty() {
                        obj["content"] = json!(text);
                    }
                    if !tool_calls.is_empty() {
                        obj["tool_calls"] = json!(tool_calls);
                    }
                    messages.push(obj);
                }
                MessageRole::Tool => {
                    for p in &msg.parts {
                        if let ContentPart::ToolResult {
                            call_id, content, ..
                        } = p
                        {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id,
                                "content": content,
                            }));
                        }
                    }
                }
            }
        }

        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema
                    }
                })
            })
            .collect();

        let mut body = json!({
            "model": req.model_id,
            "messages": messages,
            "max_tokens": req.max_output_tokens,
        });
        if !tools.is_empty() && self.caps.supports_tools {
            body["tools"] = json!(tools);
        }
        if self.caps.supports_reasoning_effort {
            if let Some(effort) = req.effort {
                body["reasoning_effort"] = json!(match effort {
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                });
            }
        }

        let endpoint = format!("{}/chat/completions", self.base_url);
        let mut builder = self.http.post(endpoint).json(&body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }

        let resp = builder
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
        let msg = &parsed["choices"][0]["message"];
        let mut parts = Vec::new();
        if let Some(content) = msg["content"].as_str() {
            if !content.is_empty() {
                parts.push(ContentPart::Text(content.to_string()));
            }
        }
        if let Some(calls) = msg["tool_calls"].as_array() {
            for call in calls {
                let id = call["id"].as_str().unwrap_or("call_0").to_string();
                let name = call["function"]["name"]
                    .as_str()
                    .ok_or_else(|| ProviderError::InvalidToolCall("missing tool name".into()))?
                    .to_string();
                let raw_args = call["function"]["arguments"].as_str().unwrap_or("{}");
                let arguments: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                parts.push(ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }

        Ok(CompletionResponse {
            parts,
            input_tokens: parsed["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as u32,
            cached_input_tokens: parsed["usage"]["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0) as u32,
            output_tokens: parsed["usage"]["completion_tokens"].as_u64().unwrap_or(0) as u32,
        })
    }
}

fn join_text(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
