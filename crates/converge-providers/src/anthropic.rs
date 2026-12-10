//! Native Anthropic Messages API provider (`provider = "anthropic"`).
//!
//! Uses `POST {base_url}/messages` and `GET {base_url}/models` with the
//! `anthropic-version: 2023-06-01` header and `x-api-key` authentication.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use converge_models::{FinishReason, ModelConfig, ProviderError, ProviderHealth, ProviderType};
use reqwest::Method;
use serde_json::{Value, json};

use crate::http::{
    AuthHeader, EndpointRegistry, HttpTimeouts, REQUEST_TIMEOUT, accept_status, build_client,
    probe_endpoints, send_http,
};
use crate::provider::{GenerationRequest, GenerationResponse, ModelProvider};

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Native provider for Anthropic Messages API endpoints (`https://api.anthropic.com/v1`).
#[derive(Debug)]
pub struct AnthropicProvider {
    client: reqwest::Client,
    registry: EndpointRegistry,
    health_timeout: Duration,
}

impl AnthropicProvider {
    /// Builds one endpoint per enabled Anthropic portfolio `id`; disabled models are skipped.
    pub fn from_models(models: &[ModelConfig]) -> Result<Self, ProviderError> {
        Self::from_models_with_timeouts(models, HttpTimeouts::default())
    }

    /// [`Self::from_models`] with explicit §8.3 client time limits.
    pub fn from_models_with_timeouts(
        models: &[ModelConfig],
        timeouts: HttpTimeouts,
    ) -> Result<Self, ProviderError> {
        let client = build_client(timeouts)?;
        let registry = EndpointRegistry::from_models(
            models,
            ProviderType::Anthropic,
            "no enabled anthropic model in the portfolio",
            "AnthropicProvider only accepts provider = \"anthropic\"",
        )?;
        Ok(Self {
            client,
            registry,
            health_timeout: timeouts.request.unwrap_or(REQUEST_TIMEOUT),
        })
    }

    async fn send_request(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        method: Method,
        path: &str,
        body: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<crate::http::HttpReply, ProviderError> {
        let url = format!("{base_url}{path}");
        let mut headers = vec![("anthropic-version", ANTHROPIC_VERSION)];
        if let Some(key) = api_key {
            headers.push(("x-api-key", key));
        }
        send_http(&self.client, method, &url, &headers, body, timeout).await
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        let endpoint = self.registry.resolve(&request)?;

        let mut body = json!({
            "model": request.model,
            "max_tokens": request.max_output_tokens,
            "temperature": request.temperature.clamp(0.0, 1.0),
            "messages": [
                {"role": "user", "content": request.user_prompt},
            ],
        });
        if !request.system_prompt.trim().is_empty() {
            body["system"] = json!(request.system_prompt);
        }
        if endpoint.structured_output {
            if let Some(schema) = request
                .response_format
                .as_ref()
                .and_then(|fmt| fmt.pointer("/json_schema/schema"))
            {
                body["output_config"] = json!({
                    "format": {
                        "type": "json_schema",
                        "schema": sanitize_anthropic_schema(schema),
                    }
                });
            }
        }

        let started = Instant::now();
        let payload = body.to_string();
        let text = self
            .send_request(
                &endpoint.base_url,
                endpoint.api_key.as_deref(),
                Method::POST,
                "/messages",
                Some(&payload),
                None,
            )
            .await
            .and_then(|reply| accept_status(&reply))?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let (content, finish_reason, input_tokens, output_tokens) = parse_messages(&text)?;

        Ok(GenerationResponse {
            content,
            finish_reason,
            input_tokens,
            output_tokens,
            latency_ms,
        })
    }

    async fn health_check(&self) -> Result<ProviderHealth, ProviderError> {
        probe_endpoints(
            &self.client,
            &self.registry,
            &[("anthropic-version", ANTHROPIC_VERSION)],
            AuthHeader::XApiKey,
            self.health_timeout,
        )
        .await
    }
}

/// Strips JSON Schema validation keywords unsupported by Anthropic's native structured output API
/// (numeric bounds and string/array length limits are still enforced locally by `review::read`).
fn sanitize_anthropic_schema(value: &Value) -> Value {
    const UNSUPPORTED: [&str; 9] = [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
    ];
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if UNSUPPORTED.contains(&k.as_str()) {
                    continue;
                }
                out.insert(k.clone(), sanitize_anthropic_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_anthropic_schema).collect()),
        other => other.clone(),
    }
}

fn parse_messages(
    body: &str,
) -> Result<(String, FinishReason, Option<u64>, Option<u64>), ProviderError> {
    let document: Value = serde_json::from_str(body)
        .map_err(|err| ProviderError::InvalidResponse(format!("not JSON: {err}")))?;
    let blocks = document
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::InvalidResponse("content array is missing".to_string()))?;
    let mut text = String::new();
    let mut saw_text = false;
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                saw_text = true;
                text.push_str(chunk);
            }
        }
    }
    if !saw_text {
        return Err(ProviderError::InvalidResponse(
            "no text block in Anthropic content".to_string(),
        ));
    }
    let finish_reason = match document.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") | Some("stop_sequence") => FinishReason::Stop,
        Some("max_tokens") => FinishReason::Length,
        _ => FinishReason::Error,
    };
    let usage = document.get("usage");
    let tokens = |name: &str| usage.and_then(|u| u.get(name)).and_then(Value::as_u64);
    Ok((
        text,
        finish_reason,
        tokens("input_tokens"),
        tokens("output_tokens"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_util::{ok_reply, serve_all, test_model, test_request};

    fn model(id: &str, name: &str, endpoint: &str) -> ModelConfig {
        test_model(id, name, ProviderType::Anthropic, endpoint, false)
    }

    const REPLY: &str = r#"{"content":[{"type":"thinking","thinking":"..."},{"type":"text","text":"hello "},{"type":"text","text":"world"}],"stop_reason":"end_turn","usage":{"input_tokens":15,"output_tokens":4}}"#;

    #[tokio::test]
    async fn generate_formats_anthropic_payload_and_parses_blocks() {
        let (endpoint, seen) = serve_all(vec![ok_reply(REPLY, false)]).await;
        let mut cfg = model("claude", "claude-sonnet-4-5", &endpoint);
        cfg.capabilities.structured_output = true;
        let provider = AnthropicProvider::from_models(&[cfg]).unwrap();

        let mut req = test_request("claude-sonnet-4-5");
        req.response_format = Some(json!({
            "type": "json_schema",
            "json_schema": { "name": "review", "strict": true, "schema": { "type": "object" } }
        }));
        let response = provider.generate(req).await.unwrap();
        assert_eq!(response.content, "hello world");
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.input_tokens, Some(15));
        assert_eq!(response.output_tokens, Some(4));

        let raw = &seen.await.unwrap()[0];
        assert!(raw.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{raw}");
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("anthropic-version: 2023-06-01"), "{raw}");
        let body: Value = serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["system"], "answer the task");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    }

    #[tokio::test]
    async fn maps_finish_reasons_and_errors_and_health() {
        let max_len = r#"{"content":[{"type":"text","text":"cut"}],"stop_reason":"max_tokens","usage":{"input_tokens":5,"output_tokens":9}}"#;
        let (endpoint, seen) = serve_all(vec![
            ok_reply(max_len, false),
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            ok_reply("{\"data\":[]}", false),
        ])
        .await;
        let provider =
            AnthropicProvider::from_models(&[model("claude", "claude-sonnet-4-5", &endpoint)])
                .unwrap();

        let len_res = provider
            .generate(test_request("claude-sonnet-4-5"))
            .await
            .unwrap();
        assert_eq!(len_res.finish_reason, FinishReason::Length);

        let err_401 = provider
            .generate(test_request("claude-sonnet-4-5"))
            .await
            .unwrap_err();
        assert!(matches!(err_401, ProviderError::Unauthorized));

        let err_429 = provider
            .generate(test_request("claude-sonnet-4-5"))
            .await
            .unwrap_err();
        assert!(matches!(
            err_429,
            ProviderError::RateLimited {
                retry_after_ms: 3_000
            }
        ));

        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
        let captured = seen.await.unwrap();
        assert!(captured[3].starts_with("GET /v1/models HTTP/1.1\r\n"));
    }

    #[test]
    fn rejects_non_anthropic_models() {
        let oai = test_model(
            "qwen",
            "qwen2.5",
            ProviderType::OpenAiCompatible,
            "http://127.0.0.1:8000/v1",
            false,
        );
        assert!(matches!(
            AnthropicProvider::from_models(&[oai]),
            Err(ProviderError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn clamps_temperature_and_strips_unsupported_schema_keywords() {
        let reply = r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#;
        let (endpoint, seen) = serve_all(vec![ok_reply(reply, false)]).await;
        let mut cfg = model("claude", "claude-sonnet-4-5", &endpoint);
        cfg.capabilities.structured_output = true;
        let provider = AnthropicProvider::from_models(&[cfg]).unwrap();

        let mut req = test_request("claude-sonnet-4-5");
        req.temperature = 1.8;
        req.response_format = Some(json!({
            "type": "json_schema",
            "json_schema": {
                "name": "review",
                "strict": true,
                "schema": {
                    "type": "object",
                    "required": ["score"],
                    "properties": {
                        "score": { "type": "integer", "minimum": 0, "maximum": 10 }
                    }
                }
            }
        }));
        provider.generate(req).await.unwrap();

        let raw = &seen.await.unwrap()[0];
        let body: Value = serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["temperature"], 1.0);
        let schema_str = body["output_config"]["format"]["schema"].to_string();
        assert!(!schema_str.contains("minimum"), "{schema_str}");
        assert!(!schema_str.contains("maximum"), "{schema_str}");
    }
}
