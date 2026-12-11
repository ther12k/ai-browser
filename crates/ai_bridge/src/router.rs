use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use url::Url;

use crate::provider::{
    CanonicalToolDef, ChatMessage, CompletionRequest, CompletionResponse, LlmProvider, ModelTier,
    ProviderError, ReasoningEffort,
};

#[derive(Clone)]
pub struct ModelEndpoint {
    pub provider: Arc<dyn LlmProvider>,
    pub model_id: String,
    pub max_output_tokens: u32,
}

/// Capability- and privacy-aware model router with ordered failover per `ModelTier`.
pub struct ModelRouter {
    tiers: HashMap<ModelTier, Vec<ModelEndpoint>>,
    private_hosts: HashSet<String>,
}

impl Default for ModelRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelRouter {
    pub fn new() -> Self {
        let mut private_hosts = HashSet::new();
        private_hosts.insert("localhost".to_string());
        private_hosts.insert("127.0.0.1".to_string());
        private_hosts.insert("::1".to_string());
        Self {
            tiers: HashMap::new(),
            private_hosts,
        }
    }

    pub fn add_private_host(&mut self, host: impl Into<String>) {
        self.private_hosts.insert(host.into().to_ascii_lowercase());
    }

    pub fn register(&mut self, tier: ModelTier, endpoint: ModelEndpoint) {
        self.tiers.entry(tier).or_default().push(endpoint);
    }

    pub fn is_private_url(&self, raw_url: &str) -> bool {
        let Ok(parsed) = Url::parse(raw_url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let lower = host.to_ascii_lowercase();
        self.private_hosts.contains(&lower)
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
            || lower.starts_with("10.")
            || lower.starts_with("192.168.")
    }

    /// Selects the highest-priority eligible endpoint and fails over on transient errors.
    /// Automatically pins private/intranet URLs to `ModelTier::LocalPrivate` with zero cloud fallback.
    pub async fn complete_for_tier(
        &self,
        requested_tier: ModelTier,
        active_url: &str,
        messages: Vec<ChatMessage>,
        tools: Vec<CanonicalToolDef>,
        effort: Option<ReasoningEffort>,
    ) -> Result<CompletionResponse, ProviderError> {
        let effective_tier = if self.is_private_url(active_url) {
            ModelTier::LocalPrivate
        } else {
            requested_tier
        };

        let candidates = self
            .tiers
            .get(&effective_tier)
            .ok_or(ProviderError::NoEligibleProvider(effective_tier))?;

        let mut last_err = ProviderError::NoEligibleProvider(effective_tier);
        for ep in candidates {
            let caps = ep.provider.capabilities(&ep.model_id);
            if effective_tier == ModelTier::LocalPrivate && !caps.is_local {
                continue;
            }
            if requested_tier == ModelTier::Vision && !caps.supports_vision {
                continue;
            }

            let req = CompletionRequest {
                model_id: ep.model_id.clone(),
                messages: messages.clone(),
                tools: tools.clone(),
                max_output_tokens: ep.max_output_tokens,
                effort,
            };

            match ep.provider.complete(req).await {
                Ok(resp) => return Ok(resp),
                Err(err @ ProviderError::RateLimited { .. })
                | Err(err @ ProviderError::Transport(_)) => {
                    tracing::warn!(
                        provider = ep.provider.id(),
                        model = %ep.model_id,
                        "transient LLM failure, failing over: {err}"
                    );
                    last_err = err;
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_err)
    }
}
