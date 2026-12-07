//! Provider trait and wire types (DESIGN §8.1).
//!
//! `GenerationRequest.model` is **always** `ModelConfig.model_name`; `id` is never
//! written into a request (naming rule, §8.1).

use async_trait::async_trait;
use converge_models::{FinishReason, ProviderError, ProviderHealth};
use serde::{Deserialize, Serialize};

/// The trait is per endpoint; one endpoint may serve several models.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError>;

    async fn health_check(&self) -> Result<ProviderHealth, ProviderError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationRequest {
    /// Upstream model name (`ModelConfig.model_name`).
    pub model: String,
    pub system_prompt: String,
    pub user_prompt: String,
    pub temperature: f32,
    pub max_output_tokens: u32,
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    /// Local portfolio `id` used to disambiguate identical upstream `model_name`s across
    /// endpoints (D5); never sent on the upstream wire payload (§8.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerationResponse {
    pub content: String,
    pub finish_reason: FinishReason,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub latency_ms: u64,
}
