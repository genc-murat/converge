# Algoritmalar

Bu belge tur döngüsünün karar adımlarını özetler. Tanımlar ve formüller
[`DESIGN.md`](../DESIGN.md) §3–§5'tedir; çelişki olursa DESIGN geçerlidir.

## 1. Tur döngüsü

Bir tur sırayla şunları yapar (`converge-core` → `api::Engine::drive`):

1. **Durma denetimi** — iptal, iptal edilmiş satır, run timeout.
2. **Generation** — aktif üretici sayısı kadar istek paralel; `min_successful_generations`
   sağlanınca quorum kapanır, kalan istekler iptal edilir (`LLMPhase::Generation`).
3. **Doğrulama** — etkin doğrulayıcılar (`code-compile`, `code-test`, `command`,
   `json-schema` ve `Converge::register_validator` ile kaydedilen özel doğrulayıcılar)
   her adaya `passed`/`failed`/`skipped`/`not_configured` yazar; `code-compile` +
   `code-test` birlikteyken tek `cargo test --offline` derlemesi paylaşılır.
4. **Review** — `VerifyOnly` (etkin doğrulayıcılı `Code` varsayılanı), `SingleBest` ya da
   doğrulanmış tek-kod kısa devresinde hakem adımı atlanır. Diğer turlarda her hakem yalnız
   kendi görünür kümesini sıralar ve dört kriterde puan verir (0–10). Yanıt okunamazsa
   tek `format_repair` isteği harcanır; yine okunamazsa hakem düşer. Re-eval istekleri
   `job = reeval`, sentez hakemleri (§4.7.1) istekleri `synthesis` fazında ve onarımları
   `format_repair` fazında `job = judge` ile yazılır, yani aynı modelin tur onarımıyla
   çakışmaz (§8.3).
5. **Karar** — skorlar, uzlaşı, kalite kapısı; kritik anlaşmazlıkta (ve `VerifyOnly`
   başarısız doğrulama turlarında `VALIDATION_FEEDBACK` ile) revizyon ve gerektiğinde
   `Job::Reeval` re-eval.
6. **Convergence** — tur run'ı bitiriyor mu (`Converged`, `MaxRoundsReached`,
   `BudgetExhausted`).

Tur bittikten sonra **sentez** bir kez denenir ve **fallback zinciri** gerekirse final adayı
seçer.

## 2. Modlar ve portföy

- **compact** (en çok 3 aday) ve **full** (4+ aday) değerlendirme modu aday sayısından türer; mod
  `rater_agreement` hesabını ve convergence koşullarını etkiler.
- `Adaptive` strateji `initial_models` ile başlar ve `§3.3` büyümesiyle model ekleyebilir;
  büyüme `max_models`, `max_requests`, `max_total_tokens` ve `run_timeout_seconds` içinde
  kalır; büyüme kararı `utility::growth` (ε-greedy) ile verilir. `AllModels` tüm enabled
  modelleri kullanır; `SingleBest` yalnız en yüksek `selection_utility` modelini koşar.
- Görev türüne göre varsayılan yönlendirme: etkin doğrulayıcı tanımlıyken `TaskType::Code`
  `Config::default_consensus_for` ile varsayılan olarak `VerifyOnly` kipine geçer (`P0-10`);
  doğrulayıcısız `TaskType::Generation` görevleri ise `Adaptive` altında
  `Config::default_strategy_for` ile varsayılan olarak `SingleBest` yolunu izler (açık
  `--strategy` / `--consensus` veya task dosyası seçimleri korunur).

## 3. Hakem paneli ve görünür küme

- Bir adayın havuzu enabled modeller eksi kendi üreticisidir (`reviewers::Pool`).
- Seçim deterministiktir: `U` sırası, aile tercihi, yenileme kuralları (§3.4).
- Hakem kendi adayını görmez; görünür kümenin sırası `1.0` soğuk önselden ya da önceki turun
  `consensus_score`undan gelir ve hakem başına `run_id`/tur/`reviewer_id` ile tohumlanır.
- Panel gerçekten kaç bağımsız oy taşıdığı `effective_votes` (`n_eff`) ile raporlanır.

## 4. Skorlar

| Değer | Anlam |
|---|---|
| `S_i` | Adayın bir hakemdeki ağırlıklı kriter skoru (rubric ağırlıkları; profil bazlı) |
| `W_j` | Hakem ağırlığı = `review_quality_j` (MVP'de kalibrasyon çarpanı 1.0), normalize |
| `r̄_i` | Adayın hakemler arası birleşik rank'i (0–1, düşük iyi) |
| `consensus_score_i` | `10 · (1 − r̄_i)` |
| `quality_score_i` | `S_i` değerlerinin aynı birleştirmesi; truncated aday `min(score, 5.0)` |
| `rater_agreement` | Hakemlerin birbiriyle uyumu (pairwise konkordans; compact'ta alternatif) |
| `answer_agreement` | En kalabalık benzer cevap kümesinin payı |
| `confidence_signal` | `0.4·consensus/10 + 0.3·rater_agreement + 0.3·answer_agreement` |

Birleştirme hakem sayısına göre değişir: 1 hakemde değer aynen (`insufficient_reviewers`),
2'de ağırlıklı ortalama, 3'te ağırlıklı medyan, 4+ hakemde uçlar atıldıktan sonra ağırlıklı
ortalama. `family_weight_cap` tanımlıysa aile ağırlıkları tavana çekilir ve pay
diğer ailelere dağıtılır.

Güven bandı: `confidence_signal < low_confidence_below` → `Low`, `>
high_confidence_above` → `High`, aksi halde `Medium`. Yapılandırılmışsa
`consensus.effective_votes_ratio` eşik altına düştüğünde güven bandı bir basamak düşürülür
(`High` → `Medium` → `Low`).

## 5. Sıralama ve final seçim

- Hakem sırası normalize rank'lere çevrilir; aynı rank'i paylaşan adaylar tek `RankGroup`
  olur, üretici bazında birleştirilir.
- §4.2.7 sırası: doğrulama kanıtı varsa `ValidationFirst`, yoksa `RankFirst`.
- Final seçim sırasıyla kapıdan ve validator'dan geçen adayı alır (`Fallback`), hiçbiri
  geçmezse en yüksek `quality_score`lu aday `BestCandidate` olur.

## 6. Kalite kapısı

`quality_score_final >= minimum_quality_score` mutlak kapıdır ve eşiği içerir. Vetoda run
başarısız sayılmaz: `final_source = BestCandidate`, `Low` band, `quality_gate_failed` bayrağı
ve `QualityGateFailed` termination (exit 4).

## 7. Revizyon ve re-eval

`rater_agreement < critical_disagreement_below` olan (ve eklenecek hakem kalmayan) turda
her aktif aday için tek revizyon geçişi açılır (`§4.5`); yeni aday `parent_id` ile
bağlanır. Kısmi revizyonda yalnız revize edilen adayları görmüş hakemler `Job::Reeval` ile
yeniden sorulur, değişmeyen adayların tur içi değerlendirme puanları korunur. `VerifyOnly`
kipinde ise tüm adaylar doğrulamadan kalıp `round < max_rounds` sağlandığında hakem
puanı olmadan yalnız `VALIDATION_FEEDBACK` ile doğrudan onarım revizyonu çalışır.
Revizyon başarısız olursa `revision_failed` bayrağı atılır.

## 8. Convergence

Tur sonunda (`convergence::stop`), sırayla:

1. **Converged** — üretici `RankGroup` zinciri önceki turla birebir aynı (compact modda ek
   olarak en iyi adayın `quality_score` farkı `min_score_gap`ten küçük ve
   `rater_agreement ≥ reviewer_add_below`); ayrıca `consensus.early_stop_agreement`
   tanımlıysa Tur 1'de kalite, fark ve uyum eşikleri sağlandığında erken yakınsama uygulanır.
   `VerifyOnly` kipinde geçerli aday çıktığında veya doğrulama gerekmediğinde `Converged` döner.
2. **MaxRoundsReached** — `max_rounds` doldu (başarısız `VerifyOnly` onarımları dahil).
3. **BudgetExhausted** — `max_requests` ya da `max_total_tokens` doldu.

`CriticalDisagreement`, `Timeout` ve `QualityGateFailed` kendi kurallarından gelir.

## 9. Sentez (§4.7.1)

Yalnız `Hybrid` modda ve durma kararından sonra **tam bir kez** (`consensus.synthesis_max_quality_gap`
ile #1 aday kalite eşiğini aşıp #2'yi bu farktan fazla geçtiğinde ya da doğrulamalı kodda
tek geçen aday bulunduğunda sentez atlanır):

- Sentezleyici, `C1`/`C2`'nin sahibi olmayan en yüksek `U`'lu üreticidir; hakemler `min(3,
  a−1)` tanedir ve `C1`/`C2` sahipleri zorunlu seçilir (çift kapsama).
- Her hakem yalnız gördüğü çiftleri kıyaslar: `win_rate(S, C1)` ve `win_rate(S, C2)`.
  `v < 2` olan çiftte eşik 1.0'a çıkar ve `synthesis_single_vote` atılır.
- Kabul: iki çiftte de eşik sağlanır → final `S`, `final_source = Synthesis`,
  `consensus_score = 10·(win_rate(S,C1) + win_rate(S,C2))/2`. Red: `synthesis_rejected` (ya
  da `insufficient_synthesis_pairs`) ve fallback zinciri.
- `RankOnly` hiç sentez isteği harcamaz.

## 10. Bütçe ve süre

- İstek tabanı: `4·m_eff·max_rounds + 1 + min(3, m_eff−1)`; önerilen değer taban + 20 rezerv.
  Sentez hakemleri için taban `min(3, m_eff−1)`, fiili sayı `min(3, a−1)`.
- Retry, format-repair ve ek hakem istekleri de `max_requests`'ten düşer; rezerv tükendiğinde
  adaptive büyüme durur ve `budget_exhausted` bayrağı atılır (termination değişmez).
- Token tahmini: varsayılan `ConservativeByteEstimator`
  (`est_tokens(text) = ceil(utf8_byte_len / 3) + 8`, mesaj başına; prompt'a 16 eklenir)
  veya `Converge::set_token_estimator` ile bağlanabilen `SubwordHeuristicEstimator`
  kullanılır. `est_prompt + max_output_tokens > context_window` ise `max_output_tokens`
  düşürülür, `< 256` kalırsa `context_overflow`.
- `max_total_tokens` aşımı ancak yanıttan sonra kesinleşir; run `BudgetExhausted` ile biter.
- `run_timeout_seconds` tüm run içindir ve faz geçişlerinde okunur; aşılırsa `Timeout`
  (exit 5). 600 s varsayılanı ölçülen profilde ~9 dalga demektir (bkz. DESIGN §3.6 `P6-03`
  notu); istek gecikmesi ~65 s'yi aşarsa 3 turluk bir run süreye takılır.

## 11. Determinizm

`seed` ve `temperature` config'ten gelir; hakem permütasyonu, nonce ve ε-greedy seçim
`StdRng::seed_from_u64` ile türetilir, yani aynı girdi aynı kararı verir. `replay` bu yüzden
kayıtlı yanıtlarla aynı sonucu üretmek zorundadır; üretmiyorsa hata exit 8'dir.
