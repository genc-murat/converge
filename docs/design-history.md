# Converge — Tasarım Değişiklik Günlüğü (v1.0 → v1.3.26)

### v1.0 → v1.1 (özet)

| # | Sorun | Çözüm |
|---|---|---|
| 1 | Sentez çıktısı doğrulanmıyordu | Sentez hakem turundan geçer; düşük skorda selection fallback |
| 2 | Tek `agreement_level` iki şeyi karıştırıyordu | `rater_agreement` ve `answer_agreement` ayrıldı |
| 3 | Hakem ağırlığında `Reliability` ve kırılgan toplama | Ağırlık `review_quality` tabanlı; trimmed mean/median + ranking |
| 4 | Bütçe varsayılanları tur maliyetine yetmiyordu | Tur maliyet modeli, `max_requests = 60` (v1.3.1'de **59**'a düzeltildi; §3.6 tablosu 59/72) |
| 5 | Struct/TOML/JSON şemaları uyumsuzdu | Tek şema: `family`, `context_window`, `max_requests`, `parent_id`, `finish_reason` |
| 6 | Kök `examples/` ve `tests/` çalışmazdı | Crate altına taşındı; MVP için 4 crate |
| 7 | Ollama bağlam kırpılması, model bazlı semaphore | Native Ollama provider, `context_window`, endpoint bazlı concurrency |
| 8 | Benchmark son aşamadaydı | Benchmark Phase 2'ye alındı; eşit bütçeli baseline'lar |

### v1.1 → v1.2 (özet)

| # | Bulgu | Çözüm |
|---|---|---|
| 1 | Belge 4.4'te bitiyordu | Tek şema, crate listesi, TOML, persistence, benchmark yazıldı |
| 2 | Ranking + trimmed mean tanımsızdı | Rank tabanlı skorlama matematiği tanımlandı |
| 3 | Quorum iptali "en az 2 hakem" kuralını bozabiliyordu | Hakem garantisi politikası |
| 4 | Prompt injection savunmaları kaybolmuştu | Savunmalar + strict JSON parse stratejisi geri eklendi |
| 5 | `finish_reason == "length"` politikası yoktu | Yarım cevap politikası; kodda derleyici elemesi |
| 6 | Güven bandı eşikleri tanımsızdı | Band eşikleri + `reviewer_pool_exhausted` |
| 7 | EMA soğuk başlangıçta donuktu | Prior + sanal gözlem + zayıf sinyal |
| 8 | Replay sınırı belirsizdi | Replay = karar katmanının yeniden hesabı |
| 9 | anyhow/thiserror ve sqlx modu kararsızdı | Karara bağlandı |
| 10 | Bütçe hesabı ve eşit bütçe tanımı yoktu | Açık hesap; eşit token + eşit istek tavanı |

### v1.2 → v1.3 (korunan düzeltmeler)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Kendall W, farklı aday setlerini sıralayan hakemlerle hesaplanamaz | Pairwise konkordans (full mod) + puan tabanlı uyum (compact mod); turlar arası tau-b yalnızca teşhis | 4.3, 5 |
| 2 | `minimum_quality_score` kapısı rank ölçeğinde çalışamaz | Kalite kapısı mutlak rubric skoruna **veto**; `quality_score` çıktıya eklendi; sonuç yolu tanımlandı | 4.2, 5, 7.6 |
| 3 | 3 modelde rank sinyali ikili (binary) dejenerasyon | Compact/full mod **fiili aday sayısına** bağlandı; n=2'de mutlak puan tie-breaker; ≥4 aday önerisi | 3.4, 4.2 |
| 4 | Sentez karşılaştırma ölçeği tanımsız | Ayrık pairwise karşılaştırma + win-rate kabulü; ortak set varsayımı kaldırıldı | 4.7 |
| 5 | `CalibrationFactor` tanımsız; `review_quality` doğrulamasız görevlerde donuk | MVP'de 1.0 sabit; altın görev kaynağı = Phase 2 benchmark; `uncalibrated_reviewers` bayrağı | 3.1, 4.2 |
| 6 | Sentez bütçesi "3 değerlendirme" 3 modelle imkânsız | Değerlendirme sayısı `min(3, m−1)`; bütçe formüle bağlandı | 3.6, 10 |
| 7 | `reviewer_pool_exhausted` varsayılan config'de her run atılıyordu | Bayrak yalnızca fiilen karşılanamayan ihtiyaçta; compact modda `high` band mümkün | 3.4, 4.6 |
| 8 | Quorum, review fazında hakem garantisiyle çelişiyordu | Quorum yalnızca generation fazında | 3.5, 8.3 |
| 9 | Doğrulama kuralları sabit 3-model varsayımına gömülüydü | Formül tabanlı doğrulama; `minimum_reviewers >= 2`; `enabled >= 3` | 10 |
| 10 | Fallback hedefi doğrulamadan geçemeyebilirdi | Doğrulanmış adaya fallback; tümü başarısızsa `low` + `validation_failed` | 4.7 |
| 11 | Reviewer seçim havuzu genişleme kuralı yoktu | Deterministik seçim + `reviewer_pool_exhausted` | 3.4 |
| 12 | Hakem yenileme kararı deterministik değildi | Deterministik aday sırası; `reviewer_replaced` olayı | 3.5 |
| 13 | Sentez reddi "selection fallback" ile çelişiyordu | Ret → `synthesis_rejected`; fallback zinciri ile aynı yola bağlandı | 4.7 |
| 14 | `NotConfigured` güven bandı etkisi belirsizdi | V=0.5; `high` bandını tek başına engellemez | 4.6 |
| 15 | Örnek JSON ile confidence formülü uyuşmuyordu | Örnek değerler formülle uyumlu hale getirildi | 4.8 |
| 16 | `max_models` ve benzeri anahtarlar kullanılmıyordu | Kullanım tanımlandı veya anahtar kaldırıldı | 3.4, 10 |

### v1.3 → v1.3.1 (kapanış düzeltmeleri)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Bütçe tablosu (m=3: 60) ile formül (59) çelişiyordu | Tek formül; tablo 59/72; rezerv 20; doğrulama alt sınırı `max_rounds`'u içeriyor | 3.6, 10 |
| 2 | `max_requests` doğrulama alt sınırı tek turu geçerli sayıyordu | Alt sınır `4·m·max_rounds + 1 + min(3, m−1)` | 10 |
| 3 | Kalite kapısı veto sonrası sonuç tanımsızdı | `QualityGateFailed`; en iyi aday `low` + `quality_gate_failed`; run `Failed` değil, sonuç döner | 4.2, 4.6, 5, 7.6 |
| 4 | Quorum (m=3'te 2) "en az 3 model" garantisini bozuyordu | `min_successful_generations = 3`; quorum altında run `InsufficientCandidates` | 3.4, 3.5, 7.7 |
| 5 | `max_tokens` iki farklı anlam taşıyordu | `max_total_tokens: u64` (run toplamı) ve `max_output_tokens: u32` (istek) | 7.2, 8.1, 8.2 |
| 6 | `Vec<Uuid>` sıralaması beraberlik taşıyamıyordu | `Vec<RankGroup>`; eşit rank grubu; average-rank normalizasyonu | 4.2, 7.5 |
| 7 | `tau-b = 1` beraberlikte yanlış durdurma koşuluydu | Convergence "kök ata eşlemeli rank grupları birebir aynı"; tau-b yalnızca teşhis | 5 |
| 8 | `min_rank_gap = 0.1` normalize rank ölçeğinde anlamsızdı | `min_score_gap = 0.5` (0-10 puan); sentezde win-rate kullanılır | 4.7, 5, 10 |
| 9 | `rater_agreement` tanımsız (`0/0`) olabiliyordu | `Option` yerine 0.5 fallback + `insufficient_agreement_data`; confidence yeniden ağırlıklandırılır | 4.3, 4.6 |
| 10 | `answer_agreement` skaleri tanımsızdı | Küme payına dayalı pairwise formül; aile başına tek oy | 4.3 |
| 11 | Sentez "tek birleşik set" ile alt set çelişiyordu | Ayrık pairwise win-rate; ortak set yok | 4.7 |
| 12 | Nihai metriklerin referans adayı belirsizdi | `final_candidate_id`; `consensus_score`/`quality_score` final adaya ait | 4.7, 4.8, 7.6 |
| 13 | Replay için config snapshot'ı yoktu | `config_snapshot`, `prompt_template_snapshot`, `rubric_snapshot`, `temperature`, `seed` | 7.7, 11.1, 11.5 |
| 14 | Reviewer başlangıç seçimi ve aile tavanı tanımsızdı | Deterministik seçim; `family_weight_cap = 0.60`; `max_reviewers` etkin | 3.4, 4.2 |
| 15 | `Validator` trait'i, `ValidationCheck` ve config yoktu | Trait + tipler + `[validators]`; MVP'de built-in, registration v0.2 | 4.4, 7.8, 8.4, 10 |
| 16 | Eksik tipler/bağımlılıklar ve `Task::new` yoktu | `FinalSource`, `ConfidenceBand`, `ProviderHealth`, `ProviderCapabilities`, `ConvergeError`, `ProviderError`, `toml`, `async-trait`, `Task::new` | 6.4, 7, 13 |
| 17 | Truncate cevap "her zaman önde" rank matematiğiyle çelişiyordu | "Eşitlikte önde" kuralı; otomatik önde sıralama yok | 4.4 |
| 18 | `ExecutionBudget` ile TOML `[budget]` farklı şemaydı | `[budget]` tüm alanları taşır; `BudgetOverrides` alan bazlı merge | 7.1, 7.2, 10 |
| 19 | Endpoint/model concurrency çelişkisi vardı | Endpoint limiti = o endpoint'teki modellerin `max_concurrency` minimumu; global ile min | 8.3 |
| 20 | Timeout ve retry bütçeye bağlı değildi | `connect/request/run` timeout ayrı; retry `max_requests`'ten düşer | 8.3, 12 |
| 21 | Injection delimiter'ı kaçışsızdı | Her istekte rastgele nonce; aday içeriğinde escape; critique/synthesis de untrusted | 4.7, 12 |
| 22 | `resolver = "2"` edition 2024 ile tutarsızdı | `resolver = "3"` | 6.3 |

### v1.3.1 → v1.3.2 (bağımsız denetim kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Tur döngüsünde aktif aday setinin bileşimi tanımsızdı | Tur = bağımsız tekrar örnekleme; aktif set yalnızca o turun adayları; turlar arası eşleme üretici model üzerinden | 4.5, 5 |
| 2 | Sentezleyici ve sentez hakem seçimi tanımsızdı | Sentezleyici = C1/C2 sahibi olmayan en yüksek `U`'lu üretici; sentezleyici sentez hakemi olamaz | 4.7 |
| 3 | `m > 4`'te görünür 3'lü setin seçimi tanımsızdı | Deterministik seçim: önceki tur `consensus_score` azalan (ilk tur `U` azalan), eşitlikte `candidate_id` | 3.4 |
| 4 | "Low ile dur" için `TerminationReason` yoktu; `critical_disagreement` bayrağı ölüydü | `CriticalDisagreement` varyantı + `Flag::CriticalDisagreement`; `Completed` + `Low` band | 5, 7.6, 7.7, 9 |
| 5 | `TokenUsage = None` bütçe muhasebesi tanımsızdı | `None` = 0 sayılır + `token_usage_unavailable` bayrağı; istek tavanı her koşulda uygulanır (v1.3.3'te tahmin tabanlı muhasebe ile değiştirildi) | 3.6, 7.4 |
| 6 | `RunState.current_round` kalıcı değil, resume turu bilinmiyordu | `runs.current_round` sütunu; tur sonu checkpoint | 7.7, 11.1 |
| 7 | Validator yokken Code `answer_agreement` tanımsızdı | Code, validator yapılandırılmamışsa Diğer kuralına (Jaccard) düşer | 4.3.2 |
| 8 | Sentez zamanlaması belirsizdi | Sentez yalnızca durma kararı anında bir kez denenir | 4.7 |
| 9 | Rubric profil ağırlıkları ile tek TOML ağırlık seti çelişiyordu | `[consensus]` ağırlıkları config override; tanımlıysa profili ezer | 4.1, 10 |
| 10 | Compact convergence Δ'nın referansı tanımsızdı | Δ, aynı üretici modelin turlar arası skor farkı | 5 |
| 11 | `tasks`/`results` tabloları ve `Evaluation.id` eksikti | Tablolar eklendi; `Evaluation.id` alanı eklendi | 7.5, 11.1 |
| 12 | Config bölüm struct'ları tanımlanmamıştı | §7.9 Config tipleri eklendi | 7.9 |
| 13 | Exit kod tablosu `MaxRoundsReached` ve storage/provider hatalarını kapsamıyordu | Kod 0 kapsamı netleştirildi; storage/provider = 1 | 9 |
| 14 | 3-4B modellerde strict JSON kırılgan | `structured_output` capability → guided decoding; toleranslı ön-parse + tek repair | 8.4, 12.2 |
| 15 | 300 s run timeout gerçekçi değil (~160-260 s taban maliyet) | Varsayılan 600 s | 3.6, 10, 14.3 |
| 16 | `min_score_gap = 0.5` skor yığılmasında gürültülü | Skor dağılım metrikleri eklendi; eşik izlenir | 4.2.5, 14.2 |
| 17 | Örnek JSON `candidate-1` Uuid şemasıyla çelişiyordu | Örnekler Uuid biçimine çekildi | 4.8 |
| 18 | `context_overflow` event'i yoktu; flag-event ilişkisi belirsizdi | Event eklendi; flag'ler sonuç raporunda yaşar kuralı yazıldı | 11.2 |
| 19 | `final_answer` adlandırma tutarsızdı | `answer` olarak birleştirildi | 14.2 |
| 20 | `ConsensusMode` ile full/compact "mod" ad çakışması | Full/compact "değerlendirme modu" olarak ayrıştırıldı | 3.4 |
| 21 | `dirs`/`shellexpand` bağımlılık tablosunda yoktu; "sqlite özelliği" belirsizdi | Tabloya eklendi; "sqlite depolama modülü" olarak netleştirildi | 6.4, 10 |
| 22 | Quorum iptalinin bütçe etkisi tanımsızdı | İptal istekler `max_requests`'ten düşülmez | 3.6, 8.3 |
| 23 | Jaccard 0.85 tek eşiği üretim görevlerinde katı | Eşik task_type bazlı: 0.85 (Code), 0.60 (üretimsel tipler) | 4.3.2 |
| 24 | Sabit aday sunum sırası konum yanlılığı yaratır | Hakem başına seed'den türetilen deterministik permütasyon | 3.4 |
| 25 | Örnek config ek hakem mekanizmasını ölü yapıyordu (etkin hakem = 2) | TOML yorumu ile etkin tavan açıkça gösterildi | 10 |
| 26 | `budget_exhausted` flag'i kullanım yeri yoktu | Rezerv bitince sonuç dönen run'da işaretlenir | 3.6, 7.6 |
| 27 | Bonus birikimi (`B`) seri bozulunca tanımsızdı | Birikmiş `B` korunur; yalnızca yeni gözlem durur | 3.1 |
| 28 | Sentez kabulü `consensus_score`'u düşürebiliyordu | Davranış tasarım gereği olarak belgelendi; mutlak koruma kalite kapısında | 4.7 |
| 29 | Hakem `confidence` öz-bildirim riski belgesizdi | Yalnızca ek hakem tetikler; kalibrasyon MVP dışı, benchmark'ta izlenir | 3.4, 14.2 |

### v1.3.2 → v1.3.3 (P0 kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Epsilon-greedy, nonce ve permütasyon için RNG; `config_hash` için kararlı hash bağımlılığı yoktu | `rand` + `sha2`; kanonik JSON hash kuralı | 6.4, 7.7, 18 |
| 2 | Örnek skorlar tanımlı aritmetikle üretilemiyordu (`8.7`, `0.84`) | Örnekler ulaşılabilir değerlere çekildi (`8.75`, `0.8333`; §4.6 örneği v1.3.7'de düzeltildi); niceleme kuralı yazıldı | 4.6, 4.8 |
| 3 | `Strategy::AllModels` ve `ConsensusMode::RankOnly` semantiksizdi | §3.7 tanımı; sentez atlama, `m_eff`, çalışma anı bütçe kapısı | 3.7, 4.7, 5, 7.1, 10 |
| 4 | Prompt şablonları hiç tanımlı değildi | Dört şablon + strict JSON sözleşmesi + sürüm/snapshot kuralı | 4.9 |
| 5 | Prompt token'ı istek öncesi bilinemiyordu; `TokenUsage::None` bütçeyi atlatıyordu | `est_tokens` tahmini, ön kontrol, tahminle muhasebe | 3.6, 7.4, 8.2 |
| 6 | `tasks`/`results` şeması veri modelini taşımıyordu | `tasks.budget`, `results.selected_candidates`, `results.unresolved_issues` | 11.1 |
| 7 | CLI'de `replay` yoktu; exit 6/8 erişilemezdi | `converge replay` komutu + çıkış semantiği | 9, 11.5 |
| 8 | `max_requests` doğrulaması `all_models` için yetersizdi | Doğrulama kuralları 21–22 | 10 |

### v1.3.3 → v1.3.4 (P1 kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `V` hem oran hem "`validation_failed` → 0" olarak tanımlıydı; `Skipped` durumu yoktu | `V = P/(P+F+E)`, `ValidationState::Skipped`, `Failed → Low` ayrımı; validator zamanlaması | 4.6, 7.6, 7.8 |
| 2 | `m` üç farklı anlamda kullanılıyordu | `m0`, `m_eff`, `a` notasyonu; bütçe `m_eff`, sentez `a` üzerinden | 3.6, 4.5, 4.7, 5 |
| 3 | Adaptif büyümenin tetikleyicisi yoktu; 20 isteklik rezerv `max_models`'ı fiilen sınırlıyordu | Deterministik büyüme kuralı + açık rezerv hesabı; `model_added` | 3.3, 11.2 |
| 4 | Full mod convergence görünür set farkıyla tanımsızdı | Toplulaştırılmış üretici sıralaması; hakem bazlı çapraz tur karşılaştırması yok | 5 |
| 5 | Compact `min_score_gap` niceleme nedeniyle fiilen "tam eşitlik"ti | Δ `quality_score` üzerinden; eşik eşdeğerlikleri | 4.2.5, 5 |
| 6 | Revision'ın ne zaman çalıştığı çelişkiliydi | Yalnızca kritik anlaşmazlık yolu; re-eval koşullu | 3.6, 4.5 |
| 7 | Tek ailede aile tavanı ve `answer_agreement` yanıltıcıydı | Cap atlanır + `reviewer_diversity_limited`; `answer_agreement_degenerate` | 3.4, 4.2.3, 4.3.2 |
| 8 | Sentez `a = 3`'te tek oyla kabul ediliyordu | `synthesis_single_vote` + `win_rate = 1.0` şartı | 4.7 |
| 9 | `unresolved_issues` hiç üretilmiyordu | Deterministik üretim kuralı | 4.8 |
| 10 | `config_snapshot`'ın efektif bütçeyi içerip içermediği belirsizdi | Efektif config tanımı (TOML + Task + CLI) | 7.7, 11.1, 11.5 |

### v1.3.4 → v1.3.5 (P2 kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `deny_unknown_fields` yalnızca `Config`'te gösteriliyordu | Tüm bölüm struct'larına eklendi (Model, Validator dahil) | 7.3, 7.8, 7.9 |
| 2 | `huggingface` provider MVP config'inde kabul ediliyordu | Doğrulama kuralı 23: MVP'de reddedilir (exit 2) | 7.3, 10 |
| 3 | Tek hakem indirimi §4.2.4 ve §4.6'da iki kez sayılıyordu | §4.2.4 yalnızca bayrak; indirim §4.6'da bir kez | 4.2.4, 4.6 |
| 4 | Test 5 "3 modelden biri yavaş, 3 başarılı" kendi içinde çelişkiliydi | m=4 quorum iptali senaryosu + yeni test 31 (m=3 bekleme) | 14.1 |
| 5 | Classification profilinde truncation cezası tanımsızdı | Profil bağımsız `quality_score = min(quality_score, 5.0)` | 4.4 |
| 6 | `CriticalDisagreement` exit 0, `QualityGateFailed` exit 4 idi (ikisi de `Low`) | İkisi de exit 4; tablo ve test 32 | 9, 14.1 |

### v1.3.5 → v1.3.6 (truncation kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §4.4'teki "truncated aday elenir" ifadesi, §4.2.6'daki "en iyi aday `Low` bandla döner" ve §4.7.2 fallback yoluyla çelişiyordu | Truncation **eleme değil, kalite tavanı** olarak tanımlandı; final seçimi tek kurala bağlandı; test 33 eklendi | 4.2.6, 4.4, 4.7.2, 14.1 |

### v1.3.6 → v1.3.7 (taze denetim)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §4.6 örneği (`8.889`, `1/18` adım) tanımlı aritmetikle üretilemiyordu | Örnek `10.0` / `0.80` ile değiştirildi; adım iddiası kaldırıldı | 4.6 |
| 2 | §5 "`quality_score` 0.025 adımlarla" ve "consensus 2.5 adımlar" iddiaları yanlıştı | Tam sayı rubric adımları (0.5/1.0) yazıldı; sayısal niceleme iddiası kaldırıldı | 5, 14.1 |
| 3 | `structured_output` guided JSON revision/synthesis'e de uygulanıyordu; §4.9 kural 5 onlarla çelişiyordu | Yalnızca `review` JSON; revision/synthesis düz metin | 4.7.3, 4.9, 8.4, 12.2 |
| 4 | `ModelConfig.name` zorunluydu, TOML örneklerinde yoktu | `#[serde(default)]`; boşsa `id` kullanılır | 7.3 |
| 5 | `token_usage_unavailable` "adaya" yazılıyordu; `Candidate`'ta flags alanı yok | Run sonucunun `flags` listesine taşındı | 3.6, 7.4 |
| 6 | `m_eff` tanımı Adaptive'ı `m0`'a sabitliyordu | `m0`'dan başlar, §3.3 büyümesiyle artar | 3.6 |
| 7 | Replay determinizmi kod sürümünü atlıyordu | §11.5 kural 4'e eklendi | 11.5 |
| 8 | §7.9'daki `(kural 20)` atfı yanlıştı; §8.3 `max_retries` sabit yazıyordu; test 33 quorum'la çelişiyordu | Atıf kaldırıldı; config değeri yazıldı; test 3 adaylı senaryoya çekildi | 7.9, 8.3, 14.1 |

### v1.3.7 → v1.3.8 (şema kapanışı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §7.8 "her adayın sonucu adayla birlikte saklanır" diyordu; `Candidate` ve `candidates` tablosunda doğrulama alanı yoktu | `Candidate.validation: Option<ValidationStatus>` + `candidates.validation` JSON sütunu; replay girdisine eklendi | 7.4, 7.8, 11.1, 11.5 |
| 2 | Classification 2 kriterliydi ama `ScoreEntry`/`Evaluation` 4 alan zorunlu tutuyordu | Dört alan da kaydedilir; Classification'da completeness/practicality ağırlığı 0, `S_i` yalnızca correctness/reasoning | 4.1, 7.5, 14.1 |

### v1.3.8 → v1.3.9 (denetim doğrulaması)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §5'teki "en az 0.5 puanlık adım" 5 hakemli compact modda yanlıştı (adım 1/3) | Adım aralığı 1/3–1.0 olarak yazıldı | 5 |
| 2 | Classification'ın 2/3–1/3 kuralı, config override'ın "tüm profillere uygulanır" ifadesiyle çelişiyordu | Override yalnızca dört kriterli profillere uygulanır | 4.1 |
| 3 | `Config` alanlarındaki `#[serde(default)]` için bölüm tiplerinin `Default` uyguladığı yazmıyordu | §7.9 notuna eklendi | 7.9 |

### v1.3.9 → v1.3.10 (P1/P0/P2 + taze göz denetimi)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Quorum iptali muhasebesi §7.2/§8.3 arasında farklı | `max_requests` tek istisnası + token tarafı tanımlandı | 7.2, 8.3 |
| 2 | Sentezde (S,C1)/(S,C2) çift kapsama garantisi yoktu | C1/C2 sahipleri zorunlu hakem | 4.7.1 |
| 3 | Kısmi bölüm parse davranışı belirsizdi | `Default` yalnızca bölüm yokken; Option hariç | 7.9 |
| 4 | `Evaluation`/`ScoreEntry` ikiliği ve confidence çiftliği | Tel/kalıcı ayrımı + tek kaynak confidence | 7.5 |
| 5 | `C_i`/`L` veri kaynağı tanımsızdı | Ortalama `latency_ms` / `cost_i` formülü, run-içi pencere | 3.2 |
| 6 | `GenerationRequest.model`'ın hangi adı taşıdığı belirsizdi | İstek alanı `model` (tel adı), değeri `ModelConfig.model_name`; `id → model_name → request.model` (v1.3.23'te §8.1 **Adlandırma kuralı** olarak tek kurala bağlandı) | 8.1 |
| 7 | CLI cancel mekanizması yoktu | `runs.status` poll + `CancellationToken`; persistence kapalıysa yok | 9 |
| 8 | Flag-event listeleri uyumsuzdu | 8 hem/hem + 9 flag-only + 1 termination-only = 18 | 11.2 |
| 9 | §5 adım tablosu tam-sayı varsayımına dayanıyordu | Ağırlıklı `S_i` adımı (0.05); `<0.5` tam eşitlik gerektirmez | 5 |
| 10 | §4.8 örneği `quality_score=8.4` ulaşılabilirliği sorgulandı | Değer 8.0; medyan ağırlıklı `S_i`'dir, tam sayı değil | 4.8 |
| 11 | Görünür set seçiminde en dipteki aday aç kalıyordu; örnek yanlıştı | Rotasyon adayı (dış havuzdan); "5 adaydan 3'ü" | 3.4 |
| 12 | `llm_requests`'te model/tur, `runs`'ta kod sürümü yoktu | `model_id`, `round`, `code_version` eklendi | 11.1, 11.5 |
| 13 | Retry `UNIQUE(idempotency_key)`'i ihlal ediyordu | Retry satırı UPDATE eder; `retry_attempted` event'i | 8.3, 11.2 |
| 14 | Örnek config `max_models=5`, 3 model | `max_models=3` + kural 7 (`<= enabled_models`) | 10 |
| 15 | Full mod convergence pratikte ulaşılamaz görünüyordu | `MaxRoundsReached` yaygın sonuç olarak belgelendi | 5 |
| 16 | `V` yüksekken `Low` band yanıltıcıydı | Raporlanan puan vs. band sertliği ayrımı | 4.6 |
| 17 | Sentez `>=0.5` eşiğinin gerekçesi yoktu | "Daha kötü olmamalı" kuralı belgelendi | 4.7.1 |
| 18 | Built-in validator tanımı yoktu | `code-compile`: `cargo check`, container sabit image | 7.8 |
| 19 | Güvenlik boşlukları (DNS rebinding, http, maskeleme) | Config yüklemesinde private adres denetimi + userinfo reddi; istek-öncesi tekrar doğrulama ve maskeleme MVP kapsamı dışı | 10, 11.1 |
| 20 | Profil veri modeli yoktu | `ModelProfile` + alan-başı sayaçlar + `B` alanı | 3.1 |
| 21 | Test kapsama eksikleri | Testler 35–45 eklendi | 14.1 |
| 22 | Büyüme örneği 4m/round varsayıyordu (R1) | Üst-sınır (revision yalnızca kritik yolda) açıklandı | 3.3 |
| 23 | Replay kural 4/5 tekrarı (R2) | Tek kuralda birleştirildi | 11.5 |
| 24 | `cost_i`/`latency_i` penceresi tanımsızdı (R3) | Run-içi ortalama; profil kalıcılığı altın görevle | 3.2 |
| 25 | Rotasyon tekrar/küçülme ve başarısız üretici (R4) | Dış-havuz rotasyonu; başarısız üretici indeks dışı | 3.4 |
| 26 | Persistence kapalıysa cancel tanımsızdı (R5) | `runs cancel` çalışmaz; `CancellationToken` (SIGINT) | 9 |
| 27 | Format-repair retry sayılır mıydı (R6) | Ayrı mantıksal istek, kendi satırı, event yok | 8.3 |
| 28 | Kısmi bölümde `Option` istisnası (R7) | `None` alanlar profil değerini korur (alan bazlı merge) | 7.9, 4.1 |

### v1.3.10 → v1.3.11 (doğrulama-öncelikli final seçimi)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Final seçim her koşulda rank sırasına bağlıydı; harici doğrulama yalnızca bir veto ve 0.3 ağırlıklı bant girdisiydi | Yeni `§4.2.7`: validator kanıtı varsa seçim **doğrulama-öncelikli** (kapı → `ValidationState` → `V` → `quality_score` → `r̄` → `candidate_id`); rank yalnızca eşitlik bozucu | 4.2.7 |
| 2 | "Ranking birincil sinyaldir" ilkesi doğrulama-öncelikli seçimle çelişiyordu | İlke 1 yeniden yazıldı: harici doğrulama varsa o belirler | 2 |
| 3 | `RankFirst`/`ValidationFirst` mod ayrımı tanımsızdı | `validation_evidence = ∃ aday: Passed/Failed`; `Skipped`/`None` kanıt sayılmaz → `RankFirst`'e düşer | 4.2.7 |
| 4 | Modun saklanması şema değişikliği gerektiriyordu | Mod `candidates.validation`'dan türetilir; replay aynı modu üretir, şema değişmez | 4.2.7, 11.5 |
| 5 | Kapı başarısızlığında "en yüksek `quality_score`" seçimi yeni sırayla çelişiyordu | §4.2.7 sırasında en üstteki aday | 4.2.6 |
| 6 | §4.4 "rank birincil sinyaldir" ifadesi çelişiyordu | Mod ayrımına bağlandı | 4.4 |
| 7 | `RankOnly` / fallback / `C1` seçimi sabit rank sırası kullanıyordu | Hepsi §4.2.7'ye bağlandı | 3.7, 4.7.2 |
| 8 | Gerekçe belgelenmemişti | Kohli (2026) `n_eff = 2.18` + LEVER (ICML 2023, %6.6–17.3; GSM8K 72.1→84.1) | 4.2.7 |
| 9 | Convergence koşulu seçim ölçütü sanılabiliyordu | `ValidationFirst` altında yalnızca bütçe durdurma sezgiseli | 5 |
| 10 | Sentez çiftinin moddan etkilenip etkilenmediği belirsizdi | `C1`/`C2` her iki modda `consensus_score`; doğrulama-farkında çift v0.2 | 4.7.1 |
| 11 | Test kapsamı yoktu | Testler 46–48 | 14.1 |

### v1.3.11 → v1.3.12 (literatür dayanağı + `n_eff` + aile varsayımı düzeltmesi)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Tasarım kararlarının ampirik dayanağı belgede yoktu | **§20 İlgili literatür ve ampirik dayanak** (yalnızca birincil kaynaktan doğrulanmış üç çalışma + kapsam kuralı + "yapılmayan iddialar") | 20 |
| 2 | `family_weight_cap = 0.60` "aynı aile aynı hatayı yapar" varsayımına dayanıyordu; ölçüm bunu desteklemiyor (aynı aile φ ≈ 0.44, aileler arası φ ≈ 0.39; en korelasyonlu üç çift aileler arası) | Cap **opt-in**, varsayılan **kapalı**; `Option<f64>` | 4.2.3, 7.9, 10 |
| 3 | `minimum_model_diversity` bağımsızlık garantisi gibi okunuyordu | Portföy sezgiseli olarak yeniden etiketlendi; bağımsızlık `n_eff` ile ölçülür | 3.3, 3.4 |
| 4 | Panelin etkin bağımsızlığı hiç ölçülmüyordu | **§4.3.3 `n_eff`** (Kish): `n_eff = n / (1 + (n−1)·ρ̄)`, `ρ̄` doğrulama proxy etiketlerinden; kanıt yoksa `null` | 4.3.3 |
| 5 | `n_eff` bir karar kuralına sessizce sızabilirdi | MVP'de **yalnızca telemetri**: eşik/band/seçim değiştirmez | 4.3.3, 14.2 |
| 6 | "Tek aile" ve "aynı aile" testleri eski varsayımı kodluyordu | Test 7 ve 28 güncellendi; test 49–50 eklendi | 14.1 |
| 7 | `reviewer_diversity_limited` bayrağının indirim olup olmadığı belirsizdi | Bilgilendirici olduğu açıkça yazıldı | 3.4, 4.6 |

### v1.3.12 → v1.3.13 (Phase 0 ölçüm kapısı)

| # | Boşluk | Çözüm | Bölüm |
|---|---|---|---|
| 1 | "n_eff ölçülür" deniyordu ama hangi deneyle, hangi eşikle, ne olursa ne yapılacağı yazmıyordu | **§15.1 Phase 0 karar kapısı**: bağlayıcı deney tanımı | 15.1 |
| 2 | "Panel mi tek model mi" sorusu "review katmanı mı örnek sayısı mı" sorusundan ayrılmıyordu | Dört kol A–D; **Kol C** (`panel-verify-only`) review katmanını izole eder | 15.1.2 |
| 3 | Bütçe eşitlemesi tek boyuttaydı | İki eşitleme ayrıldı: eşit **generation** (mekanizma) ve eşit **toplam istek** (ürün) | 15.1.3 |
| 4 | Kazanç eşiği ve anlamlılık testi tanımsızdı | Önceden kayıtlı `phase0.gate.toml` + eşleştirilmiş test + bootstrap GA | 15.1.4–15.1.6 |
| 5 | Eşik altında ne olacağı belirsizdi | Bağlayıcı karar kuralları G1–G5 ve **kaldırma kapsamı** (hangi bölüm/flag/test silinir) | 15.1.7–15.1.8 |
| 6 | Metriklerin hangi komutla üretildiği yazmıyordu | Adım adım komut tablosu (`benchmark`, `benchmark matrix`, `benchmark gate`) + exit kodları | 15.1.9 |
| 7 | Kapı "yeşil" görünüp geçersiz ölçümle kapanabilirdi | Geçersizlik koşulları (portföy dışı model, bozuk eşitleme, sonradan değişen eşik, mock, tek seed) | 15.1.11 |
| 8 | `n_eff` "hiçbir karar kuralına girmez" ifadesi Phase 0 ile çelişiyordu | Çalışma zamanı / geliştirme zamanı ayrımı yapıldı | 4.3.3 |
| 9 | CLI ağacında `benchmark` alt komutları yoktu | `benchmark (run / matrix / gate)` | 9 |

### v1.3.13 → v1.3.14 (kapı istatistiği sağlamlaştırması)

| # | Boşluk | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `min_tasks = 150` gerekçesizdi | **Güç analizi**: 150 görev × 3 seed, 2pp farkı **%8–12** güçle arıyor (≈%90 ıskalama) — kapı sistematik olarak silmeye yanlıydı | 15.1.5 |
| 2 | Birincil uç nokta ikil (geçti/kaldı); bilgi atıyordu | **Kademeli skor** birincil (test-geçme oranı / normalize rubrik); McNemar dayanıklılığa indirildi | 15.1.4 |
| 3 | `min_tasks` sabit yazılıydı | **Türetilir**: `ceil(7.849·σ̂_d²/Δ²)`; pilot `σ̂_d`'yi ölçer, `--dry-run` hesaplar (varsayılan 442→**450**) | 15.1.5, 15.1.6 |
| 4 | "150 × 3 seed" N'i 450 sanıyordu | Seed'ler görev içi korelasyonlu; `design_effect = 1.0`, N = görev sayısı | 15.1.5 |
| 5 | Görev sayısı 450'ye çıkmazsa ne olacağı yazmıyordu | **Ters kural**: eşik MDE'ye yükseltilir (150 görev → 3.4pp); ölçemediğin eşiği tutmak yasak | 15.1.5 |
| 6 | `min_gain_pp_nonverifiable` TOML'da duruyordu, hiçbir kural okumuyordu | **Eşik çözümü fonksiyonu**: `generation` ailesinde G3 **ve** G4'ü ezer; ölü yapılandırma anahtarı kalmadı | 15.1.7 |
| 7 | Kurallar aile ayrımı yapmıyordu | G1–G5(f) aile bazlı; **birleştirme kuralı** (kaldırma = tüm aileler, koruma = tek aile) | 15.1.7 |
| 8 | `generation` ailesinde doğrulayıcı yok → `n_eff` tanımsız, G2 sessizce atlanıyordu | Proxy etiket **kör hakemden** (döngüsel değil); proxy yoksa aile **"justified" veremez** (asimetri ilkesi) | 15.1.7 |
| 9 | Metrik tablosu ile karar kuralı farklı testleri işaret ediyordu | `p` = eşleştirilmiş t-testi (karar verici), `p_mcnemar` = rapor | 15.1.4 |
| 10 | Testler yeni davranışı kapsamıyordu | Test 51 güncellendi; test 52 (güç hesabı + aile bazlı eşik) eklendi | 14.1 |

### v1.3.14 → v1.3.15 (çıktı şeması + G2 eşik kalibrasyonu)

| # | Boşluk | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `gate.json`/`matrix.json` alanları hiçbir yerde tanımlı değildi; CI ve testler neye dayanacağını bilmiyordu | **§15.1.10 çıktı şeması**: alan/tip/anlam tabloları, `delta` ve `power` alt-şemaları, örnek JSON | 15.1.10 |
| 2 | `decision` ile çıkış kodu arasındaki ilişki belirsizdi | `gate.json` **kararın tek kaynağı**; `exit_code` ondan türetilir, tersi değil | 15.1.10 |
| 3 | Aile kırılımı çıktıda yoktu; "aile bazlı eşik" iddiası doğrulanamıyordu | `families.<f>.thresholds_used` alanı: iki ailede farklı eşiklerin **çıktıdaki kanıtı** | 15.1.10 |
| 4 | `n_eff` tanımsızken çıktıda ne yazılacağı belirsizdi | `status`, `undefined_reason`, `null` kuralları; `NaN`/`Infinity` yasak | 15.1.10 |
| 5 | **`min_effective_votes = 2.0` m=3 portföyde G2'yi her zaman düşürüyordu** (gerçekçi ρ̄ ≈ 0.40 → `n_eff` = 1.6667; 2.0 için ρ̄ ≤ 0.25 gerekir) — kapı, Δ'ya bakmadan çoklu-modeli silerdi | Eşik **1.5**'e indirildi (dejenere-panel koruması); `1.5–2.0` aralığı **yumuşak bant**, karar değişmez, `notes`'a uyarı düşer | 15.1.6, 15.1.7 |
| 6 | `min_tasks` hesabı ile `scope.min_tasks` ilişkisi tanımsızdı | `computed` / `rounded` / `effective` ayrımı; `scope.min_tasks == power.min_tasks_effective` zorunlu | 15.1.10 |
| 7 | Testler alanlara değil davranışa bakıyordu | Test 51 `gate.json` şemasına, test 53 `matrix.json` değişmezlerine bağlandı | 14.1 |

### v1.3.15 → v1.3.16 (taze göz denetimi)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | G3 ve G4 aynı `p(f)`'ye atıf yapıyordu ama Δ_review (D−C) ve Δ_multi (D−A) farklı karşılaştırmalar — hangi p'nin kullanılacağı tanımsızdı | `p_review(f) = delta_review.p`, `p_multi(f) = delta_multi.p` | 15.1.7 |
| 2 | İki kural da başarısız olunca `status` hangisini kaydeder belirsizdi; `review_not_justified` yazılırsa `remove_multi_model` **ulaşılamaz** olurdu | Durum önceliği: `multi ≻ review ≻ justified` | 15.1.7 |
| 3 | `target_delta_pp` serbest sayıydı; 5pp için boyutlanıp 2pp'de hüküm verilebilirdi (aynı ölü-kapı hatası) | **Türetilir**: `min(eşikler)`; `config validate` uyuşmazlıkta hata verir | 15.1.6 |
| 4 | Kaldırma kapsamı **test 14** (fallback validatörü) ve **test 45**'i (Classification override) siliyordu; ikisi de review katmanına bağlı değil | İkisi kapsamdan çıkarıldı, açıkça "kalır" işaretlendi (§4.2.7 ve §4.1 korunur) | 15.1.8 |
| 5 | Örnek JSON kendi `delta` şemasını ihlal ediyordu (kısaltılmış nesneler), `n_eff_source` eksikti | Örnek yeniden üretildi: şemaya tam uygun, `sort_keys`, tüm değişmezler assert ile doğrulandı | 15.1.10 |
| 6 | `delta_multi` eşit-toplam-istek koşusundan geliyor ama `scope.budget_profile` tekildi | `delta.budget_profile` + `delta.results_ref` eklendi | 15.1.10 |
| 7 | `pilot.json` hiç tanımlı değildi; `sigma_d`'nin kaynağı denetlenemiyordu | `pilot.json` şeması eklendi | 15.1.10 |
| 8 | G2'de `n_eff = None` dalı sayısal karşılaştırmalardan **sonra** yazılıydı (uygulanamaz sıra) | `None` dalı en başa alındı | 15.1.7 |
| 9 | Komutlarda `--tasks $(min_tasks)` shell değişkeni gibiydi; adım 2'de `--tasks` yoktu | Somut değer + "adım 1 ve 2 aynı N'i kullanmalı" notu | 15.1.9 |
| 10 | §9 ağacı `benchmark (run/...)` diyor, §9 örneği çıplak `converge benchmark` kullanıyordu | Ağaca "`run` varsayılandır" notu | 9 |
| 11 | "~5–20 kat" iddiası tablolarla uyuşmuyordu (gerçek 5.0–9.9) | **≈5–10 kat** + hesap eklendi | 15.1.4 |
| 12 | İki test koşulup çokluk düzeltmesi yapılmaması gerekçesizdi | Gerekçe yazıldı: her iki karar yönü de birleşik (AND) | 15.1.7 |
| 13 | (belge bütünlüğü) §4.8 `ConsensusResult` örneği, §15.1.10'a örnek eklenirken yanlışlıkla ezildi | §7.6 struct'ı ve §4.6 formülüne göre **yeniden inşa edildi** ve alan alan doğrulandı: 16 alan struct sırasıyla birebir, `validation.status = not_configured` (boş `checks` ve `V = 0.5` ile tutarlı, §4.3.2 Code kümeleme fallback'ini açar), `answer` kod görev tipine uygun, `answer_agreement` madde listesine eklendi. Sayısal iddialar korundu (`confidence_signal = 0.4·0.875 + 0.3·(5/6) + 0.3·0.5 = 0.75`, band `high`) | 4.8 |
| 14 | G2, §15.1.10 enum'unda bulunmayan `status = "fail_independence"` değerini atıyordu (şema ile çelişki) | Metin enum'a uyduruldu: G2'nin iki dalı da `status = "multi_not_justified"` yazar (+ `notes`), `fail_independence` **kural adı** olarak kalır. §15.1.7 birleştirme kuralı ve `keep` yönü değişmedi; enum'a değer eklenmedi (eklenirse `∀f multi_not_justified → remove_multi_model` dalı kırılırdı) | 15.1.7, 15.1.10 |
| 15 | §15.1.11/2-3-4-6 kontrolleri `summary.json`'a dayanıyordu ama §15.1.10 yalnız `gate.json` ve `matrix.json` şemasını tanımlıyordu → kontroller tanımsız bir sözleşmeye dayanıyordu | `summary.json` şeması eklendi: `schema_version`, `provenance` (`provider`, `gate_config_hash`, `seeds`, dört kollu `protocol`), `families.<f>` (`tasks`, `seeds`, `human_agreement`, görev düzeyi `scores`, `accuracy`); §15.1.11'in altı koşulu artık bu alanlara atıf yapıyor; kabul testi: §14.1 test 54 (`provenance.protocol` dört kol, `scores` ↔ `tasks`, `#`atıfları tanımlı alana çıkıyor) | 15.1.10, 15.1.11 |
| 16 | §15.1.11/2 kolların "farklı örnek sayısı"yla koşmasını yasaklıyordu, ama `single-self-consistency` doğası gereği `n>1` örnek ister ve §15.1.2/§15.1.3 panel kollarına model başına örnek veriyor → kural kendi tanımını yasaklıyordu | Eşitleme **tek kurala** bağlandı: denetlenen koşullar (`max_tokens`, `temperature`, `prompt_template_id`) ve **eşitlenen toplam bütçe** dört kolda sabit, `samples_per_task` **kola özgü** (yalnız A=B); `protocol.<kol>.budget` ve `provenance.budget_profile` eklendi; `samples_per_task` eşitleme anahtarı olmaktan çıktı | 15.1.2, 15.1.3, 15.1.10, 15.1.11 |
| 17 | §14.1 test 53/54 yalnız düzyazıydı; "uygulanabilir" iddiası kodla bağlı değildi. Ayrıca `matrix.json` tablosunda `label_source` satırı iki kez yazılmıştı ve frontier senaryosunda `phi.pairs` matrisin `models` listesinde olmayan bir modele atıf yapıyordu | Test 53 (`_check_test53`) ve test 54 (`_check_test54` + `_check_citations`) demo'da her koşu için çalışıyor; test 53 ve 54 satırları uygulamaya atıf yapıyor; tekrarlanan satır birleştirildi, `label_source` aileye sabitlendi | 14.1, 15.1.10 |
| 18 | Test 53'ün `status="undefined"` ve `insufficient_shared_tasks` dalları demodaki hiçbir senaryoda oluşmuyordu; doğrulama yalnız elle bozulan kopyalara dayanıyordu | Demo'ya iki gerçek senaryo eklendi: `9_tek_model` (tek modelli portföy → `undefined_reason=single_model`) ve `10_az_ortak_gorev` (12 ortak görev → üç çift `excluded`, `undefined_reason=no_valid_pairs`); demo ayrıca bu dalların üretildiğini doğrular, üretilmezlerse FAIL verir | 14.1, 15.1.10 |
| 19 | Test 53 `phi.matrix` hücresi ile `phi.pairs[].phi`'nin aynı çiftin iki temsili olduğunu denetlemiyordu; iki temsil sessizce ayrışabilirdi | Değişmez §15.1.10'a ve test 53 satırına eklendi: her `phi.pairs[].phi`, matristeki `[i][j]`/`[j][i]` hücreleriyle **birebir** aynı (yuvarlama farkı bile kabul edilmez); `_check_test53` bunu her koşuda doğrular | 14.1, 15.1.10 |
| 20 | `gate_proto.py matrix` alt komutu `matrix.json` yazıyordu ama çıktısı hiçbir kontrolden geçmiyordu; test 53 yalnız demo senaryolarının dosyalarını denetliyordu | `_check_test53` dosya yolu alacak şekilde genelleştirildi ve `cmd_matrix`'de çıktıya uygulanıyor (istenen aile kümesiyle, ihlalde çıkış 1); `status="undefined"` bloklarının yazdırılması da düzeltildi (`n_eff` null iken biçimlendirme çöküyordu) | 14.1, 15.1.10 |
| 21 | `gate_proto.py gate` `--matrix` girdisini doğrulamıyordu; bozuk bir matris kapıya sessizce girebiliyordu | `cmd_gate` girdi dosyasına §14.1 test 53 kontrolünü uyguluyor; ihlalde her satır `matrix.json sema ihlali: …` olarak basılır, çıkış kodu 2 döner ve `gate.json` yazılmaz | 14.1, 15.1.10 |
| 22 | `gate_proto.py pilot` alt komutu `pilot.json` yazıyordu ama çıktısı hiçbir kontrolden geçmiyordu; bozuk bir pilot (ör. `sigma_d=0`, karar alanı taşıyan) sessizce kabul ediliyordu | `_check_pilot` eklendi ve `cmd_pilot` çıktısına, demo'nun yazdığı `pilot.json`'a ve öz-teste bağlandı (11 bozuk kopya); pilot şema `arms` alanı için spec'in iki elemanlı listesi ile taslağın dört kollu çıktısı çelişiyordu — spec doğru kabul edildi, taslak `[A, D]` yazıyor ve kontrol tam eşitlik istiyor | 15.1.10 |
| 23 | Pilot σ̂_d'yi **D−C** farkından hesaplıyordu ama `arms` alanı A ve D'yi vaat ediyordu; iki kol da ölçümle uyuşmuyordu | Kontrast **D−A**'ya çevrildi (§15.1.5 zaten "yalnızca A ve D kolları" diyor, §15.1.10 `arms` iki uç): demo pilotu σ̂_d=0.1878, min_tasks 692→**700**, π̂_d=0.40; kararlar korunuyor (1_keep keep, 3/4/6 remove_*, 8 keep, 5 insufficient) | 15.1.5, 15.1.10 |

### v1.3.16 → v1.3.17 (Phase 0 iskeletinin davranış düzeltmeleri)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `gate.json`'daki `p_mcnemar` ikil uç noktanın değil, **sürekli farkın işaret testinin** p-değeriydi (`1_keep/code`: +403/−297 → `0.0001`), oysa §15.1.4/§15.1.10 bu alanı "ikil uç nokta McNemar'ı" olarak tanımlıyor | `evaluate_family.delta` uyumsuz çiftleri ikil skordan (`s ≥ 0.5`) sayıyor: 162/86 → `0.0000`; `build_pilot`'un zaten yaptığı ayrım kapıya da uygulandı | 15.1.4, 15.1.10 |
| 2 | `gate` yalnız `--matrix` girdisini doğruluyordu; bozuk `summary.json` sessizce **karar** üretebiliyordu (700→100 kırpılmış `scores` ile `remove_review_layer`, `families.tasks=700` ↔ `n_tasks=100`) ve bozuk `pilot.json` kabul ediliyordu | `cmd_gate` `--results` (test 54) ve `--pilot` (pilot şeması) girdilerini de doğrular; ihlalde çıkış 2 ve `gate.json` yazılmaz. Girdi kapısı `matrix` (21) ve `pilot` (22) için vardı, kapı tarafı eksikti | 14.1, 15.1.10 |
| 3 | §14.1 test 51 (`gate.json` şeması + karar kodları) yalnız düzyazıydı; kararın **tek kaynağı** olan dosya hiçbir kontrolden geçmiyordu (53/54 ve pilot şeması geçiyordu) | `_gate_contract`/`_check_gate`: alan kümeleri, `decision ↔ exit_code`, `scope.min_tasks == power.min_tasks_effective`, `effective = max(rounded, floor)`, `n_eff`/`ρ̄` tutarlılığı, delta şemaları (`pp = 100·Δscores`, `ci95` kapsaması, `significant`, `n_tasks`, ondalıklar), `generation` eşik bağı ve `merge_decisions` ile karar tutarlılığı; demo'da her koşuda + `gate` çıktısı yazılmadan önce; öz-teste 6 gate mutasyonu | 14.1, 15.1.7, 15.1.10 |
| 4 | `scope.tasks`/`scope.seeds` "gerçekleşen sayılar" değil, `min_tasks` ve config hedefiydi: 120 görevlik koşunun `gate.json`'ı `tasks=700`, tek seed'lik koşu `seeds=3` diyordu | Gerçekleşen değerler `summary.json`'dan (`families.<f>.tasks`, `provenance.seeds`); aileler farklı görev sayısıyla koştuysa `notes`'a uyarı | 15.1.10 |
| 5 | `families.<f>.applicable` her yerde sabit `true` idi (ölü alan); §15.1.10 tanımı "Kanıt var mı" | `status != "insufficient_evidence"` olarak türetiliyor; sözleşme bir satırla uyumu denetliyor, öz-testte `applicable=False` + `justified` bozuk kopyası reddediliyor | 15.1.10 |
| 6 | `undefined_reason = "no_verifier_evidence"` §15.1.10 enum'unda vardı ama hiçbir kod yolu üretmiyordu; etiketsiz (n=0) portföy yanlışlıkla `single_model` diye etiketleniyordu | n=0 → `no_verifier_evidence`, n=1 → `single_model`, aksi `no_valid_pairs`; `_gen_labels` boş model listesini varsayılana çevirmiyor (`models is None` kontrolü). Demo'ya `11_kanit_yok` senaryosu eklendi ve `eksik_dal` kümesine yazıldı (üretilmezse FAIL) | 14.1, 15.1.10 |
| 7 | CLI `generated_at` alanına sabit `"2026-03-04T09:12:44Z"` yazıyordu; rapor artefaktı gerçek koşu zamanını taşımıyordu | `_now_iso()` (UTC); iki koşu karşılaştırması `generated_at` dışında birebir aynı (§15.1.10 kural 5) | 15.1.10 |
| 8 | numpy yokken bootstrap 2000 yeniden örneklemeye düşüyordu; aynı sözleşme makineye göre farklı GA üretiyordu | Saf-Python yol da `BOOTSTRAP_N = 10 000` kullanıyor, iç döngü `sum(...)/n` (ölçülen ~1,5 s/GA); numpy yolu değişmedi | 15.1.4 |
| 9 | `invalidity_reasons`'ın `min_tasks` parametresi "kullanılmıyor" diye işaretlendi ve kaldırıldı; demo `NameError` ile düştü | Kural 7 (`int(frozen) != min_tasks`) bu parametreyi okuyor: parametre geri kondu. Denetim yanlış pozitifi; tekrar işaretlenmemesi için kaydedildi | 15.1.11 |

### v1.3.17 → v1.3.18 (Phase 0 veri kümesi şeması)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §15.1.9'daki her komut `--dataset ./datasets/phase0.jsonl` okuyor ama dosyanın şeması hiçbir yerde tanımlı değildi: görev alanları, `code` ailesinin test taşıma biçimi ve yükleyici hataları belirsizdi — Phase 0 koşusu başlatılamıyordu | §15.1.12 eklendi: JSONL görev şeması (`task_id`, `family`, `task_type`, `prompt`, `constraints`, `expected_output`, `code{target,files,tests}`), `code` skorunun `cargo test` ile üretilmesi ve yükleyici sözleşmesi (deterministik sıra, `--families`/`--tasks`, sessiz kırpma yok, ihlalde exit 2) | 15.1.12 |

### v1.3.18 → v1.3.19 (kör hakem tanımı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Kör hakem üç yerde karar üretiyordu (`§15.1.3` birincil metrik, `§15.1.7` G2 proxy'si, `§15.1.10` `label_source = blind_judge_median`) ama hangi model, hangi şablon, medyan etiketinin tam kuralı ve `human_agreement`'ın nasıl ölçüldüğü tanımlı değildi; `human_agreement = null` (ölçülmedi) G1'de ne yapacağı belirsizdi | §15.1.13 eklendi: portföy dışı `blind_judge_model`, §4.9 `review` şablonu (beşinci şablon yok), `x_i(t) = 1 ⟺ j_i(t) ≥ m(t)` etiketi, 300 maddelik tabakalı insan kontrolü ve ham uyum oranı tanımı; G1 ve §15.1.11/5 "ya da ölçülmemiş" ile kapatıldı | 15.1.13, 15.1.7, 15.1.11 |

### v1.3.25 → v1.3.26 (altın görev kaynağı ve lisansı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `phase0.jsonl` görevlerinin kaynağı/lisansı açık değildi; §15.1.3 "HumanEval/MBPP türevi yerel kopya veya proje içi set" diyerek iki yolu birlikte bırakıyordu | Tek kaynak: **proje içi yazım**, repo lisansı, dış veri kümesi yok. Gerekçe: kontaminasyon (public setler hedef küçük modellerin eğitiminde → execution accuracy şişer, Δ sıkışır), sandbox Rust (`cargo test`) ile Python setleri uyuşmazlığı + türev lisans/atıf yükü, ağsız tekrar üretilebilirlik. `code` ailesi "proje içi Rust görevleri" olarak sabitlendi | 15.1.3, 15.1.12, 3.1 |

### v1.3.24 → v1.3.25 (Phase 0 / Phase 2 benchmark sınırı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Phase 0'ın `bench/phase0` crate'i ile Phase 2'deki "benchmark altyapısı" aynı işi sahipleniyor görünüyordu; hangisinin neyi yazacağı yazılı değildi | Sınır tek cümleyle yazıldı: kapı kararı `bench/phase0`'un, üretim yolları Phase 2'nin; Phase 2 kapı kodunu yeniden yazmaz, çağırır. Roadmap Phase 2 satırı buna göre nitelendi | 15 roadmap, 15.1.9 |

### v1.3.23 → v1.3.24 (Phase 0 harness dili)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Phase 0 harness'ının dili açık değildi: `§15.1.9` komutları `converge benchmark` (Rust binary) diyordu, roadmap ise "prototip harness" diyordu; Python prototipinin akıbeti (referans mı, atılacak mı) yazılı değildi | **Rust**: `bench/phase0` workspace üyesi ayrı crate (`publish = false`), komutlar oraya delege eder. Python `gate_proto.py` `bench/phase0/oracle/` altında **dondurulmuş numerik oracle** olarak kalır (`PR-04`, `P0-09`). Yeniden kullanım sınırı: `converge-models`/`converge-providers` evet, `converge-core` hayır (Phase 0 ondan önce koşar) | 15.1.9, 15 roadmap |

### v1.3.22 → v1.3.23 (model adı kuralı)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `GenerationRequest.model` ile `ModelConfig.model_name` ilişkisi tek kurala bağlı değildi; §1'deki v1.3.10 satırı istek alanının `model_name` adını taşıdığını ima ediyordu, §8.1 struct'ı ise `model` alanını koruyordu | §8.1'e **Adlandırma kuralı** eklendi: `ModelConfig.id` (portföy kimliği) · `ModelConfig.model_name` (upstream ad; TOML anahtarı `model`) · `GenerationRequest.model` (tel alanı, değeri her zaman `model_name`). Zincir `id → model_name → request.model` ve tek yönlü; eski changelog satırı buna göre düzeltildi | 8.1 |

### v1.3.21 → v1.3.22 (`human_agreement` örneklemi)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | `human_agreement` 100 maddede ±9.0pp ile ölçülüyordu; 0.70 eşiği gürültü bandının içinde kalıyordu (0.70 vs 0.80'i ayırmak ~291 madde ister), yani G1 eşik civarında yazı-tura oluyordu | Örnek **300 maddeye** çıkarıldı (tabaka formülü `floor(300/n)`; n ≥ 300 ise ilk 300 görev birer madde) → ±5.2pp. Tek yönlü "üst CI < 0.70" kuralı reddedildi: n=100'de `p̂ < 0.61` istemek G1'i neredeyse hiç tetiklemez, insan kontrolü dekoratif kalırdı | 15.1.3, 15.1.13 |

### v1.3.20 → v1.3.21 (§15.1.13 sadeleştirme)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | §15.1.13 gereksiz ayrıntı taşıyordu: uydurma "10'dan fazla dışlama → `null`" eşiği, `cost.json`'da karşılığı olmayan bütçe cümlesi ve "tek hakem" kuralının tek cümlede üç kez söylenmesi | Dışlama eşiği kaldırıldı (dışlanan madde sayısı raporlanır; karşılaştırılabilir madde kalmazsa `null`), bütçe cümlesi silindi, hakem tekliği tek cümleye indirildi — davranış değişmedi | 15.1.13 |

### v1.3.19 → v1.3.20 (kör hakem çubuğu)

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Kör hakem etiketi aday kümesinin **medyanına** göre üretiliyordu; etiket yalnız görev içi sıralamanın fonksiyonu olduğundan φ ≈ `−1/(n−1)` çıkıyordu (n=3 → φ ≈ −0.50, `n_eff ≈ 583`), yani §4.3.3'ün `n_eff ≤ n` değişmezi ve test 53 kırılıyor, G2 hiç kapanmıyordu | Eşik **referans cevabın** kör-hakem puanı oldu: `x_i(t) = 1 ⟺ j_i(t) ≥ j_ref(t)`; `label_source` değeri `blind_judge_reference`; `expected_output` generation'da zorunlu; `gate_proto.py` sabitleri, §15.1.7 G2, test 53 ve §15.1.13 güncellendi | 15.1.7, 15.1.10, 15.1.12, 15.1.13 |

| 10 | §14.1 test 53 `matrix.json`'daki `undefined_reason`'ı yalnızca "boş değil" diye denetliyordu; enum (§15.1.10) ve portföy büyüklüğü bağlanmamıştı, `status="ok"` blokta bayat bir neden de geçiyordu | Neden tek fonksiyonda (`_undefined_reason`): `n=0` → `no_verifier_evidence`, `n=1` → `single_model`, `n≥2` → `no_valid_pairs`; `build_matrix` ve `_check_matrix_block` aynı tanımı kullanıyor; `status="ok"` blokta `undefined_reason` **null** olmak zorunda. Öz-teste iki bozuk kopya eklendi (ok blokta dolu neden, n=3'te `single_model`) | 14.1, 15.1.10 |

### v1.3.26 (Phase 6 kapanışı)

Belge sürümü v1.3.26'da kalır: Phase 6 yeni tasarım kararı getirmedi, şartları uyguladı ve notlarını bu sürüme bağladı. Aşağıdaki satırlar uygulamanın kapanışını kaydeder.

| # | Bulgu | Çözüm | Bölüm |
|---|---|---|---|
| 1 | Yarım kalan bir koşu kaybediliyordu; çökme veya `SIGINT` sonrası run sürdürülemiyordu | `execute` gövdesi `Engine::drive`'a çıkarıldı; `runs resume` kayıtlı aday, oturum ve yanıtlardan devam eder; `SIGINT` iptal bayrağı, `stop_if_done` faz geçişinde durur, WAL checkpoint yazılır ve `Cancelled` (exit 7) döner | 3.6, 9, 12.1 |
| 2 | Container sandbox'ının sınırları tek yerde tanımlı değildi; imaj etiketi kayabilirdi | `container_command` tek noktada: `--network none`, `--read-only` + tmpfs, `--user` çağıranın kullanıcısı (mount sahibi, okunamazsa `nobody`), CPU/bellek/pid limiti, mevcut `timeout_seconds` ve digest'e pinli imaj | 7.8, 12.2 |
| 3 | Tur istekleri sırayla atılıyordu; `run_timeout_seconds` hiç yürütülmüyordu | Hakemler ve sentez hakemleri `JoinSet` ile eşzamanlı, sonuçlar kayıt sırasıyla yazılır; `drive` tek deadline kurar, `stop_if_done` onu faz geçişlerinde okur, süre dolunca run `failed`/`timeout` olarak checkpoint'lenir (exit 5, resume edilebilir) | 3.6, 8.3, 12.4 |
| 4 | Kullanıcı için giriş belgesi yoktu | README (komut/çıkış kodu tabloları, hızlı başlangıç) + `docs/architecture.md`, `docs/algorithms.md`, `docs/providers.md` ve `config/converge.example.toml`; belgeler DESIGN'a bağlanır, normatif kuralı tekrar etmez | 6.1 |
| 5 | §11.2'nin olay listesi kısmen yazılıydı; §12.4 metrikleri okunamıyordu | `Engine::event` tek yazma noktası: faz, karar ve bitiş olayları; payload'larda latency, token, hata ve agreement. Bitiş olayları `terminal_event` ile yazılır, kayıt hatası exit 7/5'in yerine geçmez | 11.2, 12.4 |
| 6 | Sürüm ve sürüm notları yazılı değildi | `Cargo.toml` sürümü `0.1.0` (MVP, `publish = false`); bu değişiklik günlüğü ve depo kökündeki `CHANGELOG.md` sürüm notları; yayın (tag/crate) adımı ayrı onaya bırakıldı | 15 |

