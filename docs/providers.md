# Sağlayıcılar

`converge-providers` crate'i tel katmanıdır: istek yapar, yanıtı okur ve hatayı raporlar.
Consensus, bütçe ya da sıralama bilmez ([`DESIGN.md`](../DESIGN.md) §2, §8).

## 1. Sözleşme

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn generate(&self, request: GenerationRequest)
        -> Result<GenerationResponse, ProviderError>;
    async fn health_check(&self) -> Result<ProviderHealth, ProviderError>;
}
```

- `GenerationRequest`: `model` (upstream model adı), `system_prompt`, `user_prompt`,
  `temperature`, `max_output_tokens`, `seed`, `response_format` (`Option<ResponseFormat>`:
  `capabilities.structured_output = true` modellerde review/onarma aşamalarında JSON Schema
  iletir) ve `endpoint_id` (`Option<String>`: aynı `model` adını paylaşan çoklu portföy
  girdilerinde doğru istemci/endpoint yönlendirmesi için portföy `id`).
- `GenerationResponse`: `content`, `finish_reason`, `input_tokens`, `output_tokens`,
  `latency_ms`. Token alanları `Option`'dır; sağlayıcı bildirmezse motor tahmini kullanır ve
  `token_usage_unavailable` bayrağı atılır.
- Sağlayıcı **retry yapmaz**; retry motordadır (`request`), böylece bir deneme iki katına
  çıkmaz. `latency_ms` ölçümü istemcide yapılır. HTTP istemcisi yönlendirmeleri takip etmez
  (`RedirectPolicy::none()`) ve `EndpointEntry` `Debug` çıktısı `api_key`'i gizler.

## 2. Desteklenen yerel ve native sağlayıcılar (`PortfolioProvider`)

`Engine::new` varsayılan olarak `PortfolioProvider` kurar; aynı portföy içinde `openai-compatible`, `anthropic`, `gemini` ve `ollama` / `ollama-native` (otomatik olarak `/v1` son ekli `openai-compatible` yoluna yönlendirilir) modelleri bir arada tanımlanabilir (`endpoint_id` üzerinden yönlendirilir). Tüm istemciler `reqwest` (`rustls-tls`, bağlantı havuzu) üzerinden `http://` ve `https://` konuşur; OpenSSL bağlanmaz.

### `openai-compatible`

| Konu | Davranış |
|---|---|
| URL | endpoint'in yol öneki + `/chat/completions`; örn. `http://127.0.0.1:8000/v1` → `POST /v1/chat/completions` |
| Kimlik | `api_key_env` doluysa `Authorization: Bearer <env>`; boşsa anahtarsız |
| Gövde | `model`, `messages` (system + user), `temperature`, `max_tokens` |
| `seed` | Yalnız model `capabilities.seed = true` dediyse gönderilir (§8.2) |
| Yanıt | `choices[0].message.content`, `finish_reason`, `usage.prompt_tokens`/`completion_tokens` |
| Sağlık | endpoint başına bir kez `GET {prefix}/models`; 2xx sağlıklı |
| `finish_reason = "length"` | Aday `truncated` işaretlenir; elenmez, `quality_score`u 5.0 ile tavanlanır |

### `anthropic` (Anthropic Messages API)

| Konu | Davranış |
|---|---|
| URL | `POST {prefix}/messages` (örn. `https://api.anthropic.com/v1/messages`) |
| Kimlik & başlıklar | `x-api-key: <env>` + `anthropic-version: 2023-06-01` |
| Gövde | `model`, `max_tokens`, `temperature`, `messages` + boş değilse `system`; `structured_output = true` ise `output_config.format` JSON Schema |
| Yanıt | `content[]` (`type == "text"` blokları birleştirilir), `stop_reason` (`end_turn`/`stop_sequence`/`max_tokens`), `usage.input_tokens`/`output_tokens` |
| Sağlık | endpoint başına `GET {prefix}/models` (`anthropic-version` + opsiyonel `x-api-key`) |

### `gemini` (Google Gemini REST API)

| Konu | Davranış |
|---|---|
| URL | `POST {prefix}/models/{model}:generateContent` (örn. `https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent`) |
| Kimlik | `x-goog-api-key: <env>` başlığı (anahtar asla URL query'sine yazılmaz) |
| Gövde | `contents`, boş değilse `systemInstruction`, `generationConfig` (`temperature`, `maxOutputTokens`, opsiyonel `seed`, `structured_output = true` ise `responseMimeType`/`responseJsonSchema`) |
| Yanıt | `candidates[0].content.parts[].text`, `finishReason` (`STOP`/`MAX_TOKENS`), `usageMetadata.promptTokenCount`/`candidatesTokenCount` |
| Sağlık | endpoint başına `GET {prefix}/models` |

## 3. Endpoint kuralları (§10 kural 18/19)

- Şema `http://` veya `https://` olabilir. `config_snapshot` API anahtarını taşımaz, yalnız `api_key_env` adını
  taşır. Endpoint URL'inde userinfo kabul edilmez (config hatası); kimliği `api_key_env` ile
  verin.
- Varsayılan olarak yalnız özel ağ / loopback adresleri (`localhost`, `127.0.0.0/8`,
  RFC 1918, `fc00::/7`) kabul edilir; cloud metadata dahil link-local adresler (`169.254.0.0/16`,
  `fe80::/10`) ve genel adresler `[security] allow_public_endpoints = true` olmadan reddedilir.
- Aynı endpoint'i paylaşan modeller aynı semaphore'u kullanır: etkin izin o endpoint'teki
  enabled modellerin `max_concurrency` değerlerinin en küçüğü ile global
  `max_parallel_requests`in küçüğüdür (§8.3).

## 4. Retry, zaman aşımı, idempotency

- `request_timeout_seconds` **her denemeyi** sınırlar; `connect_timeout_seconds` bağlantıyı.
  İkisi de `run_timeout_seconds`ten büyük olamaz (config doğrulaması).
- `[network] max_retries` ilk denemeden sonraki deneme sayısıdır (varsayılan 3, en fazla 20).
  Bekleme 100 ms'den başlar, her denemede ikiye katlanır, 30 s'de durur; `429` `Retry-After`
  bildirdiyse o değer kullanılır (doygun çarpma ile taşma önlenir).
- Yalnız ağ/timeout/5xx/429 yeniden denenir; 4xx denenmez.
- Bir mantıksal istek **tek** `llm_requests` satırıdır: anahtar
  `sha256([run_id, phase, job, round, model_id])` (`job` = `round` | `reeval` | `judge`, §8.3;
  tur incelemesi, kısmi revizyon re-eval'i ve sentez hakemi onarımını ayırır). Retry satırı
  günceller, yenisini açmaz; her deneme `run_events`e `retry_attempted` yazar.
- `429`/`Timeout`/`Network` gibi hatalar `ProviderError`dır; bir fazda başarısız istek run'ı
  öldürmez, aday/hakem sayısını düşürür. Storage hatası run'ı bitirir. Çıkış kodları
  [README](../README.md) içindeki tablodadır.

## 5. `MockProvider`

Testler ve kuru koşular için deterministik yanıt üretir: gövde `mock[<portföy id>] <ilk satır>`
biçimindedir, `max_output_tokens` sınırına kırpılır ve tanınmayan bir `model` adı istemeyi
`InvalidResponse` ile reddeder (§8.1: tel üzerinde portföy `id`'si gitmez). Benchmark'ın
`--provider mock` kipi akışı doğrular ama Phase 0 karar kapısı için geçersizdir (§15.1.11).

## 6. Yeni sağlayıcı eklemek

1. `ModelProvider`u uygulayan bir istemci yaz; `generate` tek deneme yapmalı, retry'ı motora
   bırakmalı.
2. `ProviderError` eşlemesini §8.5 tablosuna göre yap (`Network`, `Timeout`,
   `InvalidResponse`, `RateLimited`, `Unauthorized`, `Unsupported`, `ContextOverflow`).
3. `ProviderType` enum'una yeni değeri ekle ve `config` doğrulamasında endpoint kurallarını
   uygula.
4. `converge-models` içindeki `ModelConfig.capabilities` alanlarını gerçekten desteklediğin
   özelliklerle doldur (`seed`, `streaming`, `structured_output`, `cancellation`). Motor
   `seed`'i (`request.seed`) ve `structured_output`'u (hem `response_format` JSON Schema
   iletiminde hem review yanıtının sıkı parse'ında) kullanır; `streaming` ve `cancellation`
   henüz okunmuyor.
