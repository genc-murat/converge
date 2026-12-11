# Providers

`converge-providers` is the wire transport layer: it executes requests, decodes responses, and maps transport/HTTP errors without knowing consensus, budget, or ranking logic ([`DESIGN.md`](../DESIGN.md) §2, §8).

## 1. Contract

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn generate(&self, request: GenerationRequest)
        -> Result<GenerationResponse, ProviderError>;
    async fn health_check(&self) -> Result<ProviderHealth, ProviderError>;
}
```

- `GenerationRequest`: `model` (upstream model name), `system_prompt`, `user_prompt`, `temperature`, `max_output_tokens`, `seed`, `response_format` (`Option<ResponseFormat>`: forwards JSON Schema during review/repair when `capabilities.structured_output = true`), and `endpoint_id` (`Option<String>`: portfolio `id` used to disambiguate identical upstream model names across multiple endpoints).
- `GenerationResponse`: `content`, `finish_reason`, `input_tokens`, `output_tokens`, `latency_ms`. Token fields are `Option`; omitted usage triggers fallback estimation and raises `token_usage_unavailable`.
- Providers **never retry** internally; retry orchestration lives in `converge-core` (`request`). `latency_ms` is measured on the client. HTTP clients disable redirects (`RedirectPolicy::none()`), and `EndpointEntry` redacts `api_key` in `Debug` formatting.

## 2. Supported Local and Native Providers (`PortfolioProvider`)

`Engine::new` builds a `PortfolioProvider` routing mixed portfolios of `openai-compatible`, `anthropic`, `gemini`, and `ollama` / `ollama-native` (automatically routed via `OpenAiCompatibleProvider` over `/v1`) keyed by `endpoint_id`. Clients speak `http://` and `https://` over `reqwest` (`rustls-tls`) with connection pooling and no OpenSSL dependency.

### `openai-compatible`

| Aspect | Behavior |
|---|---|
| URL | endpoint prefix + `/chat/completions`; e.g., `http://127.0.0.1:8000/v1` → `POST /v1/chat/completions` |
| Auth | `Authorization: Bearer <env>` when `api_key_env` is set; unauthenticated otherwise |
| Body | `model`, `messages` (system + user), `temperature`, `max_tokens` |
| `seed` | Sent only when `capabilities.seed = true` (§8.2) |
| Response | `choices[0].message.content`, `finish_reason`, `usage.prompt_tokens`/`completion_tokens` |
| Health | Once per unique `(base_url, api_key)` via `GET {prefix}/models`; 2xx is healthy |
| `finish_reason = "length"` | Candidate marked `truncated`; kept with `quality_score` capped at `5.0` |

### `anthropic` (Anthropic Messages API)

| Aspect | Behavior |
|---|---|
| URL | `POST {prefix}/messages` (e.g., `https://api.anthropic.com/v1/messages`) |
| Auth & headers | `x-api-key: <env>` + `anthropic-version: 2023-06-01` |
| Body | `model`, `max_tokens`, `temperature` (clamped to `0.0..=1.0`), `messages`, optional non-empty `system`; when `structured_output = true`, sets `output_config.format` JSON Schema with unsupported schema keywords stripped |
| Response | Concatenated `content[]` blocks (`type == "text"`), `stop_reason` (`end_turn`/`stop_sequence`/`max_tokens`), `usage.input_tokens`/`output_tokens` |
| Health | Deduplicated `GET {prefix}/models` (`anthropic-version` + optional `x-api-key`) |

### `gemini` (Google Gemini REST API)

| Aspect | Behavior |
|---|---|
| URL | `POST {prefix}/models/{model}:generateContent` (validates model name against `?`/`#`/`..`/whitespace) |
| Auth | `x-goog-api-key: <env>` header (never placed in URL query parameters) |
| Body | `contents`, optional `systemInstruction`, `generationConfig` (`temperature`, `maxOutputTokens`, optional `seed`, plus `responseMimeType`/`responseJsonSchema` when `structured_output = true`) |
| Response | `candidates[0].content.parts[].text` (skipping `"thought": true` parts), `finishReason` (`STOP`/`MAX_TOKENS`), `usageMetadata.promptTokenCount`/`candidatesTokenCount` |
| Health | Deduplicated `GET {prefix}/models` |

## 3. Endpoint Rules (§10 Rules 18/19)

- Scheme must be `http://` or `https://` without query strings, fragments, whitespace, control characters, unbracketed colons, or userinfo; `config_snapshot` stores only `api_key_env` names.
- By default only private/loopback addresses (`localhost`, `127.0.0.0/8`, RFC 1918, `fc00::/7`) are allowed; link-local addresses (`169.254.0.0/16`, `fe80::/10`, including cloud metadata services) and public hosts require `[security] allow_public_endpoints = true`.
- Models sharing an endpoint share one concurrency semaphore capped at `min(min(model.max_concurrency), global.max_parallel_requests)` (§8.3).

## 4. Retry, Timeouts, Idempotency

- `request_timeout_seconds` bounds **each attempt**; `connect_timeout_seconds` bounds TCP/TLS connection establishment. Neither may exceed `run_timeout_seconds`.
- `[network] max_retries` counts retries after the initial attempt (default `3`, maximum `20`). Backoff starts at `100 ms`, doubles per attempt with saturating shift up to `30 s`, or uses `429` `Retry-After` when smaller/capped.
- Only network errors, timeouts, 5xx, and 429 trigger retries; 4xx errors fail immediately.
- One logical request maps to **one** `llm_requests` row keyed by `sha256([run_id, phase, job, round, model_id])` (`job` = `round` | `reeval` | `judge`, §8.3), isolating initial review, partial-revision re-evaluation, and synthesis judging. Each attempt reserves a slot in the run budget. Retries update the existing logical row and append `retry_attempted` to `run_events`.
- Transient `ProviderError` failures reduce candidate/reviewer counts without aborting the run; storage errors fail the run (exit codes documented in [README](../README.md)).

## 5. `MockProvider`

Generates deterministic responses (`mock[<portfolio id>] <first line>`) truncated to `max_output_tokens` and rejects unknown model names with `InvalidResponse` (§8.1: wire requests carry upstream model names, never portfolio IDs). Benchmark `--provider mock` verifies pipeline plumbing only and is invalid for Phase 0 gate decisions (§15.1.11).

## 6. Adding a New Provider

1. Implement `ModelProvider` executing a single attempt per `generate` call and returning mapped `ProviderError`s so retries stay centralized in `converge-core`.
2. Follow §8.5 `ProviderError` mappings (`Network`, `Timeout`, `InvalidResponse`, `RateLimited`, `Unauthorized`, `Unsupported`, `ContextOverflow`).
3. Register the variant in `ProviderType` and enforce endpoint validation rules in `config`.
4. Populate `ModelConfig.capabilities` accurately (`seed`, `streaming`, `structured_output`, `cancellation`). The engine uses `seed` (`request.seed`) and `structured_output` (both forwarding `response_format` JSON Schema and enforcing strict JSON parsing during review); `streaming` and `cancellation` are reserved for future use.
