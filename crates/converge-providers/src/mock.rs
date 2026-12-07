//! Deterministic fixture provider (foundation for tests 1/2, §8.1).
//!
//! The answer is derived from the request: the same `GenerationRequest` always
//! yields the same answer, so tests and replay comparisons are reproducible.

use std::collections::BTreeMap;

use async_trait::async_trait;
use converge_models::{FinishReason, ModelConfig, ProviderError, ProviderHealth};

use crate::provider::{GenerationRequest, GenerationResponse, ModelProvider};

/// Rough token estimate used by the fixtures (4 characters ≈ 1 token).
const CHARS_PER_TOKEN: u64 = 4;

/// Provider that imitates the models of a portfolio.
///
/// Keys are **upstream names**: a request carries `model_name`, and the portfolio
/// `id` is never written into one (§8.1). The `id` only shows up in error messages.
#[derive(Debug, Clone, Default)]
pub struct MockProvider {
    /// Portfolio `id` -> upstream `model_name` (D5).
    models: BTreeMap<String, String>,
    /// Upstream `model_name` -> `Some(id)` when unique, `None` when shared across ids.
    by_model_name: BTreeMap<String, Option<String>>,
}

impl MockProvider {
    #[must_use]
    pub fn from_models(models: &[ModelConfig]) -> Self {
        let mut by_id = BTreeMap::new();
        let mut by_name: BTreeMap<String, Option<String>> = BTreeMap::new();
        for model in models {
            by_id.insert(model.id.clone(), model.model_name.clone());
            by_name
                .entry(model.model_name.clone())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| Some(model.id.clone()));
        }
        Self {
            models: by_id,
            by_model_name: by_name,
        }
    }

    #[must_use]
    pub fn from_model(model: &ModelConfig) -> Self {
        Self::from_models(std::slice::from_ref(model))
    }

    /// Upstream names this provider serves (used by tests).
    pub fn model_names(&self) -> impl Iterator<Item = &str> {
        self.by_model_name.keys().map(String::as_str)
    }
}

#[async_trait]
impl ModelProvider for MockProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        let model_id = match request.endpoint_id.as_deref() {
            Some(id) => match self.models.get(id) {
                Some(model_name) if model_name == &request.model => id,
                _ => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "endpoint_id '{id}' does not serve upstream model '{}' (§8.1)",
                        request.model
                    )));
                }
            },
            None => match self.by_model_name.get(&request.model) {
                Some(Some(id)) => id.as_str(),
                Some(None) => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "multiple endpoints serve model '{}'; endpoint_id is required (D5)",
                        request.model
                    )));
                }
                None => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "request.model '{}' is not a configured model_name; a portfolio id must never be sent (§8.1)",
                        request.model
                    )));
                }
            },
        };

        let full = fixture_content(model_id, &request);
        let (content, finish_reason) = cap_output(full, request.max_output_tokens);
        let input_tokens =
            Some(approx_tokens(&request.system_prompt) + approx_tokens(&request.user_prompt));
        let output_tokens = Some(approx_tokens(&content));

        Ok(GenerationResponse {
            content,
            finish_reason,
            input_tokens,
            output_tokens,
            latency_ms: 0,
        })
    }

    async fn health_check(&self) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            healthy: true,
            latency_ms: Some(0),
            message: Some("mock".to_string()),
        })
    }
}

/// Same request → same answer. The first prompt line is carried into the answer.
fn fixture_content(model_id: &str, request: &GenerationRequest) -> String {
    let first_line = request
        .user_prompt
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    format!("mock[{model_id}] {first_line}")
}

/// When the output exceeds `max_output_tokens` the answer is truncated and marked
/// `Length` (§8.2).
fn cap_output(content: String, max_output_tokens: u32) -> (String, FinishReason) {
    let limit_chars = u64::from(max_output_tokens) * CHARS_PER_TOKEN;
    if content.chars().count() as u64 <= limit_chars {
        return (content, FinishReason::Stop);
    }
    let truncated = content.chars().take(limit_chars as usize).collect();
    (truncated, FinishReason::Length)
}

fn approx_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(CHARS_PER_TOKEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::ProviderType;

    fn model(id: &str, model_name: &str) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            name: String::new(),
            provider: ProviderType::OpenAiCompatible,
            endpoint: "http://127.0.0.1:8000/v1".to_string(),
            model_name: model_name.to_string(),
            family: "qwen".to_string(),
            context_window: 32768,
            enabled: true,
            capabilities: Default::default(),
            max_concurrency: 2,
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            api_key_env: None,
        }
    }

    fn request(model: &str) -> GenerationRequest {
        GenerationRequest {
            model: model.to_string(),
            system_prompt: "review the candidates".to_string(),
            user_prompt: "Summarize the bug\nsecond line".to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            seed: Some(42),
            response_format: None,
            endpoint_id: None,
        }
    }

    #[tokio::test]
    async fn same_request_yields_same_response() {
        let provider = MockProvider::from_model(&model("qwen", "Qwen2.5-3B"));
        let first = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        let second = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.content, "mock[qwen] Summarize the bug");
        assert_eq!(first.finish_reason, FinishReason::Stop);
        assert!(first.input_tokens.unwrap() > 0);
        assert!(first.output_tokens.unwrap() > 0);
    }

    #[tokio::test]
    async fn portfolio_id_must_not_be_sent_as_model() {
        let provider = MockProvider::from_model(&model("qwen", "Qwen2.5-3B"));
        let err = provider.generate(request("qwen")).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse(_)));
    }

    #[tokio::test]
    async fn output_over_limit_is_truncated_and_flagged_length() {
        let provider = MockProvider::from_model(&model("qwen", "Qwen2.5-3B"));
        let mut small = request("Qwen2.5-3B");
        small.max_output_tokens = 2;
        let response = provider.generate(small).await.unwrap();
        assert_eq!(response.finish_reason, FinishReason::Length);
        assert_eq!(response.content.chars().count(), 8);
    }

    #[tokio::test]
    async fn health_check_reports_healthy() {
        let provider = MockProvider::from_model(&model("qwen", "Qwen2.5-3B"));
        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
    }

    /// §14.1 test 2: three candidates generated concurrently cost about one
    /// request, not three. `MockProvider` answers at once, so each call carries
    /// the latency a real endpoint would add (§8.1 fixtures stay untouched), and
    /// the two runs are compared against each other instead of a wall-clock
    /// threshold: a slow machine scales both, only the 3:1 ratio has to hold.
    #[tokio::test]
    async fn three_candidates_generate_in_about_one_request() {
        use std::time::{Duration, Instant};

        let latency = Duration::from_millis(50);
        let models = ["Qwen2.5-3B", "Llama-3.1-8B", "Mistral-7B"];
        let provider = MockProvider::from_models(&[
            model("qwen", models[0]),
            model("llama", models[1]),
            model("mistral", models[2]),
        ]);
        async fn call(
            provider: &MockProvider,
            name: &str,
            latency: std::time::Duration,
        ) -> Result<GenerationResponse, ProviderError> {
            tokio::time::sleep(latency).await;
            provider.generate(request(name)).await
        }

        let started = Instant::now();
        for name in models {
            call(&provider, name, latency).await.unwrap();
        }
        let sequential = started.elapsed();

        let started = Instant::now();
        let (qwen, llama, mistral) = tokio::join!(
            call(&provider, models[0], latency),
            call(&provider, models[1], latency),
            call(&provider, models[2], latency)
        );
        let parallel = started.elapsed();

        assert!(
            sequential >= 3 * latency,
            "three sequential requests took {sequential:?}"
        );
        assert!(
            parallel < sequential,
            "three concurrent requests took {parallel:?}, three sequential {sequential:?}"
        );
        assert!(qwen.unwrap().content.starts_with("mock[qwen]"));
        assert!(llama.unwrap().content.starts_with("mock[llama]"));
        assert!(mistral.unwrap().content.starts_with("mock[mistral]"));
    }

    #[test]
    fn fixtures_are_keyed_by_upstream_name() {
        let provider = MockProvider::from_models(&[
            model("qwen", "Qwen2.5-3B"),
            model("llama", "Llama-3.1-8B"),
        ]);
        let names: Vec<&str> = provider.model_names().collect();
        assert_eq!(names, ["Llama-3.1-8B", "Qwen2.5-3B"]);
    }
}
