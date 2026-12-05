//! OpenAI-compatible HTTP provider (DESIGN §8.2, `openai-compatible`).
//!
//! One provider instance serves the whole portfolio: a request carries the
//! upstream `model_name` and the provider owns the endpoint that serves it
//! (§8.1: the endpoint is a property of the config, never of the request).
//!
//! The client speaks HTTP/1.1 over `tokio` and stops at plain `http://`: the MVP
//! targets local vLLM / llama.cpp / Ollama endpoints (§8.2) and the binary ships
//! without a TLS stack, so `https://` is refused at construction instead of
//! failing halfway through a run.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use converge_models::{FinishReason, ModelConfig, ProviderError, ProviderHealth, ProviderType};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::endpoint::Endpoint as EndpointUrl;
use crate::provider::{GenerationRequest, GenerationResponse, ModelProvider};

/// §8.3: a reply larger than this is not a model answer; the provider refuses it instead of
/// growing its buffer without bound.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// §8.3: the whole body of one reply, headers excluded.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// §8.3 defaults: `connect_timeout_seconds = 10`, `request_timeout_seconds = 120`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Used when a `429` arrives without `Retry-After` (§8.5); the engine's backoff obeys
/// the value either way.
const DEFAULT_RETRY_AFTER_MS: u64 = 1_000;

/// What the client needs to talk to one endpoint, parsed once at construction:
/// the endpoint is always `http://{authority}{prefix}`.
#[derive(Debug)]
struct Endpoint {
    /// `host:port`, for the connection.
    authority: String,
    /// `/prefix`, for the request line.
    prefix: String,
    api_key: Option<String>,
    /// `ProviderCapabilities.seed`: `seed` is only sent when the model has it (§8.2).
    seed: bool,
}

/// Provider for the OpenAI-compatible wire format (§8.2).
#[derive(Debug)]
pub struct OpenAiCompatibleProvider {
    /// Keyed by upstream `model_name`, the only name a request carries (§8.1).
    endpoints: BTreeMap<String, Endpoint>,
}

impl OpenAiCompatibleProvider {
    /// Builds one endpoint per upstream `model_name`; disabled models are skipped.
    ///
    /// `models` holds the portfolio entries plus, for the bench, the judge model.
    pub fn from_models(models: &[ModelConfig]) -> Result<Self, ProviderError> {
        let mut endpoints: BTreeMap<String, Endpoint> = BTreeMap::new();
        for model in models.iter().filter(|model| model.enabled) {
            if model.provider != ProviderType::OpenAiCompatible {
                return Err(ProviderError::Unsupported(format!(
                    "model '{}': only the openai-compatible wire format is implemented (§8.2)",
                    model.id
                )));
            }
            let url = EndpointUrl::parse(&model.endpoint).map_err(|message| {
                ProviderError::Unsupported(format!("model '{}': {message}", model.id))
            })?;
            if !url.is_http() {
                return Err(ProviderError::Unsupported(format!(
                    "model '{}': endpoint '{}' must be plain http://; this client ships \
                     without a TLS stack (§6.4)",
                    model.id, model.endpoint
                )));
            }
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
            if let Some(previous) = endpoints.get(&model.model_name) {
                if previous.authority != url.authority || previous.prefix != url.prefix {
                    return Err(ProviderError::Unsupported(format!(
                        "model_name '{}' is served by two endpoints (http://{}{} and \
                         http://{}{}); a request carries only the model name (§8.1)",
                        model.model_name,
                        previous.authority,
                        previous.prefix,
                        url.authority,
                        url.prefix
                    )));
                }
            }
            endpoints.insert(
                model.model_name.clone(),
                Endpoint {
                    authority: url.authority.to_string(),
                    prefix: url.prefix.to_string(),
                    api_key,
                    seed: model.capabilities.seed,
                },
            );
        }
        if endpoints.is_empty() {
            return Err(ProviderError::Unsupported(
                "no enabled openai-compatible model in the portfolio".to_string(),
            ));
        }
        Ok(Self { endpoints })
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleProvider {
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationResponse, ProviderError> {
        let endpoint = self.endpoints.get(&request.model).ok_or_else(|| {
            ProviderError::InvalidResponse(format!(
                "request.model '{}' is not a configured model_name; a portfolio id must \
                 never be sent (§8.1)",
                request.model
            ))
        })?;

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

        // One attempt per call: retry, backoff and the `llm_requests` record belong to
        // the engine (§8.3, `converge-core::request`), so an attempt is never doubled.
        let started = Instant::now();
        let payload = body.to_string();
        let text = send_request(endpoint, "POST", "/chat/completions", Some(&payload))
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
        let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut failures = Vec::new();
        let started = Instant::now();
        for endpoint in self.endpoints.values() {
            if !seen.insert((&endpoint.authority, &endpoint.prefix)) {
                continue;
            }
            let base = format!("http://{}{}", endpoint.authority, endpoint.prefix);
            match send_request(endpoint, "GET", "/models", None).await {
                Ok(reply) if (200..300).contains(&reply.status) => {}
                Ok(reply) => failures.push(format!(
                    "{base}: HTTP {} {}",
                    reply.status,
                    snippet(&String::from_utf8_lossy(&reply.body))
                )),
                Err(err) => failures.push(format!("{base}: {err}")),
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

/// One HTTP/1.1 exchange: the status line, the headers the client reacts to and
/// the decoded body.
struct HttpReply {
    status: u16,
    retry_after_ms: Option<u64>,
    body: Vec<u8>,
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

/// `POST`/`GET` against `endpoint`, with `Connection: close` so the body is
/// delimited by the length headers rather than by a kept-alive socket.
async fn send_request(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<HttpReply, ProviderError> {
    let mut request = format!(
        "{method} {}{path} HTTP/1.1\r\nHost: {}\r\n\
         Connection: close\r\nAccept: application/json\r\n",
        endpoint.prefix, endpoint.authority
    );
    if let Some(key) = &endpoint.api_key {
        request.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }

    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(&endpoint.authority))
        .await
        .map_err(|_| ProviderError::Timeout)?
        .map_err(network_error)?;
    timeout(REQUEST_TIMEOUT, async {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(network_error)?;
        stream.flush().await.map_err(network_error)?;
        read_http(&mut stream).await
    })
    .await
    .map_err(|_| ProviderError::Timeout)?
}

async fn read_http(stream: &mut TcpStream) -> Result<HttpReply, ProviderError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut chunk).await.map_err(network_error)?;
        if read == 0 {
            return Err(ProviderError::InvalidResponse(
                "connection closed before the response headers".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(ProviderError::InvalidResponse(format!(
                "response headers exceed {MAX_HEADER_BYTES} bytes"
            )));
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut body = buffer[header_end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| {
            ProviderError::InvalidResponse(format!("bad status line '{status_line}'"))
        })?;

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let retry_after_ms = headers
        .get("retry-after")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| seconds * 1_000);

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        loop {
            if let Some(decoded) = decode_chunked(&body) {
                break decoded;
            }
            let read = stream.read(&mut chunk).await.map_err(network_error)?;
            if read == 0 {
                return Err(ProviderError::InvalidResponse(
                    "truncated chunked response body".to_string(),
                ));
            }
            body.extend_from_slice(&chunk[..read]);
            if body.len() > MAX_BODY_BYTES {
                return Err(ProviderError::InvalidResponse(format!(
                    "response body exceeds {MAX_BODY_BYTES} bytes"
                )));
            }
        }
    } else {
        let length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok());
        if length.is_some_and(|length| length > MAX_BODY_BYTES) {
            return Err(ProviderError::InvalidResponse(format!(
                "response body exceeds {MAX_BODY_BYTES} bytes"
            )));
        }
        loop {
            // Without a length the body ends when the server closes.
            if length.is_some_and(|length| body.len() >= length) {
                break;
            }
            let read = stream.read(&mut chunk).await.map_err(network_error)?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
            if body.len() > MAX_BODY_BYTES {
                return Err(ProviderError::InvalidResponse(format!(
                    "response body exceeds {MAX_BODY_BYTES} bytes"
                )));
            }
        }
        // A server may send more than the declared length; never keep the extra.
        if let Some(length) = length {
            body.truncate(length);
        }
        body
    };

    Ok(HttpReply {
        status,
        retry_after_ms,
        body,
    })
}

/// `None` while the chunked body is still incomplete; the decoded bytes once the
/// zero-length chunk arrived.
fn decode_chunked(mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = find(input, b"\r\n")?;
        let size_line = std::str::from_utf8(&input[..line_end]).ok()?;
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        input = &input[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        if input.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn network_error(err: std::io::Error) -> ProviderError {
    ProviderError::Network(err.to_string())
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
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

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
        }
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
                 Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                body.len()
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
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
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{CHAT}"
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
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string(),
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
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_string(),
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
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n".to_string(),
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
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\n\r\n"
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

    /// TLS endpoints and non-compatible providers are refused at construction.
    #[test]
    fn unsupported_endpoints_are_refused_at_construction() {
        let tls = model("qwen", "Qwen2.5-3B", "https://example.org/v1", false);
        assert!(matches!(
            OpenAiCompatibleProvider::from_models(&[tls]),
            Err(ProviderError::Unsupported(_))
        ));
        let mut ollama = model("phi", "phi4-mini", "http://127.0.0.1:11434", false);
        ollama.provider = ProviderType::OllamaNative;
        assert!(matches!(
            OpenAiCompatibleProvider::from_models(&[ollama]),
            Err(ProviderError::Unsupported(_))
        ));
    }

    #[test]
    fn chunk_decoding_reports_incomplete_bodies() {
        assert_eq!(
            decode_chunked(b"5\r\nhello\r\n0\r\n\r\n"),
            Some(b"hello".to_vec())
        );
        assert_eq!(decode_chunked(b"5\r\nhello\r\n"), None);
    }
}
