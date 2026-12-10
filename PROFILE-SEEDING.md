# Profil tohumlama prosedürü (§3.1, görev `PR-05`)

Bu dosya, model yetenek profillerinin (`generation_quality`, `review_quality`) altın görev
kümesinden **nasıl** tohumlandığını yazılı hâle getirir. Tanım `DESIGN.md` §3.1'dir; burada
yalnız prosedür, girdiler ve kayıt kuralı vardır. Kod `converge-core` içindedir (profil tipi `converge-models`'ta, tohumlama `seeding`
modülünde; `P2-09`); komut `converge profile --runs <runs.jsonl> --output <dizin>
--arm single-best-of-n`. Bu dosya kodun sözleşmesidir.

## 1. Kaynak

- Tek kaynak **proje içi yazılmış altın görev kümesidir** (§15.1.12, `PR-01`); dış veri kümesi,
  türev veya çeviri set kullanılmaz.
- Güncelleme yalnız **harici doğrulama** sonucu ya da altın görev puanı varsa yapılır:
  `code` görevlerinde container doğrulaması (`PR-03`), `generation` görevlerinde kör hakemin
  referans cevabına verdiği puan (`PR-02`).
- Konsensüse uyum tek başına ödüllendirilmez (herd etkisi, §3.1).
- `review_quality` yalnız altın görevlerden güncellenir; doğrulamasız canlı görevlerden asla.

## 2. Girdiler

| Girdi | Neden |
|---|---|
| Donmuş görev kümesi + SHA-256'sı | Aynı görev, aynı gözlem; tohumlama tekrar üretilebilir olmalı |
| Portföy listesi (`ModelConfig.id`/`model_name`) | Gözlem model başına yazılır; id ile upstream adı karışmaz (§8.1) |
| Koşu artefaktları (`runs.jsonl`, `summary.json`) | Görev başına puan ve `label_source` buradan gelir |
| `phase0.gate.toml` hash'i | Tohumlama aynı eşik/protokol sürümüne bağlanır |

## 3. Formül

Sayaç alanı bazlıdır: `ProfileObservations.generation` ve `.review` (§3.1).

```
Q_n = (profile_prior_weight · profile_prior + Σ x_i) / (profile_prior_weight + n)
```

- `profile_prior = 0.5`, `profile_prior_weight = 3` (soğuk başlangıç).
- `x_i ∈ [0, 1]`: `code` görevinde `score == 1.0` → `1.0`, aksi hâlde `0.0` (§15.1.4 ikil tanıma);
  `generation` görevinde kör hakem puanı.
- İlk gerçek gözlem öncülden uzaklığın `1/4`'ü kadar hareket ettirir: `p0 = 0.5`, `x_1 = 1.0` →
  `Q_1 = 0.625`.

## 4. Adımlar

1. Görev kümesini dondur ve SHA-256'sını kaydet (§15.1.12); dondurulmuş küme değişirse tohumlama
   yeniden başlar.
2. Altın görevleri A kolu (`single-best-of-n`) ile koş: `max_tokens`, `temperature`,
   `prompt_template_id` ve `budget` koşu protokolüyle aynı olmalı (§15.1.10 eşitleme).
3. Puanları üret: `code` → container skoru (`PR-03`), `generation` → kör hakem referans puanı
   (`PR-02`). `label_source` aileye göre `validation_passed` / `blind_judge_reference` kalır.
4. Model başına **görev başına tek gözlem** yaz; aynı görev+seed ikinci kez sayılmaz.
5. `generation_quality` için `generation` sayacını, `review_quality` için `review` sayacını
   artır ve §3'teki formülü uygula.
6. `profile_snapshot` yaz (§11.1): kalite alanları, sayaçlar, `weak_signal_bonus`,
   `task_specialties`. `latency`/`cost` **yazılmaz** — run-içi gözlemlerden yeniden hesaplanır.
7. Doğrula: `0 ≤ Q_n ≤ 1`, sayaç artışı gözlem sayısına eşit, snapshot önceki değerleri ve
   `n`'i taşıyor (denetim için).

## 5. Sınırlar

- `weak_signal_bonus` tohumlamada değişmez: yalnız rank serisinden gelir (üst üste ≥ 5 gözlem,
  gözlem başına `+0.02`, tavan `0.1`) ve kalibrasyona hiç girmez.
- Kalibrasyon verisi yoksa tüm hakem ağırlıkları eşittir ve sonuç `uncalibrated_reviewers`
  bayrağıyla raporlanır.
- Aynı görev kümesi sürümüyle ikinci tohumlama yapılmaz; yeni görev = yeni hash = yeni tohumlama.
- Tohumlama girdileri (küme hash'i, gate hash'i, koşu artefaktları) snapshot ile birlikte
  saklanır; tekrar üretilemeyen bir tohumlama geçersizdir.
- Tohumlama yalnız `generation_quality`'yi besler: artefaktlar review puanı taşımadığı için
  `review_quality` tohumlanmaz.
- Koşuya bağlantı `[general] profile_file`'dır (`Config::parse` içinde `~` genişletilir):
  dosya `Engine::with_provider`'da bir kez okunur, seçilen her modelin profili
  `runs.profile_snapshot`'a yazılır; dosyada olmayan model soğuk başlangıçla girer.
  Dosyadaki `latency`/`cost` taşınmaz, `profile_prior`'a çekilir (koşu-içi gözlemlerden
  yeniden hesaplanır, §3.1); bozuk dosya veya `[0, 1]` dışı kalite `Config` hatasıdır (exit 2).
- Koşu sonrası çevrimiçi güncelleme (`update_profiles_after_run`): yalnız harici doğrulama
  (`ValidationStatus`) veya `expected_output` kanıtı varsa `generation_quality` güncellenir
  ve `general.profile_file` ayarlıysa `save_profiles` ile atomik olarak diske yazılır; sonuç
  persist edildikten sonra çalıştığı için `replay` ve `resume` run başındaki
  `runs.profile_snapshot`'ı kullanmayı sürdürür.
