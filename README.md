# Converge

Aynı görevi bir model portföyüne ürettirip adayları hakemlere puanlatan, uzlaşıyı ölçen ve
gerekirse sentezleyerek tek bir sonuç döndüren çok modelli uzlaşma aracı. Her run SQLite'a
yazılır; `replay` sonucu aynı kayıtlardan yeniden hesaplar, `runs resume` kesilen run'ı
checkpoint'ten sürdürür.

Normatif tasarım [`DESIGN.md`](DESIGN.md) (v1.3.26), görev listesi [`TASKS.md`](TASKS.md),
işletim adımları [`RUNBOOK.md`](RUNBOOK.md), profil tohumlama
[`PROFILE-SEEDING.md`](PROFILE-SEEDING.md). Bu README yalnızca giriş ve kullanımdır.

## Durum (v0.4.1)

Sürüm notları: [CHANGELOG.md](CHANGELOG.md).

| Alan | Durum |
|---|---|
| `run`, `replay`, `runs list/show/resume/cancel`, `validate`, `doctor` | çalışır (`--strategy`, `--consensus`, `--schema`, `--format`, `--progress`, `--config` ile; `replay` ve `runs cancel/list/show` API anahtarı istemez) |
| Tur döngüsü: `SingleBest`, `PanelRank`, `FullConverge`, `VerifyOnly`; review, kalite kapısı, revision/re-eval, sentez, fallback | çalışır (etkin doğrulayıcılı `code` görevleri `VerifyOnly`, doğrulayıcısız `generation` görevleri `default_strategy_for` ile `SingleBest`, `analysis` ve açık seçimler `Hybrid`/`Adaptive` koşar; `synthesis_max_quality_gap` ve `early_stop_agreement` yapılandırılabilir; `Job::Reeval` ile kısmi revizyon ve `replay` birebir eşleşir) |
| Public API | `execute`, `execute_with_options`, `execute_stream` (`RunStream` / `ProgressEvent`), `list_runs`, `register_validator`, `set_token_estimator`, `with_provider`, `compare_strategies`, `replay`, `replay_at`, `resume`, `cancel` |
| Kayıt: 8 modüler SQLite tablosu, WAL, checkpoint, `model_id` yönlendirmeli idempotency, graceful shutdown (`Ctrl-C`), run timeout | çalışır |
| Sağlayıcı | çalışma zamanında `openai-compatible`, native `anthropic` (`Messages API`), native `gemini` (`generateContent`) ve `ollama` (`/v1` üzerinden `openai-compatible`) (`PortfolioProvider` üzerinden karma portföy yönlendirmesi; `http://` ve `https://`, `reqwest` + `rustls`, yönlendirmesiz `RedirectPolicy::none()`); `endpoint_id` (`model_id`) anahtarlamasıyla aynı upstream `model_name` birden fazla endpoint'te tanımlanabilir |
| Doğrulama | `Validator` trait'i (`register_validator`), built-in `code-compile`, `code-test`, `command` ve `json-schema`, `sandbox = "none"` (host) veya `"container"` (Docker; `command` için isteğe bağlı `command_image`) |
| Phase 0 benchmark hattı (`bench/phase0`, `converge benchmark`) | tamamlandı (`P0-10` done): 360 `code` görevi × 3 seed canlı Ollama+Docker koşusu bağlayıcı `remove_review_layer` (exit 10; `Δ_multi = +6.0 pp`, `p = 0.0004`, `Δ_review = 0.0 pp`, `n_eff = 1.6792`) kararını üretti |

Workspace 5 kütüphane/uygulama crate'inden oluşur: konsensüs algoritmaları `converge-consensus` crate'ine ayrılmıştır; orkestrasyon, değerlendirme, storage, bütçe (`TokenEstimator`) ve validator'lar `converge-core` altındadır.

## Depo düzeni

```
crates/converge-models/     Ortak veri modelleri, hata tipleri ve exit kodları
crates/converge-providers/  openai-compatible / anthropic / gemini istemcileri, PortfolioProvider, mock provider, endpoint kuralları
crates/converge-consensus/  Saf konsensüs algoritmaları (ranking, ağırlık, gate, synthesis, agreement)
crates/converge-core/       Public API, tur döngüsü, karar/replay, storage, TokenEstimator, Validator'lar
crates/converge-cli/        `converge` binary'si (`--progress` akışı) ve JSON raporları
bench/phase0/               Phase 0 karar kapısı (benchmark, scorer, gate)
migrations/                 SQLx migration'ları (şema §11.1)
config/                     doğrulanmış örnek config: `config/converge.example.toml`
docs/                       architecture, algorithms, providers
```

## Kurulum

Rust 1.85 ve edition 2024 gerekir (`rust-toolchain.toml`). Depo kökünden:

```bash
cargo build --release
target/release/converge --help
```

## Hızlı başlangıç

1. Örnek portföyü kopyalayıp kendi endpoint'lerinizi yazın. Bölümler bütün olarak verilir,
   verilmeyen bölüm varsayılanlarıyla gelir (§7.9/§10):

```bash
cp config/converge.example.toml converge.toml
# endpoint, model ve family alanlarını kendi portföyünüze göre düzenleyin
```

Her model kendi `endpoint`'ini ve `family`'sini taşır; `id` portföy anahtarıdır, `model` tel
üzerindeki addır (`api_key_env` verilirse anahtar ortamdan okunur). Config en az 3 enabled
model ister (§10); `minimum_model_diversity` farklı `family` hedefidir ve sağlanamazsa run
`reviewer_diversity_limited` bayrağıyla devam eder.

2. Config'i §10 kurallarıyla doğrulayın, sonra bir görev koşturun (komutlar varsayılan
   olarak çalışma dizinindeki `converge.toml` dosyasını okur; `--config <yol>` bayrağı
   veya `CONVERGE_CONFIG` ortam değişkeni ile farklı bir dosya verilebilir):

```bash
converge validate converge.toml
converge doctor --skip-network
converge run --task "Olay raporunu üç paragrafta özetle." --max-rounds 3 --format text
```

`run` sonucu stdout'a JSON olarak yazar (`answer`, `final_candidate_id`,
`selected_candidates`, `unresolved_issues` ve metrikler) ve `results` tablosuna kaydeder.
Çıkış kodu `termination` alanından gelir (aşağıdaki tablo). `general.database` boşsa run
diske hiçbir şey yazmaz (bellek içi SQLite); `runs list/show` ve `replay` bu durumda
`general.database` ayarı olmadan çalışmaz.

3. Kayıtları okuyun veya run'ı sürdürün:

```bash
converge runs list --limit 10
converge runs show <run-id>
converge replay <run-id> --diff      # kayıtlı snapshot'lardan yeniden hesaplar, istek harcamaz
converge runs resume <run-id>        # kesilen run'ı current_round'dan sürdürür
converge runs cancel <run-id>        # run'ı iptal işaretler; çalışan süreç faz geçişinde exit 7 ile biter
```

`Ctrl-C` graceful shutdown'dır: çalışan run `Cancelled` (exit 7) ile biter, WAL checkpoint
edilir ve run `runs resume` ile sürdürülebilir.

## Komutlar

| Komut | Ne yapar |
|---|---|
| `converge run --task T` / `--file F` | Bir görevi portföyden geçirir; `--output`, `--format json\|text`, `--schema <JSON>`, `--task-type`, `--strategy`, `--consensus`, `--max-rounds`, `--progress` |
| `converge doctor` | Config, `api_key_env` değişkenleri, endpoint sağlığı (`/models`), Docker/host sandbox, doğrulayıcı adları, `command` yürütülebilirliği (`+x`), `profile_file` ve DB yolunu denetler (`--json`, `--skip-network`) |
| `converge replay <run-id>` | Anahtarsız (`replay_at`) karar doğrulaması; `--output` sonucu dosyaya yazar, `--diff` kayıttan farklı alanları basar |
| `converge runs list` | En yeni run'lar (id, status, başlangıç, termination, kırpılmış görev) |
| `converge runs show <run-id>` | `run_id`, `status`, `current_round`, `termination`, görev ve `result` tek JSON nesnesinde (`result` yoksa `null`) |
| `converge runs resume <run-id>` | Kesilen run'ı checkpoint'ten sürdürür |
| `converge runs cancel <run-id>` | Run'ı `cancelled` işaretler |
| `converge validate [path]` | Config'i §10 kurallarıyla denetler (varsayılan `converge.toml`) |
| `converge benchmark …` | Phase 0 karar kapısı ([`RUNBOOK.md`](RUNBOOK.md)) |
| `converge dataset --dataset D --output DIR` | Genel JSONL veri kümesini koşar: satır başına bir görev, artımlı `runs.jsonl` + `report.md`; `--limit`, `--strategy`, `--consensus`, `--resume`, `--compare --runs 3` |
| `converge profile --runs R --output DIR` | Kapı artefaktından `profiles.json` tohumlar; `--arm` (varsayılan baseline kolu) |

## Çıkış kodları (§9)

| Kod | Anlam |
|---|---|
| 0 | `Converged`, `MaxRoundsReached` |
| 1 | Genel hata (storage, provider, bilinmeyen run) |
| 2 | Config doğrulama hatası |
| 3 | `InsufficientCandidates` |
| 4 | `QualityGateFailed`, `CriticalDisagreement` |
| 5 | `BudgetExhausted`, `Timeout` |
| 6 | `ReplayUnavailable` |
| 7 | `Cancelled` |
| 8 | `ReplayMismatch` |

## Geliştirme

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/check-no-anyhow.sh          # kütüphane yüzeyinde anyhow yok (§6.3)
python3 scripts/check_tasks_terms.py     # TASKS.md terimleri DESIGN.md'de tanımlı mı
python3 scripts/check_design_symbols.py  # DESIGN uygulama notlarındaki adlar kodda var mı
```

Gerçek bir modele ihtiyaç duymayan testler `MockProvider` kullanır; benchmark koşusu,
gerçek endpoint ve `code` görevleri için Docker ister.

## Belgeler

- [`docs/architecture.md`](docs/architecture.md) — katmanlar, tur döngüsü, kayıt, iptal/timeout
- [`docs/algorithms.md`](docs/algorithms.md) — skorlar, sıralama, convergence, sentez, bütçe
- [`docs/providers.md`](docs/providers.md) — `ModelProvider`, tel biçimi, retry/idempotency
