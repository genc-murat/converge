# Phase 0 koşu adımları (§15.1.9, görev `P0-10`)

DESIGN §15.1.9 tablosunun bu repoda çalıştırılabilir hâli. Tablo *ne* koşulacağını,
bu dosya *hangi sırayla, hangi dosyalara* koşulacağını ve **dondurma anını** söyler.
Bağlayıcı karar kaydı `TASKS.md` §"Phase 0 — bağlayıcı karar kaydı"ndadır.

## Ön koşullar

| Ne | Neden | Durum |
|---|---|---|
| `datasets/phase0.jsonl` | Adım 1–2 aynı dosyayı okur; aile başına ≥ `min_tasks_effective` görev | `PR-01` hazır: 50 `code` + 50 `generation`; `converge benchmark import` ile MultiPL-E (`humaneval-rs`, `mbpp-rs`) veya genel Rust JSONL kaynaklarından `360+` görevlik `code` kümesine büyütülebilir |
| Gerçek provider + scorer | `--provider mock` yalnız akışı doğrular; mock koşu kural [4] ile geçersizdir (§15.1.11/4) | `--provider openai-compatible` + `--portfolio` bağlı (aşağıdaki §"Gerçek koşu"); kör hakem (`PR-02`) ve container `code` skorlayıcısı (`PR-03`) hazır. Bu makinede Docker çalışıyor (29.10.1), sabitlenmiş imaj (`rust:1.85-slim@sha256:9f841bbe…`) çekili ve container `code` skorlayıcısı tek bir `code` göreviyle doğrulandı: referans cevap 1.0, derlenmeyen cevap 0.0 (imajın kökü read-only olduğu için rustc'nin ara dosyalarına writable `/tmp` tmpfs'i eklendi). Eksik olan gerçek endpoint ve gerçek kör hakem; bu yüzden gerçek ölçüm henüz hiç koşmadı. Akış (0 → 0b → 1–2 → 3–5) mock provider ve mock skorlayıcıyla uçtan uca doğrulandı; kapı beklendiği gibi `insufficient_evidence` (exit 11, gerekçeler [4] ve [7]) verdi |
| `phase0.gate.toml` | Eşikler koşudan **önce** commit'li olmalı; hash `gate_config_hash` olur | commit'e hazır; `blind_judge_model` yer tutucu, **dondurmadan önce** gerçek modelle değiştirilir |

Komutlar kurulu bir ikili varsaymaz: `converge benchmark …` yerine
`cargo run -q -p converge-cli -- benchmark …` yazılır (repo kökünden).

## 0. Pilot — N'i boyutlandır

```bash
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,panel-rank --seeds 3 --tasks 50 \
  --output ./results/phase0-pilot/
```

İki aile koşulduğu için iki pilot yazılır: `pilot-code.json`, `pilot-generation.json`
(`σ̂_d`, `π̂_d`; karar alanı yok). Tek aile koşulursa adı `pilot.json`'dır.
`--gate ./phase0.gate.toml` eklenebilir: pilot `summary.json`'ı eşik hash'ini de kaydeder.

## 0b. `min_tasks`'ı hesapla — karar vermez

```bash
cargo run -q -p converge-cli -- benchmark gate --dry-run \
  --pilot ./results/phase0-pilot/pilot-code.json --gate ./phase0.gate.toml
cargo run -q -p converge-cli -- benchmark gate --dry-run \
  --pilot ./results/phase0-pilot/pilot-generation.json --gate ./phase0.gate.toml
```

`min_tasks: computed 442 → rounded 450 → floor 150 → effective 450` ve `gate_config_hash`
basılır. `min_tasks` **tek** sayıdır (§15.1.5), ama `σ̂_d` aile başına farklıdır: iki
`effective` değerinden **büyüğü** dondurulur (güç hedefi iki ailenin en zayıfında tutar).
`effective`'i büyüten pilot dosyası adım 4'te `--pilot` olarak verilen dosyadır — yoksa
[7] yeniden hesaplaması dondurulan değeri tutmaz ve kapı geçersiz sayılır.

## 0c. Dondur ve commit et — bağlayıcı hash buradan sonra

1. `phase0.gate.toml`'a tek satır: `min_tasks = <effective>` (yorumdaki örnek satırın yerine).
2. `git add phase0.gate.toml && git commit` — eşikler + `min_tasks` **birlikte** commit'lenir.
3. `sha256sum phase0.gate.toml` (macOS: `shasum -a 256 phase0.gate.toml`) → çıkan değer
   `gate.json.provenance.gate_config_hash` ile birebir aynı olmalı; `TASKS.md` karar kaydına yazılır.

Bu commit'ten sonra dosyada **hiçbir** değişiklik yapılmaz: eşik değişikliği ölçümü
geçersiz kılar (§15.1.11/3), tek çıkış tüm adımların yeniden koşulmasıdır.

## 1–2. Kollar

```bash
# 1. eşit-üretim (equal-generations): A, B, C, D
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,single-self-consistency,panel-verify-only,panel-rank \
  --seeds 3 --tasks <effective> --budget-profile equal-generations \
  --gate ./phase0.gate.toml \
  --output ./results/phase0/

# 2. eşit-toplam-istek (equal-requests): yalnız A, D — Δ_multi buradan
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,panel-rank \
  --seeds 3 --tasks <effective> --budget-profile equal-requests \
  --gate ./phase0.gate.toml \
  --output ./results/phase0-eq/
```

`<effective>` **0b çıktısıdır**, elle yazılmaz; iki adım aynı N'i kullanmak zorundadır
(aksi halde Δ'lar karşılaştırılamaz, [4]). `--gate` §15.1.9 tablosunda yazmıyor ama
zorunludur: kural [3] her `summary.json`'daki `gate_config_hash`'in dosyanınkiyle aynı
olmasını ister (§15.1.11/3); `--gate` verilmezse hash `null` kalır ve kapı kapanır.
`--seeds 3` de config'teki `seeds = 3` ile aynı olmalı (G1); biri değişirse ikisi birlikte değişir.

## 3–5. Matris, karar ve rapor — tek komut

```bash
PILOT=./results/phase0-pilot-v2-eq/pilot-code.json bash scripts/phase0-gate.sh
```

Script `matrix` (adım 3), `gate` (adım 4) ve `--report`'u (adım 5) sırayla koşar;
göreli yollar repo köküne göredir (script kendi dizininden köke geçer), `RESULTS`/
`EQ_RESULTS`/`GATE_CONFIG`/`FAMILIES` ile değiştirilebilir (varsayılan aileler
`$GATE_CONFIG` içindeki `task_families` alanından okunur; mevcut dondurulmuş kapıda
`["code"]`, `target_delta_pp = 5.0`, `min_tasks = 360`). `PILOT` **zorunludur**:
`--pilot` §15.1.9 tablosunda yazmıyor ama `gate.json.power` bloğunu (`σ̂_d`, `π̂_d`)
ve [7]'nin yeniden hesabını besler — dondurulan N'i üreten dosya verilmezse kapı
geçersiz sayılır. Adım 4 ve 5 aynı koşudur: `gate` `gate.json` **ve**
`phase0-report.md`'yi birlikte yazar.

## Dış benchmark içe aktarma (`converge benchmark import`)

`phase0.gate.toml` güncel hâliyle `code` ailesine odaklanır (`target_delta_pp = 5.0`,
`min_tasks = 360`). Mevcut 50 `code` görevini MultiPL-E (`humaneval-rs`, `mbpp-rs`) veya
genel Rust JSONL kaynaklarından 360+ göreve tamamlamak için:

```bash
cargo run -q -p converge-cli -- benchmark import \
  --input ./external-humaneval-rs.jsonl \
  --output ./datasets/phase0.jsonl \
  --id-prefix humaneval- \
  --append \
  --limit 310 \
  --emit-mutants ./bench/phase0/tests/mutants.json
```

`import` çıktıyı diske yazmadan önce §15.1.12 (`dataset::validate`) kurallarından
geçirir; `--append` yinelenen `task_id`'leri atlar. `--emit-mutants` yeni eklenen
görevler için başlangıç `todo!()` mutant girdileri üretir (bunların gerçek `off`/`edge`
mutantlarıyla doldurulup `python3 scripts/check-phase0-mutants.py` ile doğrulanması
gerekir).

## Gerçek koşu — portföy dosyası

Adım 1–2'nin gerçek hâli iki bayrak daha ister:

```bash
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,panel-rank \
  --seeds 3 --tasks <effective> --budget-profile equal-requests \
  --provider openai-compatible --portfolio ./phase0.portfolio.toml \
  --code-scorer container \
  --gate ./phase0.gate.toml \
  --output ./results/phase0-eq/
```

`phase0.portfolio.toml` üç bölümdür: `[[models]]` tam olarak `ModelConfig`
anahtarlarını taşır (§7.3), `[generation_quality]` A kolunun sıralamasını verir
(her enabled model için zorunlu), `[judge]` portföy dışındaki hakem modelidir ve
`id` alanı `phase0.gate.toml`'daki `blind_judge_model` ile **aynı** olmalıdır
(§15.1.13). Örnek iskelet `bench/phase0/src/portfolio.rs` başlığındadır.

Koşu başlamadan provider bir kez `GET {endpoint}/models` ile yoklanır: sağlıklı
değilse hiçbir kol koşmaz, hiçbir artefakt yazılmaz (exit 1). `code` ailesi
koşulacaksa `--code-scorer container` zorunludur; mock skorlayıcı gerçek koşuda
reddedilir (exit 2), çünkü mock `code` doğruluğu ölçüm sayılamaz (§15.1.12).
İstemci `reqwest` + `rustls` üzerinden `http://` ve `https://` konuşur; bu portföydeki yerel Ollama uç noktaları `http://` üzerindedir.

## 6. CI duman testi — ölçüm değil

```bash
cargo run -q -p converge-cli -- benchmark run --provider mock --tasks 5 \
  --dataset ./datasets/phase0.jsonl \
  --arms panel-rank,panel-verify-only
```

`--dataset` §15.1.9 tablosunda yazmıyor ama §15.1.12/6 gereği zorunludur: mock koşu da
aynı yükleyiciyi kullanır, `--tasks 5` ilk 5 görevdir. Yalnız akışın çalıştığını gösterir;
çıktısı hiçbir zaman ölçüm sayılmaz (§15.1.11/4).

## Karar nerede okunur

`converge benchmark gate` çıkış kodları bu alt komuta özgüdür (§15.1.9):

| Kod | Anlam |
|---|---|
| 0 | `keep` veya `keep_provisional` — katman kalır |
| 10 | `remove_review_layer` / `remove_multi_model` — §15.1.8 kaldırma kapsamı uygulanır |
| 11 | `insufficient_evidence` — kapı kapanmadı |
| 2 | Veri veya yapılandırma ihlali; karar üretilmedi (§9) |

Makine-okur kaynak **`results/phase0/gate.json` → `decision`**'dır; exit kodu onun
kısayoludur. `make` kullanılırsa 10 ve 11 kendi çıkış kodunu 2'ye indirger — CI'da
ayrım gerekiyorsa komut (veya `scripts/phase0-gate.sh`) doğrudan çağrılır.

## CI hedefi

Bugün CI (`lint` + `test` işleri) kapının **sözleşmelerini** zorunlu kılar: `fmt`,
`clippy -D warnings`, `anyhow` yasağı, `cargo test --workspace` (§14 testleri 51–54 ve
`P0-09` oracle eşdeğerliği dahil), `deny`, `audit`. Kapının kendisi gerçek ölçüm
artefaktlarını gerektirdiği için koşu sonrası tek komuttur: `bash scripts/phase0-gate.sh`;
0/10/11 kodunu koruduğu için CI'da doğrudan zorunlu kılınabilir.
