//! Shared HTTP client primitives, error mapping, and §8.1/D5 endpoint registry for
//! `converge-providers`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};

use converge_models::{ModelConfig, ProviderError, ProviderHealth, ProviderType};
use reqwest::Method;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use reqwest::redirect::Policy as RedirectPolicy;

use crate::endpoint::Endpoint as EndpointUrl;
use crate::provider::GenerationRequest;

/// §8.3: the whole body of one reply, headers excluded.
pub(crate) const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// §8.3 defaults: `connect_timeout_seconds = 10`, `request_timeout_seconds = 120`.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Used when a `429` arrives without `Retry-After` (§8.5); the engine's backoff obeys
/// the value either way.
const DEFAULT_RETRY_AFTER_MS: u64 = 1_000;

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

/// What a provider client needs to talk to one endpoint, parsed once at construction:
/// `{scheme}://{authority}{prefix}`.
pub(crate) struct EndpointEntry {
    pub(crate) model_name: String,
    pub(crate) base_url: String,
    pub(crate) api_key: Option<String>,
    /// `ProviderCapabilities.seed`: `seed` is only sent when the model declares it (§8.2).
    pub(crate) seed: bool,
    /// `ProviderCapabilities.structured_output`: structured schema is only sent when declared (C3).
    pub(crate) structured_output: bool,
}

impl fmt::Debug for EndpointEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointEntry")
            .field("model_name", &self.model_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("seed", &self.seed)
            .field("structured_output", &self.structured_output)
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AuthHeader {
    Bearer,
    XApiKey,
    XGoogApiKey,
}

/// D5 / §8.1 endpoint lookup table keyed by portfolio `id` with `model_name` fallback.
#[derive(Debug)]
pub(crate) struct EndpointRegistry {
    endpoints: BTreeMap<String, EndpointEntry>,
    by_model_name: BTreeMap<String, Option<String>>,
}

impl EndpointRegistry {
    pub(crate) fn from_models(
        models: &[ModelConfig],
        expected_provider: ProviderType,
        empty_message: &str,
        mismatch_message: &str,
    ) -> Result<Self, ProviderError> {
        let mut endpoints: BTreeMap<String, EndpointEntry> = BTreeMap::new();
        let mut by_model_name: BTreeMap<String, Option<String>> = BTreeMap::new();
        for model in models.iter().filter(|model| model.enabled) {
            if model.provider != expected_provider {
                return Err(ProviderError::Unsupported(format!(
                    "model '{}': {mismatch_message}",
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
            let api_key = match model.api_key_env.as_deref() {
                Some(name) => {
                    let value = std::env::var(name).map_err(|_| {
                        ProviderError::Internal(format!(
                            "model '{}': api_key_env '{name}' is unset",
                            model.id
                        ))
                    })?;
                    if value.trim().is_empty() || value.contains(['\r', '\n']) {
                        return Err(ProviderError::Internal(format!(
                            "model '{}': api_key_env '{name}' is empty or contains invalid header characters",
                            model.id
                        )));
                    }
                    Some(value)
                }
                // §7.3: no `api_key_env` means keyless.
                None => None,
            };
            endpoints.insert(
                model.id.clone(),
                EndpointEntry {
                    model_name: model.model_name.clone(),
                    base_url: url.base_url(),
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
            return Err(ProviderError::Unsupported(empty_message.to_string()));
        }
        Ok(Self {
            endpoints,
            by_model_name,
        })
    }

    pub(crate) fn resolve(
        &self,
        request: &GenerationRequest,
    ) -> Result<&EndpointEntry, ProviderError> {
        match request.endpoint_id.as_deref() {
            Some(id) => match self.endpoints.get(id) {
                Some(ep) if ep.model_name == request.model => Ok(ep),
                _ => Err(ProviderError::InvalidResponse(format!(
                    "endpoint_id '{id}' does not match configured upstream model '{}' (§8.1)",
                    request.model
                ))),
            },
            None => match self.by_model_name.get(&request.model) {
                Some(Some(id)) => Ok(&self.endpoints[id]),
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

    pub(crate) fn values(&self) -> impl Iterator<Item = &EndpointEntry> {
        self.endpoints.values()
    }
}

/// One HTTP exchange: the status code, the headers the client reacts to, and the decoded body.
pub(crate) struct HttpReply {
    pub(crate) status: u16,
    pub(crate) retry_after_ms: Option<u64>,
    pub(crate) body: Vec<u8>,
}

pub(crate) fn build_client(timeouts: HttpTimeouts) -> Result<reqwest::Client, ProviderError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        // Never follow HTTP redirects: prevents cross-origin leaks of custom API key
        // headers (`x-api-key`, `x-goog-api-key`) and private-endpoint SSRF bypasses.
        .redirect(RedirectPolicy::none());
    if let Some(request) = timeouts.request {
        builder = builder.timeout(request);
    }
    builder
        .build()
        .map_err(|err| ProviderError::Internal(format!("cannot build HTTP client: {err}")))
}

pub(crate) async fn probe_endpoints(
    client: &reqwest::Client,
    registry: &EndpointRegistry,
    extra_headers: &[(&str, &str)],
    auth: AuthHeader,
    health_timeout: Duration,
) -> Result<ProviderHealth, ProviderError> {
    let mut seen: BTreeSet<(&str, Option<&str>)> = BTreeSet::new();
    let mut failures = Vec::new();
    let started = Instant::now();
    for endpoint in registry.values() {
        let key_ref = endpoint.api_key.as_deref();
        if !seen.insert((endpoint.base_url.as_str(), key_ref)) {
            continue;
        }
        let url = format!("{}/models", endpoint.base_url);
        let bearer = match (auth, key_ref) {
            (AuthHeader::Bearer, Some(key)) => Some(format!("Bearer {key}")),
            _ => None,
        };
        let mut headers = extra_headers.to_vec();
        match (auth, key_ref) {
            (AuthHeader::Bearer, _) => {
                if let Some(value) = bearer.as_deref() {
                    headers.push(("Authorization", value));
                }
            }
            (AuthHeader::XApiKey, Some(key)) => headers.push(("x-api-key", key)),
            (AuthHeader::XGoogApiKey, Some(key)) => headers.push(("x-goog-api-key", key)),
            (_, None) => {}
        }
        match send_http(
            client,
            Method::GET,
            &url,
            &headers,
            None,
            Some(health_timeout),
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

pub(crate) async fn send_http(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout: Option<Duration>,
) -> Result<HttpReply, ProviderError> {
    let mut request = client
        .request(method, url)
        .header(ACCEPT, "application/json");
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    for &(name, value) in headers {
        request = request.header(name, value);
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

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1_000))
}

fn map_reqwest_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Network(err.to_string())
    }
}

/// §8.5: the status decides the error before any body parsing.
pub(crate) fn accept_status(reply: &HttpReply) -> Result<String, ProviderError> {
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
pub(crate) fn snippet(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::time::Duration;

    use converge_models::{ModelConfig, ProviderCapabilities, ProviderType};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use crate::provider::GenerationRequest;

    pub(crate) fn test_model(
        id: &str,
        name: &str,
        provider: ProviderType,
        endpoint: &str,
        seed: bool,
    ) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            name: String::new(),
            provider,
            endpoint: endpoint.to_string(),
            model_name: name.to_string(),
            family: id.to_string(),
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

    pub(crate) fn test_request(model: &str) -> GenerationRequest {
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

    pub(crate) async fn serve_all(
        responses: Vec<String>,
    ) -> (String, oneshot::Receiver<Vec<String>>) {
        serve_with_prefix("/v1", responses).await
    }

    pub(crate) async fn serve_with_prefix(
        prefix: &str,
        responses: Vec<String>,
    ) -> (String, oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for response in responses {
                let Ok(Ok((mut stream, _))) =
                    timeout(Duration::from_millis(500), listener.accept()).await
                else {
                    break;
                };
                seen.push(read_request(&mut stream).await);
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            let _ = sender.send(seen);
        });
        (format!("http://{address}{prefix}"), receiver)
    }

    pub(crate) async fn read_request(stream: &mut TcpStream) -> String {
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

    pub(crate) fn ok_reply(body: &str, chunked: bool) -> String {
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

    #[test]
    fn endpoint_entry_debug_redacts_api_key_and_retry_after_saturates() {
        let entry = super::EndpointEntry {
            model_name: "m".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("super-secret-key-123".into()),
            seed: false,
            structured_output: false,
        };
        let debug = format!("{entry:?}");
        assert!(!debug.contains("super-secret-key-123"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_static("18446744073709552"),
        );
        assert_eq!(super::retry_after_ms(&headers), Some(u64::MAX));
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let client = super::build_client(super::HttpTimeouts::default()).unwrap();
        let (endpoint, seen) = serve_all(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        ])
        .await;
        let reply = super::send_http(
            &client,
            reqwest::Method::GET,
            &format!("{endpoint}/models"),
            &[("x-api-key", "secret")],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 302);
        assert_eq!(seen.await.unwrap().len(), 1);
    }
}
