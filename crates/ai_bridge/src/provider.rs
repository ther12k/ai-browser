use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelTier {
    /// Low-latency single-step clicks, form fills, tab triage
    Fast,
    /// Multi-step planning, cross-tab research, error recovery
    Reasoning,
    /// Multimodal Set-of-Mark / canvas inspection
    Vision,
    /// Local-only execution for private/intranet tabs (zero external egress)
    LocalPrivate,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub max_context_tokens: u32,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_prompt_cache: bool,
    pub supports_reasoning_effort: bool,
    pub is_local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContentPart {
    Text(String),
    ImagePng {
        base64: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub parts: Vec<ContentPart>,
    /// Hint for adapters that support prefix caching (e.g., Anthropic / Gemini / MiniMax).
    pub cache_breakpoint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model_id: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<CanonicalToolDef>,
    pub max_output_tokens: u32,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone)]
pub struct CompletionResponse {
    pub parts: Vec<ContentPart>,
    pub input_tokens: u32,
    pub cached_input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("network/transport error: {0}")]
    Transport(String),
    #[error("rate limited; retry after {retry_after_ms:?} ms")]
    RateLimited { retry_after_ms: Option<u64> },
    #[error("provider rejected request ({status}): {body}")]
    HttpStatus { status: u16, body: String },
    #[error("malformed tool call from model: {0}")]
    InvalidToolCall(String),
    #[error("no eligible provider registered for tier {0:?}")]
    NoEligibleProvider(ModelTier),
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self, model_id: &str) -> ModelCapabilities;
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError>;
}
