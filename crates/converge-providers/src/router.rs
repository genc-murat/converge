//! Mixed-provider router (`PortfolioProvider`) dispatching requests across enabled
//! `openai-compatible`, `anthropic`, and `gemini` endpoints in one portfolio.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use async_trait::async_trait;
use converge_models::{ModelConfig, ProviderError, ProviderHealth, ProviderType};

use crate::anthropic::AnthropicProvider;
use crate::gemini::GeminiProvider;
use crate::http::HttpTimeouts;
use crate::openai::OpenAiCompatibleProvider;
use crate::provider::{GenerationRequest, GenerationResponse, ModelProvider};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    OpenAi,
    Anthropic,
    Gemini,
}

/// Multi-provider dispatcher routing each model in a mixed portfolio to its wire protocol.
#[derive(Debug)]
pub struct PortfolioProvider {
    openai: Option<OpenAiCompatibleProvider>,
    anthropic: Option<AnthropicProvider>,
    gemini: Option<GeminiProvider>,
    by_id: BTreeMap<String, (Route, String)>,
    by_model_name: BTreeMap<String, Option<Route>>,
}

impl PortfolioProvider {
    /// Builds sub-providers for every enabled model in `models`.
    pub fn from_models(models: &[ModelConfig]) -> Result<Self, ProviderError> {
        Self::from_models_with_timeouts(models, HttpTimeouts::default())
    }

    /// [`Self::from_models`] with explicit §8.3 client time limits.
    pub fn from_models_with_timeouts(
        models: &[ModelConfig],
        timeouts: HttpTimeouts,
    ) -> Result<Self, ProviderError> {
        let mut openai_models = Vec::new();
        let mut anthropic_models = Vec::new();
        let mut gemini_models = Vec::new();
        let mut seen_ids = BTreeSet::new();
        let mut by_id = BTreeMap::new();
        let mut by_model_name: BTreeMap<String, Option<Route>> = BTreeMap::new();

        for model in models.iter().filter(|m| m.enabled) {
            if !seen_ids.insert(model.id.clone()) {
                return Err(ProviderError::Unsupported(format!(
                    "duplicate portfolio model id '{}'",
                    model.id
                )));
            }
            let route = match model.provider {
                ProviderType::OpenAiCompatible => {
                    openai_models.push(model.clone());
                    Route::OpenAi
                }
                ProviderType::OllamaNative => {
                    let mut normalized = model.clone();
                    normalized.provider = ProviderType::OpenAiCompatible;
                    let trimmed = normalized.endpoint.trim_end_matches('/');
                    if !trimmed.ends_with("/v1") {
                        normalized.endpoint = format!("{trimmed}/v1");
                    }
                    openai_models.push(normalized);
                    Route::OpenAi
                }
                ProviderType::Anthropic => {
                    anthropic_models.push(model.clone());
                    Route::Anthropic
                }
                ProviderType::Gemini => {
                    gemini_models.push(model.clone());
                    Route::Gemini
                }
                ProviderType::HuggingFace => {
                    return Err(ProviderError::Unsupported(format!(
                        "model '{}': unsupported provider wire format {:?}",
                        model.id, model.provider
                    )));
                }
            };
            by_id.insert(model.id.clone(), (route, model.model_name.clone()));
            by_model_name
                .entry(model.model_name.clone())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(route));
        }

        if by_id.is_empty() {
            return Err(ProviderError::Unsupported(
                "no enabled model in the portfolio".to_string(),
            ));
        }

        let openai = (!openai_models.is_empty())
            .then(|| OpenAiCompatibleProvider::from_models_with_timeouts(&openai_models, timeouts))
            .transpose()?;
        let anthropic = (!anthropic_models.is_empty())
            .then(|| AnthropicProvider::from_models_with_timeouts(&anthropic_models, timeouts))
            .transpose()?;
        let gemini = (!gemini_models.is_empty())
            .then(|| GeminiProvider::from_models_with_timeouts(&gemini_models, timeouts))
            .transpose()?;

        Ok(Self {
            openai,
            anthropic,
            gemini,
            by_id,
            by_model_name,
        })
    }

    fn resolve_route(&self, request: &GenerationRequest) -> Result<Route, ProviderError> {
        match request.endpoint_id.as_deref() {
            Some(id) => match self.by_id.get(id) {
                Some((route, model_name)) if model_name == &request.model => Ok(*route),
                _ => Err(ProviderError::InvalidResponse(format!(
                    "endpoint_id '{id}' does not match configured upstream model '{}' (§8.1)",
                    request.model
                ))),
            },
            None => match self.by_model_name.get(&request.model) {
                Some(Some(route)) => Ok(*route),
                Some(None) => Err(ProviderError::InvalidResponse(format!(
                    "multiple endpoints serve model '{}'; endpoint_id is required (D5)",
                    request.model
                ))),
                None => Err(ProviderError::InvalidResponse(format!(
                    "request.model '{}' is not a configured model_name; a portfolio id must \
                     never be sent (§8.1)",
                    request.model
                ))),
            },
        }
    }
}

#[async_trait]
impl ModelProvider for PortfolioProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        match self.resolve_route(&request)? {
            Route::OpenAi => {
                self.openai
                    .as_ref()
                    .expect("openai route exists")
                    .generate(request)
                    .await
            }
            Route::Anthropic => {
                self.anthropic
                    .as_ref()
                    .expect("anthropic route exists")
                    .generate(request)
                    .await
            }
            Route::Gemini => {
                self.gemini
                    .as_ref()
                    .expect("gemini route exists")
                    .generate(request)
                    .await
            }
        }
    }

    async fn health_check(&self) -> Result<ProviderHealth, ProviderError> {
        let started = Instant::now();
        let mut healthy = true;
        let mut messages = Vec::new();
        for (label, probe) in [
            (
                "openai-compatible",
                self.openai.as_ref().map(|p| p.health_check()),
            ),
            (
                "anthropic",
                self.anthropic.as_ref().map(|p| p.health_check()),
            ),
            ("gemini", self.gemini.as_ref().map(|p| p.health_check())),
        ] {
            let Some(fut) = probe else {
                continue;
            };
            let result = fut.await?;
            if !result.healthy {
                healthy = false;
            }
            if let Some(msg) = result.message {
                messages.push(format!("{label}: {msg}"));
            }
        }
        Ok(ProviderHealth {
            healthy,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message: (!messages.is_empty()).then(|| messages.join(" | ")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_util::{
        ok_reply, serve_all, serve_with_prefix, test_model, test_request,
    };

    #[tokio::test]
    async fn routes_mixed_portfolio_across_all_three_native_providers() {
        let (oai_url, oai_seen) = serve_all(vec![
            ok_reply(
                r#"{"choices":[{"message":{"content":"from-oai"},"finish_reason":"stop"}]}"#,
                false,
            ),
            ok_reply("{\"data\":[]}", false),
        ])
        .await;
        let (ant_url, ant_seen) = serve_all(vec![
            ok_reply(
                r#"{"content":[{"type":"text","text":"from-ant"}],"stop_reason":"end_turn"}"#,
                false,
            ),
            ok_reply("{\"data\":[]}", false),
        ])
        .await;
        let (gem_url, gem_seen) = serve_with_prefix(
            "/v1beta",
            vec![
                ok_reply(
                    r#"{"candidates":[{"content":{"parts":[{"text":"from-gem"}]},"finishReason":"STOP"}]}"#,
                    false,
                ),
                ok_reply("{\"models\":[]}", false),
            ],
        )
        .await;

        let provider = PortfolioProvider::from_models(&[
            test_model(
                "oai",
                "qwen2.5",
                ProviderType::OpenAiCompatible,
                &oai_url,
                false,
            ),
            test_model(
                "ant",
                "claude-sonnet-4-5",
                ProviderType::Anthropic,
                &ant_url,
                false,
            ),
            test_model(
                "gem",
                "gemini-2.5-flash",
                ProviderType::Gemini,
                &gem_url,
                false,
            ),
        ])
        .unwrap();

        let r1 = provider.generate(test_request("qwen2.5")).await.unwrap();
        let r2 = provider
            .generate(test_request("claude-sonnet-4-5"))
            .await
            .unwrap();
        let r3 = provider
            .generate(test_request("gemini-2.5-flash"))
            .await
            .unwrap();
        assert_eq!(r1.content, "from-oai");
        assert_eq!(r2.content, "from-ant");
        assert_eq!(r3.content, "from-gem");

        let health = provider.health_check().await.unwrap();
        assert!(health.healthy, "{:?}", health.message);
        let msg = health.message.unwrap();
        assert!(msg.contains("openai-compatible"));
        assert!(msg.contains("anthropic"));
        assert!(msg.contains("gemini"));

        assert_eq!(oai_seen.await.unwrap().len(), 2);
        assert_eq!(ant_seen.await.unwrap().len(), 2);
        assert_eq!(gem_seen.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn routes_ollama_native_alias_through_openai_compatible_v1() {
        let (url, seen) = serve_with_prefix(
            "",
            vec![ok_reply(
                r#"{"choices":[{"message":{"content":"from-ollama"},"finish_reason":"stop"}]}"#,
                false,
            )],
        )
        .await;
        let provider = PortfolioProvider::from_models(&[test_model(
            "ol",
            "qwen2.5:3b",
            ProviderType::OllamaNative,
            &url,
            false,
        )])
        .unwrap();
        let res = provider.generate(test_request("qwen2.5:3b")).await.unwrap();
        assert_eq!(res.content, "from-ollama");
        let raw = &seen.await.unwrap()[0];
        assert!(
            raw.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
            "{raw}"
        );
    }
}
