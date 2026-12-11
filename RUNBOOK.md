# Phase 0 Run Steps (§15.1.9, task `P0-10`)

An executable companion to DESIGN §15.1.9 for this repository: the table states *what* runs; this document specifies *in what order, against which files*, and the **freeze point**. The binding decision record lives in `TASKS.md` §"Phase 0 — binding decision record".

## Prerequisites

| Requirement | Rationale | Status |
|---|---|---|
| `datasets/phase0.jsonl` | Steps 1–2 read the same dataset; requires >= `min_tasks_effective` tasks per family | `PR-01` ready: 50 `code` + 50 `generation` tasks; extendable to `360+` `code` tasks via `converge benchmark import` from MultiPL-E (`humaneval-rs`, `mbpp-rs`) or Rust JSONL sources |
| Real provider + scorer | `--provider mock` only verifies flow; mock runs are invalidated by rule [4] (§15.1.11/4) | `--provider openai-compatible` + `--portfolio` wired (`phase0.portfolio.toml`); blind judge (`PR-02`) and container `code` scorer (`PR-03`, `rust:1.85-slim@sha256:9f841bbe…`) active. The live 360 `code` task x 3 seed Ollama+Docker run (`scripts/phase0-run-360.sh`, output `results/phase0-code-360/`) completed and produced binding `gate.json` (`decision = remove_review_layer`, exit 10). |
| `phase0.gate.toml` | Thresholds must be committed **before** the run; hash becomes `gate_config_hash` | Frozen and committed (`task_families = ["code"]`, `target_delta_pp = 5.0`, `min_tasks = 360`, `sha256:96b56a33…`); `blind_judge_model` bound to real judge model (`qwen2.5:14b-instruct`). |

Commands below invoke Cargo directly from the repository root rather than assuming an installed binary (`cargo run -q -p converge-cli -- benchmark …`).

## 0. Pilot — Sizing `N`

```bash
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,panel-rank --seeds 3 --tasks 50 \
  --output ./results/phase0-pilot/
```

Because two families run, two pilots are emitted: `pilot-code.json` and `pilot-generation.json` (`σ̂_d`, `π̂_d`; no decision field). Single-family runs emit `pilot.json`. Pass `--gate ./phase0.gate.toml` to record the gate threshold hash inside `summary.json`.

## 0b. Compute `min_tasks` — Does Not Decide

```bash
cargo run -q -p converge-cli -- benchmark gate --dry-run \
  --pilot ./results/phase0-pilot/pilot-code.json --gate ./phase0.gate.toml
cargo run -q -p converge-cli -- benchmark gate --dry-run \
  --pilot ./results/phase0-pilot/pilot-generation.json --gate ./phase0.gate.toml
```

Prints `min_tasks: computed 442 -> rounded 450 -> floor 150 -> effective 450` and `gate_config_hash`. `min_tasks` is a **single** number (§15.1.5), while `σ̂_d` varies per family: freeze the **larger** `effective` value so statistical power holds on the weaker family. Whichever pilot produces the winning `effective` is passed as `--pilot` in step 4; otherwise invalidation [7] fails recomputation and leaves the gate open.

## 0c. Freeze and Commit — Binding Hash From Here

1. Set one line in `phase0.gate.toml`: `min_tasks = <effective>` (replacing any commented placeholder).
2. `git add phase0.gate.toml && git commit` — commit thresholds and `min_tasks` **together**.
3. `sha256sum phase0.gate.toml` (macOS: `shasum -a 256 phase0.gate.toml`) — must match `gate.json.provenance.gate_config_hash` byte-for-byte; record it in `TASKS.md`.

Make **no** edits to `phase0.gate.toml` after this commit: any change invalidates the measurement (§15.1.11/3) and requires re-running all steps from scratch.

## 1–2. Benchmark Arms

```bash
# 1. equal-generations: A, B, C, D
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,single-self-consistency,panel-verify-only,panel-rank \
  --seeds 3 --tasks <effective> --budget-profile equal-generations \
  --gate ./phase0.gate.toml \
  --output ./results/phase0/

# 2. equal-requests: A and D only — source of Δ_multi
cargo run -q -p converge-cli -- benchmark run \
  --dataset ./datasets/phase0.jsonl \
  --arms single-best-of-n,panel-rank \
  --seeds 3 --tasks <effective> --budget-profile equal-requests \
  --gate ./phase0.gate.toml \
  --output ./results/phase0-eq/
```

`<effective>` is the **0b output**, never chosen manually; both steps must run identical `N` (otherwise Δ values are incomparable, invalidation [4]). Passing `--gate` is required by rule [3] so `summary.json` records `gate_config_hash`. `--seeds 3` must match `seeds = 3` in `phase0.gate.toml` (G1).

## 3–5. Matrix, Gate, and Report — Single Command

```bash
PILOT=./results/phase0-pilot-v2-eq/pilot-code.json bash scripts/phase0-gate.sh
```

The script runs `matrix` (step 3), `gate` (step 4), and `--report` (step 5) in sequence from the repository root; paths/filters override via `RESULTS`, `EQ_RESULTS`, `GATE_CONFIG`, and `FAMILIES` (defaults come from `task_families` in `$GATE_CONFIG`, currently `["code"]`, `target_delta_pp = 5.0`, `min_tasks = 360`). `PILOT` is **required** to populate `gate.json.power` and verify [7].

## External Benchmark Import (`converge benchmark import`)

`phase0.gate.toml` targets the `code` family (`target_delta_pp = 5.0`, `min_tasks = 360`). To expand the initial 50 `code` tasks to 360+ using MultiPL-E (`humaneval-rs`, `mbpp-rs`) or general Rust JSONL sources:

```bash
cargo run -q -p converge-cli -- benchmark import \
  --input ./external-humaneval-rs.jsonl \
  --output ./datasets/phase0.jsonl \
  --id-prefix humaneval- \
  --append \
  --limit 310 \
  --emit-mutants ./bench/phase0/tests/mutants.json
```

`import` validates every row against §15.1.12 (`dataset::validate`) before writing; `--append` skips duplicate `task_id` entries; `--emit-mutants` emits starter mutant stubs to populate and verify via `python3 scripts/check-phase0-mutants.py`.

## Live Run — Portfolio File

Steps 1–2 require two extra flags for live execution:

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

`phase0.portfolio.toml` has three parts: `[[models]]` using `ModelConfig` keys (§7.3), `[generation_quality]` ranking for arm A (required for every enabled model), and `[judge]` naming the out-of-portfolio blind judge matching `blind_judge_model` in `phase0.gate.toml` (§15.1.13). See the header of `bench/phase0/src/portfolio.rs` for an example skeleton.

Before any arm starts, the provider probes `GET {endpoint}/models` once; an unhealthy endpoint aborts with exit 1 before writing any artifacts. `--code-scorer container` is mandatory whenever `code` tasks run with real providers (mock scoring is rejected with exit 2 per §15.1.12). HTTP transport uses `reqwest` + `rustls` over `http://` and `https://`.

## 6. CI Smoke Test — Not a Measurement

```bash
cargo run -q -p converge-cli -- benchmark run --provider mock --tasks 5 \
  --dataset ./datasets/phase0.jsonl \
  --arms panel-rank,panel-verify-only
```

Validates end-to-end pipeline wiring only; mock output never constitutes gate evidence (§15.1.11/4).

## Reading the Gate Decision

`converge benchmark gate` exit codes are specific to this subcommand (§15.1.9):

| Code | Meaning |
|---|---|
| 0 | `keep` or `keep_provisional` — layer retained |
| 10 | `remove_review_layer` / `remove_multi_model` — apply §15.1.8 removal scope |
| 11 | `insufficient_evidence` — gate did not settle |
| 2 | Data or config violation; no decision produced (§9) |

The machine-readable source of truth is **`results/phase0/gate.json` → `decision`**; the exit code mirrors it (`make` collapses 10 and 11 to 2, so CI calls the binary or `scripts/phase0-gate.sh` directly).

## Docker scorer check

Run the CI integration check with a Docker daemon and access to the pinned image.

```bash
cargo test -p converge-bench-phase0 --locked docker_scorer_removes_a_timed_out_container -- --ignored
```

The test checks a passing solution and verifies that a timed-out named container is removed. The scorer applies a one-CPU, 256 MiB and 128-process limit.

## CI Target

CI (`lint` + `test` jobs) enforces the gate's contracts (`fmt`, `clippy -D warnings`, no `anyhow` on the library surface, `cargo test --workspace` including §14 tests 51–54 and `P0-09` oracle parity, `deny`, and symbol/term checks). Running the gate itself post-benchmark is a single command: `bash scripts/phase0-gate.sh`.
