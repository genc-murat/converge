//! OpenAI-compatible HTTP/HTTPS provider (DESIGN §8.2, `openai-compatible`).
//!
//! One provider instance serves the whole portfolio: a request carries the
//! upstream `model_name` and the provider owns the endpoint that serves it
//! (§8.1: the endpoint is a property of the config, never of the request).
//!
//! The client uses `reqwest` with `rustls` (no OpenSSL), supporting both `http://`
//! and `https://` endpoints with connection pooling.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use converge_models::{FinishReason, ModelConfig, ProviderError, ProviderHealth, ProviderType};
use reqwest::Method;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use serde_json::{Value, json};

use crate::endpoint::Endpoint as EndpointUrl;
use crate::provider::{GenerationRequest, GenerationResponse, ModelProvider};

/// §8.3: the whole body of one reply, headers excluded.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// §8.3 defaults: `connect_timeout_seconds = 10`, `request_timeout_seconds = 120`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// §8.3: the HTTP client's own time limits.
///
/// `request = None` leaves the whole-exchange bound to the caller: the engine wraps every
/// attempt in its run's resolved `request_timeout_seconds` (`converge-core::request`), and a
/// task or CLI override may raise it above any value fixed at construction. A client-level
/// cap would then silently win. `health_check` always keeps a bound of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    pub connect: Duration,
    pub request: Option<Duration>,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            connect: CONNECT_TIMEOUT,
            request: Some(REQUEST_TIMEOUT),
        }
    }
}
/// Used when a `429` arrives without `Retry-After` (§8.5); the engine's backoff obeys
/// the value either way.
const DEFAULT_RETRY_AFTER_MS: u64 = 1_000;

/// What the client needs to talk to one endpoint, parsed once at construction:
/// the endpoint is `{scheme}://{authority}{prefix}`.
#[derive(Debug)]
struct Endpoint {
    model_name: String,
    base_url: String,
    api_key: Option<String>,
    /// `ProviderCapabilities.seed`: `seed` is only sent when the model has it (§8.2).
    seed: bool,
    /// `ProviderCapabilities.structured_output`: `response_format` is only sent when declared (C3).
    structured_output: bool,
}

/// Provider for the OpenAI-compatible wire format (§8.2).
#[derive(Debug)]
pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    /// Keyed by portfolio `id` so identical upstream `model_name`s on distinct endpoints stay
    /// isolated (D5).
    endpoints: BTreeMap<String, Endpoint>,
    /// Upstream `model_name` -> `Some(id)` when unique, `None` when shared across entries.
    by_model_name: BTreeMap<String, Option<String>>,
    /// Bound on one `health_check` probe, which no engine timeout wraps.
    health_timeout: Duration,
}

impl OpenAiCompatibleProvider {
    /// Builds one endpoint per enabled portfolio `id`; disabled models are skipped.
    ///
    /// `models` holds the portfolio entries plus, for the bench, the judge model.
    pub fn from_models(models: &[ModelConfig]) -> Result<Self, ProviderError> {
        Self::from_models_with_timeouts(models, HttpTimeouts::default())
    }

    /// [`Self::from_models`] with explicit §8.3 client time limits.
    pub fn from_models_with_timeouts(
        models: &[ModelConfig],
        timeouts: HttpTimeouts,
    ) -> Result<Self, ProviderError> {
        let mut builder = reqwest::Client::builder().connect_timeout(timeouts.connect);
        if let Some(request) = timeouts.request {
            builder = builder.timeout(request);
        }
        let client = builder
            .build()
            .map_err(|err| ProviderError::Internal(format!("cannot build HTTP client: {err}")))?;

        let mut endpoints: BTreeMap<String, Endpoint> = BTreeMap::new();
        let mut by_model_name: BTreeMap<String, Option<String>> = BTreeMap::new();
        for model in models.iter().filter(|model| model.enabled) {
            if model.provider != ProviderType::OpenAiCompatible {
                return Err(ProviderError::Unsupported(format!(
                    "model '{}': only the openai-compatible wire format is implemented (§8.2)",
                    model.id
                )));
            }
            if endpoints.contains_key(&model.id) {
                return Err(ProviderError::Unsupported(format!(
                    "duplicate portfolio model id '{}'",
                    model.id
                )));
            }
            let url = EndpointUrl::parse(&model.endpoint).map_err(|message| {
                ProviderError::Unsupported(format!("model '{}': {message}", model.id))
            })?;
            let base_url = url.base_url();
            let api_key = match model.api_key_env.as_deref() {
                Some(name) => Some(std::env::var(name).map_err(|_| {
                    ProviderError::Internal(format!(
                        "model '{}': api_key_env '{name}' is unset",
                        model.id
                    ))
                })?),
                // §7.3: no `api_key_env` means keyless.
                None => None,
            };
            endpoints.insert(
                model.id.clone(),
                Endpoint {
                    model_name: model.model_name.clone(),
                    base_url,
                    api_key,
                    seed: model.capabilities.seed,
                    structured_output: model.capabilities.structured_output,
                },
            );
            by_model_name
                .entry(model.model_name.clone())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| Some(model.id.clone()));
        }
        if endpoints.is_empty() {
            return Err(ProviderError::Unsupported(
                "no enabled openai-compatible model in the portfolio".to_string(),
            ));
        }
        Ok(Self {
            client,
            endpoints,
            by_model_name,
            health_timeout: timeouts.request.unwrap_or(REQUEST_TIMEOUT),
        })
    }

    async fn send_request(
        &self,
        endpoint: &Endpoint,
        method: Method,
        path: &str,
        body: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<HttpReply, ProviderError> {
        let url = format!("{}{path}", endpoint.base_url);
        let mut request = self
            .client
            .request(method, &url)
            .header(ACCEPT, "application/json");
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if let Some(key) = &endpoint.api_key {
            request = request.header(AUTHORIZATION, format!("Bearer {key}"));
        }
        if let Some(body) = body {
            request = request
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_owned());
        }

        let mut response = request.send().await.map_err(map_reqwest_error)?;
        let status = response.status().as_u16();
        let retry_after_ms = retry_after_ms(response.headers());

        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY_BYTES as u64)
        {
            return Err(ProviderError::InvalidResponse(format!(
                "response body exceeds {MAX_BODY_BYTES} bytes"
            )));
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                return Err(ProviderError::InvalidResponse(format!(
                    "response body exceeds {MAX_BODY_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }

        Ok(HttpReply {
            status,
            retry_after_ms,
            body: bytes,
        })
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        let endpoint = match request.endpoint_id.as_deref() {
            Some(id) => match self.endpoints.get(id) {
                Some(ep) if ep.model_name == request.model => ep,
                _ => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "endpoint_id '{id}' does not match configured upstream model '{}' (§8.1)",
                        request.model
                    )));
                }
            },
            None => match self.by_model_name.get(&request.model) {
                Some(Some(id)) => &self.endpoints[id],
                Some(None) => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "multiple endpoints serve model '{}'; endpoint_id is required (D5)",
                        request.model
                    )));
                }
                None => {
                    return Err(ProviderError::InvalidResponse(format!(
                        "request.model '{}' is not a configured model_name; a portfolio id must \
                         never be sent (§8.1)",
                        request.model
                    )));
                }
            },
        };

        let mut body = json!({
            "model": request.model,
            "messages": [
                {"role": "system", "content": request.system_prompt},
                {"role": "user", "content": request.user_prompt},
            ],
            "temperature": request.temperature,
            // §8.2: `max_output_tokens` → `max_tokens`.
            "max_tokens": request.max_output_tokens,
        });
        if endpoint.seed {
            if let Some(seed) = request.seed {
                body["seed"] = json!(seed);
            }
        }
        if endpoint.structured_output {
            if let Some(format) = request.response_format {
                body["response_format"] = format;
            }
        }

        // One attempt per call: retry, backoff and the `llm_requests` record belong to
        // the engine (§8.3, `converge-core::request`), so an attempt is never doubled.
        let started = Instant::now();
        let payload = body.to_string();
        let text = self
            .send_request(
                endpoint,
                Method::POST,
                "/chat/completions",
                Some(&payload),
                None,
            )
            .await
            .and_then(|reply| accept_status(&reply))?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let (content, finish_reason, input_tokens, output_tokens) = parse_chat(&text)?;

        Ok(GenerationResponse {
            content,
            finish_reason,
            input_tokens,
            output_tokens,
            latency_ms,
        })
    }

    async fn health_check(&self) -> Result<ProviderHealth, ProviderError> {
        // One `GET /models` per distinct endpoint; the message names the failures.
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut failures = Vec::new();
        let started = Instant::now();
        for endpoint in self.endpoints.values() {
            if !seen.insert(endpoint.base_url.as_str()) {
                continue;
            }
            match self
                .send_request(
                    endpoint,
                    Method::GET,
                    "/models",
                    None,
                    Some(self.health_timeout),
                )
                .await
            {
                Ok(reply) if (200..300).contains(&reply.status) => {}
                Ok(reply) => failures.push(format!(
                    "{}: HTTP {} {}",
                    endpoint.base_url,
                    reply.status,
                    snippet(&String::from_utf8_lossy(&reply.body))
                )),
                Err(err) => failures.push(format!("{}: {err}", endpoint.base_url)),
            }
        }
        Ok(ProviderHealth {
            healthy: failures.is_empty(),
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message: Some(if failures.is_empty() {
                format!("{} endpoint(s) answered", seen.len())
            } else {
                failures.join("; ")
            }),
        })
    }
}

/// One HTTP exchange: the status code, the headers the client reacts to and
/// the decoded body.
struct HttpReply {
    status: u16,
    retry_after_ms: Option<u64>,
    body: Vec<u8>,
}

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds * 1_000)
}

fn map_reqwest_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Network(err.to_string())
    }
}

/// §8.5: the status decides the error before any body parsing.
fn accept_status(reply: &HttpReply) -> Result<String, ProviderError> {
    let text = String::from_utf8_lossy(&reply.body).to_string();
    match reply.status {
        200..=299 => Ok(text),
        401 | 403 => Err(ProviderError::Unauthorized),
        429 => Err(ProviderError::RateLimited {
            retry_after_ms: reply.retry_after_ms.unwrap_or(DEFAULT_RETRY_AFTER_MS),
        }),
        500..=599 => Err(ProviderError::Internal(snippet(&text))),
        status => Err(ProviderError::InvalidResponse(format!(
            "HTTP {status}: {}",
            snippet(&text)
        ))),
    }
}

/// First 200 characters of a body, on one line, for an error message.
fn snippet(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// `choices[0].message.content`, the stop reason and the usage counters (§8.2).
fn parse_chat(
    body: &str,
) -> Result<(String, FinishReason, Option<u64>, Option<u64>), ProviderError> {
    let document: Value = serde_json::from_str(body)
        .map_err(|err| ProviderError::InvalidResponse(format!("not JSON: {err}")))?;
    let choice = document
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| ProviderError::InvalidResponse("no choices[0]".to_string()))?;
    let content = choice
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProviderError::InvalidResponse("choices[0].message.content is missing".to_string())
        })?
        .to_string();
    let finish_reason = match choice.get("finish_reason").and_then(Value::as_str) {
        Some("stop") => FinishReason::Stop,
        Some("length") => FinishReason::Length,
        _ => FinishReason::Error,
    };
    let usage = document.get("usage");
    let tokens = |name: &str| {
        usage
            .and_then(|usage| usage.get(name))
            .and_then(Value::as_u64)
    };
    Ok((
        content,
        finish_reason,
        tokens("prompt_tokens"),
        tokens("completion_tokens"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::ProviderCapabilities;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    fn model(id: &str, name: &str, endpoint: &str, seed: bool) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            name: String::new(),
            provider: ProviderType::OpenAiCompatible,
            endpoint: endpoint.to_string(),
            model_name: name.to_string(),
            family: "qwen".to_string(),
            context_window: 32768,
            enabled: true,
            capabilities: ProviderCapabilities {
                seed,
                ..ProviderCapabilities::default()
            },
            max_concurrency: 2,
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            api_key_env: None,
        }
    }

    fn request(model: &str) -> GenerationRequest {
        GenerationRequest {
            model: model.to_string(),
            system_prompt: "answer the task".to_string(),
            user_prompt: "Summarize the text".to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            seed: Some(42),
            response_format: None,
            endpoint_id: None,
        }
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Serves one scripted response per connection, in order, and reports the
    /// requests that arrived — a retry shows up as a second one. It stops after
    /// a short silence so a test that expects no retry still gets its list.
    async fn serve_all(responses: Vec<String>) -> (String, oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for response in responses {
                let Ok(Ok((mut stream, _))) =
                    timeout(Duration::from_millis(300), listener.accept()).await
                else {
                    break;
                };
                seen.push(read_request(&mut stream).await);
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            let _ = sender.send(seen);
        });
        (format!("http://{address}/v1"), receiver)
    }

    /// One complete request as it arrived: headers and body.
    async fn read_request(stream: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = find(&buffer, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                let length = head
                    .split("\r\n")
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= position + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buffer).to_string()
    }

    fn reply(body: &str, chunked: bool) -> String {
        if chunked {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                body.len()
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    }

    const CHAT: &str = r#"{"choices":[{"message":{"content":"hello"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":7,"completion_tokens":2}}"#;

    /// The request carries the `model_name`, never the portfolio `id` (§8.1).
    #[tokio::test]
    async fn generate_posts_the_model_name_and_parses_the_reply() {
        let (endpoint, seen) = serve_all(vec![reply(CHAT, false)]).await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, true)])
                .unwrap();

        let response = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        assert_eq!(response.content, "hello");
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.input_tokens, Some(7));
        assert_eq!(response.output_tokens, Some(2));

        let seen = &seen.await.unwrap()[0];
        assert!(
            seen.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
            "{seen}"
        );
        assert!(seen.contains("\"model\":\"Qwen2.5-3B\""), "{seen}");
        assert!(seen.contains("\"max_tokens\":4096"), "{seen}");
        assert!(seen.contains("\"seed\":42"), "{seen}");
        assert!(!seen.contains("\"qwen\""), "the portfolio id is never sent");
        assert!(
            serde_json::from_str::<serde_json::Value>(
                seen.split("\r\n\r\n").nth(1).unwrap().trim()
            )
            .is_ok()
        );
    }

    /// §8.2: `seed` is only sent when the model declares the capability.
    #[tokio::test]
    async fn seed_is_sent_only_when_the_model_declares_it() {
        for (seed, expected) in [(true, true), (false, false)] {
            let (endpoint, seen) = serve_all(vec![reply(CHAT, false)]).await;
            let provider = OpenAiCompatibleProvider::from_models(&[model(
                "qwen",
                "Qwen2.5-3B",
                &endpoint,
                seed,
            )])
            .unwrap();
            provider.generate(request("Qwen2.5-3B")).await.unwrap();
            let seen = &seen.await.unwrap()[0];
            assert_eq!(seen.contains("\"seed\":42"), expected, "{seen}");
        }
    }

    /// A chunked reply is decoded like a length-delimited one.
    #[tokio::test]
    async fn chunked_replies_are_decoded() {
        let (endpoint, _seen) = serve_all(vec![reply(CHAT, true)]).await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();
        let response = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        assert_eq!(response.content, "hello");
    }

    /// Neither `Content-Length` nor chunking: the body ends when the server
    /// closes the connection, and it is parsed as usual.
    #[tokio::test]
    async fn a_reply_without_a_length_ends_at_connection_close() {
        let (endpoint, seen) = serve_all(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{CHAT}"
        )])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let response = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        assert_eq!(response.content, "hello");
        assert_eq!(seen.await.unwrap().len(), 1, "no retry on a good reply");
    }

    /// §8.5: an unauthorized endpoint is `Unauthorized`, not a parse error.
    #[tokio::test]
    async fn unauthorized_status_maps_to_unauthorized() {
        let (endpoint, _seen) = serve_all(vec![
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();
        let err = provider.generate(request("Qwen2.5-3B")).await.unwrap_err();
        assert!(matches!(err, ProviderError::Unauthorized), "{err}");
    }

    /// §8.3: one call is one request. A 5xx comes back as a retryable `Internal` and
    /// the engine decides whether another attempt follows.
    #[tokio::test]
    async fn a_5xx_is_reported_without_a_second_request() {
        let (endpoint, seen) = serve_all(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
            reply(CHAT, false),
        ])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let err = provider.generate(request("Qwen2.5-3B")).await.unwrap_err();
        assert!(matches!(err, ProviderError::Internal(_)), "{err}");
        assert!(err.is_retryable(), "5xx is worth another attempt (§8.3)");
        assert_eq!(seen.await.unwrap().len(), 1, "the client sends once");
    }

    /// §8.3: a 4xx is a client error, reported as-is.
    #[tokio::test]
    async fn a_4xx_is_not_retried() {
        let (endpoint, seen) = serve_all(vec![
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
            reply(CHAT, false),
        ])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let err = provider.generate(request("Qwen2.5-3B")).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse(_)), "{err}");
        assert_eq!(seen.await.unwrap().len(), 1, "one attempt per call");
    }

    /// §8.5: a `429` carries its own wait, which the engine's backoff obeys instead of
    /// the exponential pause.
    #[tokio::test]
    async fn a_429_reports_its_retry_after() {
        let (endpoint, _seen) = serve_all(vec![
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let err = provider.generate(request("Qwen2.5-3B")).await.unwrap_err();
        assert!(
            matches!(
                err,
                ProviderError::RateLimited {
                    retry_after_ms: 7_000
                }
            ),
            "{err}"
        );
    }

    /// Health is one `GET /models` per distinct endpoint.
    #[tokio::test]
    async fn health_check_probes_the_endpoint() {
        let (endpoint, seen) = serve_all(vec![reply("{\"data\":[]}", false)]).await;
        let provider = OpenAiCompatibleProvider::from_models(&[
            model("qwen", "Qwen2.5-3B", &endpoint, false),
            model("llama", "Llama-3.1-8B", &endpoint, false),
        ])
        .unwrap();
        let health = provider.health_check().await.unwrap();
        assert!(health.healthy, "{:?}", health.message);
        assert!(seen.await.unwrap()[0].starts_with("GET /v1/models HTTP/1.1\r\n"));
    }

    /// The `id` is a portfolio key, not a wire name (§8.1).
    #[tokio::test]
    async fn a_portfolio_id_is_rejected_before_any_request() {
        let provider = OpenAiCompatibleProvider::from_models(&[model(
            "qwen",
            "Qwen2.5-3B",
            "http://127.0.0.1:1/v1",
            false,
        )])
        .unwrap();
        let err = provider.generate(request("qwen")).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse(_)), "{err}");
    }

    /// §8.3: explicit time limits reach the client; with no request cap the health probe
    /// still keeps the default bound.
    #[test]
    fn explicit_timeouts_are_applied_at_construction() {
        let qwen = model("qwen", "Qwen2.5-3B", "https://example.org/v1", false);
        let uncapped = OpenAiCompatibleProvider::from_models_with_timeouts(
            std::slice::from_ref(&qwen),
            HttpTimeouts {
                connect: Duration::from_secs(3),
                request: None,
            },
        )
        .unwrap();
        assert_eq!(uncapped.health_timeout, REQUEST_TIMEOUT);

        let capped = OpenAiCompatibleProvider::from_models_with_timeouts(
            &[qwen],
            HttpTimeouts {
                connect: Duration::from_secs(3),
                request: Some(Duration::from_secs(600)),
            },
        )
        .unwrap();
        assert_eq!(capped.health_timeout, Duration::from_secs(600));
    }

    /// `https://` is accepted (TLS via rustls); unsupported schemes and non-compatible
    /// providers are refused at construction.
    #[test]
    fn unsupported_endpoints_are_refused_at_construction() {
        let tls = model("qwen", "Qwen2.5-3B", "https://example.org/v1", false);
        assert!(OpenAiCompatibleProvider::from_models(&[tls]).is_ok());

        let ftp = model("qwen", "Qwen2.5-3B", "ftp://example.org/v1", false);
        assert!(matches!(
            OpenAiCompatibleProvider::from_models(&[ftp]),
            Err(ProviderError::Unsupported(_))
        ));

        let mut ollama = model("phi", "phi4-mini", "http://127.0.0.1:11434", false);
        ollama.provider = ProviderType::OllamaNative;
        assert!(matches!(
            OpenAiCompatibleProvider::from_models(&[ollama]),
            Err(ProviderError::Unsupported(_))
        ));
    }

    /// `reqwest` pools keep-alive connections: two sequential calls reuse one TCP stream.
    #[tokio::test]
    async fn connection_pooling_reuses_a_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let keep_alive = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{CHAT}",
                CHAT.len()
            );
            for _ in 0..2 {
                let _ = read_request(&mut stream).await;
                stream.write_all(keep_alive.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            }
            let _ = sender.send(true);
        });

        let endpoint = format!("http://{address}/v1");
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let first = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        let second = provider.generate(request("Qwen2.5-3B")).await.unwrap();
        assert_eq!(first.content, "hello");
        assert_eq!(second.content, "hello");
        assert!(receiver.await.unwrap());
    }

    /// §8.3: replies exceeding `MAX_BODY_BYTES` are rejected cleanly.
    #[tokio::test]
    async fn response_over_max_body_bytes_is_rejected() {
        let oversized = MAX_BODY_BYTES + 1;
        let (endpoint, _seen) = serve_all(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: {oversized}\r\nConnection: close\r\n\r\n"
        )])
        .await;
        let provider =
            OpenAiCompatibleProvider::from_models(&[model("qwen", "Qwen2.5-3B", &endpoint, false)])
                .unwrap();

        let err = provider.generate(request("Qwen2.5-3B")).await.unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse(_)), "{err}");
    }

    /// C3: `response_format` is sent if and only if the model declares `structured_output`.
    #[tokio::test]
    async fn response_format_is_sent_only_when_structured_output_is_declared() {
        let (endpoint, seen) = serve_all(vec![reply(CHAT, false), reply(CHAT, false)]).await;
        let mut with_structured = model("qwen", "Qwen2.5-3B", &endpoint, false);
        with_structured.capabilities.structured_output = true;
        let without_structured = model("gemma", "Gemma-3-4B", &endpoint, false);

        let provider =
            OpenAiCompatibleProvider::from_models(&[with_structured, without_structured]).unwrap();

        let schema = json!({
            "type": "json_schema",
            "json_schema": { "name": "review", "strict": true, "schema": { "type": "object" } }
        });
        let mut req_yes = request("Qwen2.5-3B");
        req_yes.response_format = Some(schema.clone());
        let mut req_no = request("Gemma-3-4B");
        req_no.response_format = Some(schema);

        provider.generate(req_yes).await.unwrap();
        provider.generate(req_no).await.unwrap();

        let captured = seen.await.unwrap();
        assert_eq!(captured.len(), 2);
        assert!(
            captured[0].contains("\"response_format\""),
            "structured_output=true must include response_format: {}",
            captured[0]
        );
        assert!(
            !captured[1].contains("\"response_format\""),
            "structured_output=false must omit response_format: {}",
            captured[1]
        );
    }

    /// D5: the same upstream `model_name` can be served on two distinct endpoints via `model_id`.
    #[tokio::test]
    async fn same_upstream_model_can_be_served_on_two_endpoints_via_model_id() {
        let (endpoint_a, seen_a) = serve_all(vec![reply(CHAT, false)]).await;
        let (endpoint_b, seen_b) = serve_all(vec![reply(CHAT, false)]).await;

        let provider = OpenAiCompatibleProvider::from_models(&[
            model("node-a", "Qwen2.5-3B", &endpoint_a, false),
            model("node-b", "Qwen2.5-3B", &endpoint_b, false),
        ])
        .unwrap();

        let mut req_a = request("Qwen2.5-3B");
        req_a.endpoint_id = Some("node-a".to_string());
        let mut req_b = request("Qwen2.5-3B");
        req_b.endpoint_id = Some("node-b".to_string());

        provider.generate(req_a).await.unwrap();
        provider.generate(req_b).await.unwrap();

        let captured_a = seen_a.await.unwrap();
        let captured_b = seen_b.await.unwrap();
        assert_eq!(captured_a.len(), 1);
        assert_eq!(captured_b.len(), 1);
        assert!(captured_a[0].contains("\"model\":\"Qwen2.5-3B\""));
        assert!(!captured_a[0].contains("endpoint_id"));
        assert!(captured_b[0].contains("\"model\":\"Qwen2.5-3B\""));
        assert!(!captured_b[0].contains("endpoint_id"));
    }
}
