# Mimari

Bu belge `converge` v0.4.1'in katmanlarını, bir run'ın akışını ve kayıt modelini
anlatır. Normatif kurallar [`DESIGN.md`](../DESIGN.md) §6–§13'tedir; burada yalnız kodun
bugünkü yapısı özetlenir.

## 1. Katmanlar

Bağımlılık yönü tek taraflıdır: bir katman yalnız kendinden aşağıdakini bilir
(DESIGN §6.3). Provider katmanı consensus algoritmasını, storage karar mantığını bilmez.

```
converge-cli          komut ağacı, JSON raporları, canlı ilerleme (--progress), SIGINT
     │
converge-core         public API + motor, tur döngüsü, karar/replay, modüler storage, validator'lar
     ├──────────► converge-consensus   saf konsensüs algoritmaları (ranking, ağırlık, gate, sentez, uyum)
     ├──────────► converge-providers   openai-compatible / anthropic / gemini istemcileri, PortfolioProvider, mock provider, endpoint kuralları
     └──────────► converge-models      ortak veri modelleri, hata tipleri, exit kodları
```

`bench/phase0` ayrı bir crate'tir: Phase 0 karar kapısını (`converge benchmark`) koşar;
`converge-models` ve `converge-providers`a bağlıdır, `converge-core`a bağlanmaz ve karar
mantığını kendi gate koduyla yürütür.

v0.2.0 ile saf konsensüs algoritmaları `converge-consensus` crate'ine ayrılmış,
`converge-core` ise bunları dışa aktarmaya devam etmiştir; canlı ilerleme (`RunStream`),
haricî `Validator` kaydı (`register_validator`) ve takılabilir `TokenEstimator` (`set_token_estimator`)
public API'dedir.

## 2. `converge-core` modülleri

| Modül | Sorumluluk |
|---|---|
| `api` | `Converge`/`Engine`, `execute`/`drive`/`resume`, `replay`, faz geçişlerinde durma |
| `config` | TOML şeması ve §10 doğrulaması, bütçe çözümleme (CLI > `Task.budget` > TOML) |
| `orchestration` | Üretim fazı: paralel istekler, quorum ve quorum iptali, aday kaydı |
| `reviewers` | Hakem havuzu ve deterministik hakem seçimi |
| `visible` | Hakemin görünür kümesi ve sırası |
| `review` | `review` şablonu ve yanıtın sıkı JSON okuması |
| `ranking` | Hakem sırasından normalize rank'ler, `RankGroup` |
| `weights` | Hakem ağırlıkları ve `r̄`/`consensus_score` birleştirmesi |
| `quality` | `quality_score`, truncated tavanı ve kalite kapısı |
| `agreement` | `rater_agreement`, `answer_agreement` |
| `effective_votes` | Panelin gerçekten taşıdığı bağımsız oy sayısı (`n_eff`) |
| `revision` | Kritik anlaşmazlık yolunda revizyon ve re-eval |
| `convergence` | Turun run'ı bitirip bitirmediği |
| `synthesis` | Pairwise sentez kabulü ve fallback zinciri |
| `rubric` | Rubric çözümlemesi ve ağırlık normalizasyonu |
| `templates` | Prompt şablonu sürümü ve snapshot doğrulaması |
| `dataset` | JSONL veri kümesi koşusu, `runs.jsonl`/`report.md` |
| `seeding` | `profiles.json` tohumlama (§3.1) |
| `selection` | §4.2.7 final seçimi (validation-first / rank-first) |
| `budget` | İstek/token muhasebesi, `request_floor`, rezerv |
| `concurrency` | Endpoint başına semaphore |
| `request` | Tek mantıksal istek: retry, idempotency anahtarı, `llm_requests` satırı |
| `storage` | SQLite açılışı, migration'lar, task/run/candidate/oturum deposu |
| `validators` | `code-compile`, `code-test`, `command` ve `json-schema` doğrulayıcıları ile §4.6 doğrulama skoru |
| `data` | Güvenilmeyen veri bloğu: nonce, kaçışlama, `max_data_chars` |
| `utility` | Seçim faydası `U` ve ε-greedy seçim |
| `text` | Enum ↔ şemadaki `snake_case` ad |

## 3. Bir run'ın akışı

`Converge::execute(task)` → `Engine::execute` (run/task satırlarını yazar) →
`Engine::drive`. `Converge::resume(run_id)` aynı `drive`'a kayıtlı satırlarla girer; tur
döngüsü, sentez, karar ve kayıt tek yerde kalır.

```
run aç ─► tur döngüsü:
           1. stop_if_done      iptal / iptal edilmiş satır / run timeout
           2. generation        candidates, llm_requests
           3. doğrulama         candidates.validation
           4. review            review_sessions, evaluations (VerifyOnly / doğrulanmış tek-kod / SingleBest'te atlanır)
           5. karar             r̄, quality, agreement, revision/re-eval
           6. convergence       durma nedeni (yoksa sonraki tur)
durma ──► sentez (Hybrid, tam bir kez) ─► fallback ─► results + runs checkpoint
```

- **Görev türüne göre varsayılan yönlendirme (`P0-10` & non-verifiable ölçüm kuralı):** Etkin doğrulayıcı tanımlıyken `TaskType::Code` görevleri `Config::default_consensus_for` üzerinden varsayılan olarak `VerifyOnly` kipinde çalışır; tüm adaylar doğrulamadan kalırsa ve `round < max_rounds` ise sonraki turda `VALIDATION_FEEDBACK` ile doğrudan hakemsiz onarım (`revise`) çalıştırılır. Doğrulayıcısı olmayan `TaskType::Generation` görevleri ise `Config::default_strategy_for` üzerinden varsayılan `Adaptive` altında `Strategy::SingleBest` yoluna yönlenir; `Analysis` görevleri `Adaptive` + `Hybrid` kipini korur (`--strategy`, `--consensus` veya task dosyası açıkça override edebilir). `ConsensusConfig.synthesis_max_quality_gap` ile kararlı liderde gereksiz sentez atlanabilir, `early_stop_agreement` ile Tur 1 yüksek uyumda erken yakınsayabilir.

- **Faz geçişlerinde durma:** `stop_if_done` sırayla iptal bayrağını (SIGINT), `runs.status =
  cancelled` satırını ve run deadline'ını okur. Bir faz başladıysa kesilmez; durma bir
  sonraki geçişte olur. İptal `Cancelled` (exit 7), süre aşımı `failed`/`timeout` satırı ve
  `Timeout` (exit 5) üretir; ikisi de run'ı `runs resume` ile sürdürülebilir bırakır
  (checkpoint son tamamlanan turdadır).
- **Resume:** `runs.current_round`, kayıtlı adaylar, oturumlar, `llm_requests.response_json`
  yanıtları ve `model_added` olayları okunur; bir önceki turun `RoundState`'i yeniden
  hesaplanır. Bitmiş run kayıtlı sonuçla yanıtlanır, `cancelled` run reddedilir; hiçbiri
  istek harcamaz.
- **Replay:** karar katmanı (config, task, modeller, adaylar, oturumlar, `profile_snapshot`) saf bir fonksiyon
  olarak yeniden koşar (`Converge::replay_at` CLI yolunda API anahtarı veya sağlayıcı kurulumu
  yapmaz). Yanıtlar `llm_requests`'ten (`round`, `reeval`, `judge`) okunur, hiçbir LLM
  çağrısı yapılmaz; sonuç kayıttan farklıysa `ReplayMismatch` (exit 8), `--diff` ile farklı
  alanların adları basılır. Eşleşen replay exit 0 döner.

## 4. Eşzamanlılık

- Bir fazın istekleri birlikte uçar (tur hakemleri, sentez hakemleri, üretim); izin
  endpoint başına semaphore ile ve global `max_parallel_requests` ile sınırlıdır: etkin izin
  `min(endpoint_limit, global)`. Aynı endpoint'i paylaşan modeller aynı semaphore'u kullanır;
  endpoint limiti o endpoint'teki enabled modellerin `max_concurrency` değerlerinin en
  küçüğüdür.
- Satır sırası yanıt sırasına bağlı değildir: işler panel/tur sırasıyla kurulur, sonuçlar
  aynı sırayla yazılır.
- `max_requests` istek gönderilmeden önce denetlenir; retry ve format-repair de bu tavandan
  düşer. Token muhasebesi yanıt geldikten sonra gerçek değerle ya da tahminle kapanır.

## 5. Kayıt

SQLite şeması `migrations/20260101000000_init.sql` içindedir ve DESIGN §11.1'in sekiz
tablosudur: `tasks`, `runs`, `candidates`, `review_sessions`, `evaluations`, `llm_requests`,
`run_events`, `results`. v1'e kadar şema tek init migration dosyasındadır: alan eklenince o
dosya düzenlenir ve önceki veritabanları checksum uyuşmazlığıyla reddedilir (yeniden
üretilir). v1'den sonra her şema değişikliği ayrı migration dosyasıdır.

- `general.database` yoksa kayıt bellek içi SQLite'tadır ve diske hiçbir şey yazılmaz
  (§10 kural 20); `runs list/show` ve `replay` bu yüzden `general.database` ayarını zorunlu
  sayar.
- Bağlantı WAL kipinde açılır; graceful shutdown ve run timeout yolunda
  `PRAGMA wal_checkpoint(TRUNCATE)` çalışır.
- `runs.status` değerleri: `pending`, `running`, `completed`, `failed`, `cancelled`. `runs.termination`
  §7.7 nedenlerinden biridir; `results` yalnız sonuç üretmiş run'da vardır.

## 6. Doğrulama (sandbox)

`code-compile` derleme kanıtıdır, çalıştırma kanıtı değildir. `sandbox = "none"` doğrulayıcıyı
host'ta koşar (geliştirme/test); `sandbox = "container"` Docker ile `code-compile`, `code-test`
ve `command` doğrulayıcılarını konteyner içinde çalıştırır (`command` için `[validators].command_image`
belirlenebilir, aksi hâlde pinli Rust imajı ve `/work/candidate.txt` + `stdin` akışı kullanılır):
`--network none`, `--read-only` + `--tmpfs /tmp`, `--cap-drop ALL --security-opt no-new-privileges:true`,
mount sahibi kullanıcı (`--user`, root sahipleri `65534:65534`), `--cpus 1 --memory 256m --pids-limit 128`,
zaman aşımında konteyner silinir. `timeout_seconds` her iki kipte de geçerlidir.

## 7. Gözlemlenebilirlik

`RUST_LOG` ile filtrelenen JSON `tracing` çıktısı (`converge-cli`, `observability::init_tracing`, stdout JSON çıktısını bozmamak için `stderr`'e yazar), run
olayları `run_events` tablosunda (`run_id`, tur, tür, yük). §11.2'nin tam metrik seti
`P6-05` ile yazılıyor: faz ve karar olayları, latency/token/agreement metrikleri payload'da; `reviewer_replaced`, `reviewer_pool_exhausted` ve `injection_detected` da yazılıyor (hakem yenileme/havuz tükenmesi ve `<<<` taklidi yollarında).

## 8. Sınırlar

- `openai-compatible`, `anthropic`, `gemini` ve `ollama` (`/v1` üzerinden `openai-compatible`) sağlayıcıları `reqwest` + `rustls` ile `http://` ve `https://` konuşur (bağlantı havuzu, yönlendirmesiz `RedirectPolicy::none()`, OpenSSL yok).
- Tek süreç, tek SQLite dosyası; dağıtık koordinasyon ve semantik/embedding kümeleme gelecek sürümlerin kapsamındadır.
