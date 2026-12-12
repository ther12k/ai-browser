use async_trait::async_trait;
use serde_json::{json, Value};

use crate::provider::{
    CompletionRequest, CompletionResponse, ContentPart, LlmProvider, MessageRole,
    ModelCapabilities, ProviderError,
};

/// Native Gemini generateContent wire adapter with multimodal PNG and function declarations.
pub struct GeminiProvider {
    id: String,
    api_key: String,
    caps: ModelCapabilities,
    http: reqwest::Client,
}

impl GeminiProvider {
    pub fn new(id: impl Into<String>, api_key: impl Into<String>, caps: ModelCapabilities) -> Self {
        Self {
            id: id.into(),
            api_key: api_key.into(),
            caps,
            http: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, _model_id: &str) -> ModelCapabilities {
        self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut system_parts = Vec::new();
        let mut contents = Vec::new();

        for msg in &req.messages {
            if msg.role == MessageRole::System {
                for p in &msg.parts {
                    if let ContentPart::Text(t) = p {
                        system_parts.push(json!({ "text": t }));
                    }
                }
                continue;
            }

            let role = match msg.role {
                MessageRole::Assistant => "model",
                MessageRole::User | MessageRole::Tool => "user",
                MessageRole::System => unreachable!(),
            };

            let parts: Vec<Value> = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(t) => Some(json!({ "text": t })),
                    ContentPart::ImagePng { base64 } if self.caps.supports_vision => Some(json!({
                        "inlineData": { "mimeType": "image/png", "data": base64 }
                    })),
                    ContentPart::ToolCall {
                        name, arguments, ..
                    } => Some(json!({
                        "functionCall": { "name": name, "args": arguments }
                    })),
                    ContentPart::ToolResult {
                        call_id, content, ..
                    } => Some(json!({
                        "functionResponse": {
                            "name": call_id,
                            "response": { "output": content }
                        }
                    })),
                    _ => None,
                })
                .collect();

            contents.push(json!({ "role": role, "parts": parts }));
        }

        let func_decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema
                })
            })
            .collect();

        let body = json!({
            "systemInstruction": { "parts": system_parts },
            "contents": contents,
            "tools": [{ "functionDeclarations": func_decls }],
            "generationConfig": { "maxOutputTokens": req.max_output_tokens }
        });

        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            req.model_id
        );
        let resp = self
            .http
            .post(endpoint)
            .header("x-goog-api-key", &self.api_key)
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
        if let Some(resp_parts) = parsed["candidates"][0]["content"]["parts"].as_array() {
            for (idx, p) in resp_parts.iter().enumerate() {
                if let Some(t) = p["text"].as_str() {
                    parts.push(ContentPart::Text(t.to_string()));
                }
                if let Some(fc) = p.get("functionCall") {
                    let name = fc["name"]
                        .as_str()
                        .ok_or_else(|| ProviderError::InvalidToolCall("missing fn name".into()))?
                        .to_string();
                    let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                    parts.push(ContentPart::ToolCall {
                        id: format!("gemini_call_{idx}"),
                        name,
                        arguments,
                    });
                }
            }
        }

        Ok(CompletionResponse {
            parts,
            input_tokens: parsed["usageMetadata"]["promptTokenCount"]
                .as_u64()
                .unwrap_or(0) as u32,
            cached_input_tokens: parsed["usageMetadata"]["cachedContentTokenCount"]
                .as_u64()
                .unwrap_or(0) as u32,
            output_tokens: parsed["usageMetadata"]["candidatesTokenCount"]
                .as_u64()
                .unwrap_or(0) as u32,
        })
    }
}
