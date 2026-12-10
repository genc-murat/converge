//! Native Google Gemini API provider (`provider = "gemini"`).
//!
//! Uses `POST {base_url}/models/{model}:generateContent` and `GET {base_url}/models`
//! with the `x-goog-api-key` header (keeping API credentials out of URLs/snapshots).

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

/// Native provider for Google Gemini REST endpoints (`https://generativelanguage.googleapis.com/v1beta`).
#[derive(Debug)]
pub struct GeminiProvider {
    client: reqwest::Client,
    registry: EndpointRegistry,
    health_timeout: Duration,
}

impl GeminiProvider {
    /// Builds one endpoint per enabled Gemini portfolio `id`; disabled models are skipped.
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
            ProviderType::Gemini,
            "no enabled gemini model in the portfolio",
            "GeminiProvider only accepts provider = \"gemini\"",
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
        let mut headers = Vec::new();
        if let Some(key) = api_key {
            headers.push(("x-goog-api-key", key));
        }
        send_http(&self.client, method, &url, &headers, body, timeout).await
    }
}

fn generate_path(model: &str) -> Result<String, ProviderError> {
    if model.trim().is_empty()
        || model.contains(['?', '#'])
        || model.contains("..")
        || model
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || ch.is_control())
    {
        return Err(ProviderError::InvalidResponse(format!(
            "invalid Gemini model name `{model}`"
        )));
    }
    if model.starts_with("models/") {
        Ok(format!("/{model}:generateContent"))
    } else {
        Ok(format!("/models/{model}:generateContent"))
    }
}

#[async_trait]
impl ModelProvider for GeminiProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        let endpoint = self.registry.resolve(&request)?;

        let mut gen_config = json!({
            "temperature": request.temperature,
            "maxOutputTokens": request.max_output_tokens,
        });
        if endpoint.seed {
            if let Some(seed) = request.seed {
                gen_config["seed"] = json!((seed & 0x7fff_ffff) as i32);
            }
        }
        if endpoint.structured_output {
            if let Some(format) = &request.response_format {
                gen_config["responseMimeType"] = json!("application/json");
                if let Some(schema) = format.pointer("/json_schema/schema") {
                    gen_config["responseJsonSchema"] = schema.clone();
                }
            }
        }

        let mut body = json!({
            "contents": [
                {"role": "user", "parts": [{"text": request.user_prompt}]}
            ],
            "generationConfig": gen_config,
        });
        if !request.system_prompt.trim().is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{"text": request.system_prompt}]
            });
        }

        let started = Instant::now();
        let payload = body.to_string();
        let path = generate_path(&request.model)?;
        let text = self
            .send_request(
                &endpoint.base_url,
                endpoint.api_key.as_deref(),
                Method::POST,
                &path,
                Some(&payload),
                None,
            )
            .await
            .and_then(|reply| accept_status(&reply))?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let (content, finish_reason, input_tokens, output_tokens) = parse_generate_content(&text)?;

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
            &[],
            AuthHeader::XGoogApiKey,
            self.health_timeout,
        )
        .await
    }
}

fn parse_generate_content(
    body: &str,
) -> Result<(String, FinishReason, Option<u64>, Option<u64>), ProviderError> {
    let document: Value = serde_json::from_str(body)
        .map_err(|err| ProviderError::InvalidResponse(format!("not JSON: {err}")))?;
    let candidate = document
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or_else(|| ProviderError::InvalidResponse("no candidates[0]".to_string()))?;
    let parts = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::InvalidResponse("candidates[0].content.parts is missing".to_string())
        })?;
    let mut text = String::new();
    let mut saw_text = false;
    for part in parts {
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(chunk) = part.get("text").and_then(Value::as_str) {
            saw_text = true;
            text.push_str(chunk);
        }
    }
    if !saw_text {
        return Err(ProviderError::InvalidResponse(
            "no text part in Gemini candidate".to_string(),
        ));
    }
    let finish_reason = match candidate.get("finishReason").and_then(Value::as_str) {
        Some("STOP") => FinishReason::Stop,
        Some("MAX_TOKENS") => FinishReason::Length,
        _ => FinishReason::Error,
    };
    let usage = document.get("usageMetadata");
    let tokens = |name: &str| usage.and_then(|u| u.get(name)).and_then(Value::as_u64);
    Ok((
        text,
        finish_reason,
        tokens("promptTokenCount"),
        tokens("candidatesTokenCount"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_util::{ok_reply, serve_with_prefix, test_model, test_request};

    fn model(id: &str, name: &str, endpoint: &str, seed: bool) -> ModelConfig {
        test_model(id, name, ProviderType::Gemini, endpoint, seed)
    }

    const REPLY: &str = r#"{"candidates":[{"content":{"parts":[{"text":"part1 "},{"text":"part2"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":6}}"#;

    #[tokio::test]
    async fn generate_formats_gemini_payload_and_parses_response() {
        let (endpoint, seen) = serve_with_prefix("/v1beta", vec![ok_reply(REPLY, false)]).await;
        let mut cfg = model("gem", "gemini-2.5-flash", &endpoint, true);
        cfg.capabilities.structured_output = true;
        let provider = GeminiProvider::from_models(&[cfg]).unwrap();

        let mut req = test_request("gemini-2.5-flash");
        req.response_format = Some(json!({
            "type": "json_schema",
            "json_schema": { "name": "review", "strict": true, "schema": { "type": "object" } }
        }));
        let response = provider.generate(req).await.unwrap();
        assert_eq!(response.content, "part1 part2");
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.input_tokens, Some(11));
        assert_eq!(response.output_tokens, Some(6));

        let raw = &seen.await.unwrap()[0];
        assert!(
            raw.starts_with("POST /v1beta/models/gemini-2.5-flash:generateContent HTTP/1.1\r\n"),
            "{raw}"
        );
        let body: Value = serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "answer the task"
        );
        assert_eq!(body["generationConfig"]["seed"], 42);
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            body["generationConfig"]["responseJsonSchema"]["type"],
            "object"
        );
    }

    #[tokio::test]
    async fn accepts_prefixed_model_name_and_maps_errors_and_health() {
        let len_reply = r#"{"candidates":[{"content":{"parts":[{"text":"cut"}]},"finishReason":"MAX_TOKENS"}]}"#;
        let (endpoint, seen) = serve_with_prefix(
            "/v1beta",
            vec![
                ok_reply(len_reply, false),
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                ok_reply("{\"models\":[]}", false),
            ],
        )
        .await;
        let provider = GeminiProvider::from_models(&[model(
            "gem",
            "models/gemini-2.5-flash",
            &endpoint,
            false,
        )])
        .unwrap();

        let res = provider
            .generate(test_request("models/gemini-2.5-flash"))
            .await
            .unwrap();
        assert_eq!(res.finish_reason, FinishReason::Length);

        let err = provider
            .generate(test_request("models/gemini-2.5-flash"))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Internal(_)));

        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
        let captured = seen.await.unwrap();
        assert!(
            captured[0].starts_with("POST /v1beta/models/gemini-2.5-flash:generateContent "),
            "{}",
            captured[0]
        );
        assert!(captured[2].starts_with("GET /v1beta/models HTTP/1.1\r\n"));
    }

    #[test]
    fn rejects_non_gemini_models() {
        let oai = test_model(
            "qwen",
            "qwen2.5",
            ProviderType::OpenAiCompatible,
            "http://127.0.0.1:8000/v1",
            false,
        );
        assert!(matches!(
            GeminiProvider::from_models(&[oai]),
            Err(ProviderError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn skips_thought_parts_and_rejects_malformed_model_names() {
        let thinking_reply = r#"{"candidates":[{"content":{"parts":[{"text":"internal chain","thought":true},{"text":"final answer"}]},"finishReason":"STOP"}]}"#;
        let (endpoint, _seen) =
            serve_with_prefix("/v1beta", vec![ok_reply(thinking_reply, false)]).await;
        let provider =
            GeminiProvider::from_models(&[model("gem", "gemini-2.5-flash", &endpoint, false)])
                .unwrap();

        let res = provider
            .generate(test_request("gemini-2.5-flash"))
            .await
            .unwrap();
        assert_eq!(res.content, "final answer");

        let bad =
            GeminiProvider::from_models(&[model("gem", "gemini-2.5?key=x", &endpoint, false)])
                .unwrap();
        let err = bad
            .generate(test_request("gemini-2.5?key=x"))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse(_)), "{err}");
    }
}
