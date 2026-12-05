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
  `temperature`, `max_output_tokens`, `seed`.
- `GenerationResponse`: `content`, `finish_reason`, `input_tokens`, `output_tokens`,
  `latency_ms`. Token alanları `Option`'dır; sağlayıcı bildirmezse motor tahmini kullanır ve
  `token_usage_unavailable` bayrağı atılır.
- Sağlayıcı **retry yapmaz**; retry motordadır (`request`), böylece bir deneme iki katına
  çıkmaz. `latency_ms` ölçümü istemcide yapılır.

## 2. `openai-compatible`

Bir sağlayıcı örneği tüm portföyü taşır: endpoint config'in, model adı isteğin
özelliğidir. `OpenAiCompatibleProvider::from_models` enabled modeller için endpoint kurar.

| Konu | Davranış |
|---|---|
| URL | endpoint'in yol öneki + `/chat/completions`; örn. `http://127.0.0.1:8000/v1` → `POST /v1/chat/completions` |
| Kimlik | `api_key_env` doluysa `Authorization: Bearer <env>`; boşsa anahtarsız |
| Gövde | `model`, `messages` (system + user), `temperature`, `max_tokens` |
| `seed` | Yalnız model `capabilities.seed = true` dediyse gönderilir (§8.2) |
| Yanıt | `choices[0].message.content`, `finish_reason`, `usage.prompt_tokens`/`completion_tokens` |
| Sağlık | endpoint başına bir kez `GET {prefix}/models`; 2xx sağlıklı |
| `finish_reason = "length"` | Aday `truncated` işaretlenir; elenmez, `quality_score`u 5.0 ile tavanlanır |

İstemci `reqwest` (`rustls-tls`, bağlantı havuzu) üzerinden `http://` ve `https://` konuşur; OpenSSL bağlanmaz. Yerel vLLM / llama.cpp / Ollama ile birlikte TLS sonlandırmalı uç noktalar da desteklenir.

## 3. Endpoint kuralları (§10 kural 18/19)

- Şema `http://` veya `https://` olabilir. `config_snapshot` API anahtarını taşımaz, yalnız `api_key_env` adını
  taşır. Endpoint URL'inde userinfo kabul edilmez (config hatası); kimliği `api_key_env` ile
  verin.
- Varsayılan olarak özel/loopback adresler kabul edilir; genel bir adres
  `[security] allow_public_endpoints = true` olmadan reddedilir.
- Aynı endpoint'i paylaşan modeller aynı semaphore'u kullanır: etkin izin o endpoint'teki
  enabled modellerin `max_concurrency` değerlerinin en küçüğü ile global
  `max_parallel_requests`in küçüğüdür (§8.3).

## 4. Retry, zaman aşımı, idempotency

- `request_timeout_seconds` **her denemeyi** sınırlar; `connect_timeout_seconds` bağlantıyı.
  İkisi de `run_timeout_seconds`ten büyük olamaz (config doğrulaması).
- `[network] max_retries` ilk denemeden sonraki deneme sayısıdır (varsayılan 3). Bekleme
  100 ms'den başlar, her denemede ikiye katlanır, 30 s'de durur; `429` `Retry-After`
  bildirdiyse o değer kullanılır.
- Yalnız ağ/timeout/5xx/429 yeniden denenir; 4xx denenmez.
- Bir mantıksal istek **tek** `llm_requests` satırıdır: anahtar
  `sha256([run_id, phase, job, round, model_id])` (`job` = `round` | `judge`, §8.3; aynı
  modelin tur onarımı ile sentez hakemi onarımını ayırır). Retry satırı günceller, yenisini
  açmaz; her deneme `run_events`e `retry_attempted` yazar.
- `429`/`Timeout`/`Network` gibi hatalar `ProviderError`dır; bir fazda başarısız istek run'ı
  öldürmez, aday/hakem sayısını düşürür. Storage hatası run'ı bitirir. Çıkış kodları
  [README](../README.md) içindeki tablodadır.

## 5. `MockProvider`

Testler ve kuru koşular için deterministik yanıt üretir: gövde `mock[<portföy id>] <ilk satır>`
biçimindedir, `max_output_tokens` sınırına kırpılır ve tanınmayan bir `model` adı istemeyi
`InvalidResponse` ile reddeder (§8.1: tel üzerinde portföy `id`'si gitmez). Benchmark'ın
`--provider mock` kipi akışı doğrular ama Phase 0 karar kapısı için geçersizdir (§15.1.11).

## 6. Yeni sağlayıcı eklemek (v0.2 yolu)

1. `ModelProvider`u uygulayan bir istemci yaz; `generate` tek deneme yapmalı, retry'ı motora
   bırakmalı.
2. `ProviderError` eşlemesini §8.5 tablosuna göre yap (`Network`, `Timeout`,
   `InvalidResponse`, `RateLimited`, `Unauthorized`, `Unsupported`, `ContextOverflow`).
3. `ProviderType` enum'una yeni değeri ekle ve `config` doğrulamasında endpoint kurallarını
   uygula.
4. `converge-models` içindeki `ModelConfig.capabilities` alanlarını gerçekten desteklediğin
   özelliklerle doldur (`seed`, `streaming`, `structured_output`, `cancellation`). Motor bugün
   `seed`'i (istekte gönderilir) ve `structured_output`'u (review yanıtının sıkı parse'ı)
   kullanıyor; `streaming` ve `cancellation` henüz okunmuyor.
