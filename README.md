# Converge

A multi-model consensus runner that sends a task to a portfolio of language models, scores and ranks their candidates through peer reviewers, measures agreement, and optionally synthesizes a single result. Every run is recorded in SQLite. `replay` recomputes a compatible decision from the recorded rows, and `runs resume` continues an interrupted run from its checkpoint using the recorded decision configuration.

The normative specification is [`DESIGN.md`](DESIGN.md) (v1.3.26); the implementation checklist is [`TASKS.md`](TASKS.md); the benchmark runbook is [`RUNBOOK.md`](RUNBOOK.md); the profile-seeding specification is [`PROFILE-SEEDING.md`](PROFILE-SEEDING.md). This README covers overview and usage only.

## Status (v0.6.0)

Release notes: [CHANGELOG.md](CHANGELOG.md).

| Area | Status |
|---|---|
| `init`, `models`, `run`, `replay`, `runs (list/show/events/resume/cancel)`, `validate`, `doctor` | Working (`init --preset local\|mixed\|cloud`, `models --check/--enabled-only`, `runs events --kind/--round`, `--strategy`, `--consensus`, `--schema`, `--format`, `--progress`, `--config`; `replay` and `runs` history require no API keys) |
| Round loop: `SingleBest`, `PanelRank`, `FullConverge`, `VerifyOnly`; review, quality gate, revision/re-eval, synthesis, fallback | Working (`code` tasks with enabled validators default to `VerifyOnly`, validator-less `generation` tasks route to `SingleBest` via `default_strategy_for`, `analysis` and explicit selections run `Hybrid`/`Adaptive`; `synthesis_max_quality_gap` and `early_stop_agreement` are configurable; `Job::Reeval` preserves partial-revision fallback scores and matches `replay`) |
| Public API | `execute`, `execute_with_options`, `execute_stream` (`RunStream` / `ProgressEvent`), `list_runs`, `register_validator`, `set_token_estimator`, `with_provider`, `compare_strategies`, `replay`, `replay_at`, `resume`, `cancel` |
| Persistence: 8 modular SQLite tables, WAL, checkpoint, `model_id`-keyed idempotency, graceful shutdown (`Ctrl-C`), run timeout | Working |
| Providers | Runtime routing across `openai-compatible`, native `anthropic` (`Messages API`), native `gemini` (`generateContent`), and `ollama` (`openai-compatible` over `/v1`) via `PortfolioProvider` (`http://` and `https://`, `reqwest` + `rustls`, `RedirectPolicy::none()`); `endpoint_id` (`model_id`) keying lets one upstream `model_name` serve on multiple endpoints |
| Validation | `Validator` trait (`register_validator`), built-in `code-compile`, `code-test`, `command`, and `json-schema`, `sandbox = "none"` (host) or `"container"` (Docker; optional `command_image` for `command`) |
| Phase 0 benchmark harness (`bench/phase0`, `converge benchmark`) | Complete (`P0-10` done): 360 `code` tasks x 3 seeds live Ollama+Docker run produced binding `remove_review_layer` (exit 10; `Δ_multi = +6.0 pp`, `p = 0.0004`, `Δ_review = 0.0 pp`, `n_eff = 1.6792`) |

The workspace comprises 5 library/application crates plus `bench/phase0`: pure consensus algorithms live in `converge-consensus`; orchestration, evaluation, storage, budget accounting (`TokenEstimator`), and validators live in `converge-core`.

## Repository Layout

```
crates/converge-models/     Shared data models, error types, and exit codes
crates/converge-providers/  openai-compatible / anthropic / gemini clients, PortfolioProvider, MockProvider, endpoint rules
crates/converge-consensus/  Pure consensus algorithms (ranking, weights, gate, synthesis, agreement)
crates/converge-core/       Public API, round loop, decision/replay, modular storage, TokenEstimator, Validators
crates/converge-cli/        `converge` binary (`--progress` stream) and JSON reports
bench/phase0/               Phase 0 decision gate (benchmark, scorer, gate)
migrations/                 SQLx migrations (schema §11.1)
config/                     Validated example config: `config/converge.example.toml`
docs/                       architecture, algorithms, providers
```

## Installation

Prebuilt release archives (`x86_64-linux`, `aarch64-macos`, and `x86_64-windows`) with `SHA256SUMS.txt` are published on [GitHub Releases](https://github.com/genc-murat/converge/releases).

To build from source instead (requires Rust 1.85 and edition 2024, `rust-toolchain.toml`), run from the repository root:

```bash
cargo build --release
target/release/converge --help
```

## Quick Start

1. Generate a starter portfolio with `converge init` or copy the example config, then adjust endpoints as needed. Sections are specified in full; any omitted section uses its defaults (§7.9/§10):

```bash
converge init --preset local
# or: cp config/converge.example.toml converge.toml
```

Each model carries its own `endpoint` and `family`; `id` is the portfolio key while `model` is the upstream wire name (`api_key_env` reads the secret from the environment when set). Configuration requires at least 3 enabled models (§10); `minimum_model_diversity` targets distinct families and records `reviewer_diversity_limited` when not met.

2. Validate the config against §10 rules, run pre-flight checks, and execute a task (commands read `converge.toml` in the working directory by default; override via `--config <path>` or `CONVERGE_CONFIG`):

```bash
converge validate converge.toml
converge doctor --skip-network
converge run --task "Summarize the incident report in three paragraphs." --max-rounds 3 --format text
```

`run` prints JSON to stdout (`answer`, `final_candidate_id`, `selected_candidates`, `unresolved_issues`, and metrics) and persists to the `results` table. The exit code reflects `termination` (table below). When `general.database` is unset, runs execute against an in-memory SQLite database and nothing is written to disk; `runs list/show` and `replay` require `general.database`.

3. Inspect recorded runs or resume interrupted ones:

```bash
converge runs list --limit 10
converge runs show <run-id>
converge replay <run-id> --diff      # recomputes from snapshots without issuing LLM requests
converge runs resume <run-id>        # resumes an interrupted run from current_round
converge runs cancel <run-id>        # marks a run cancelled; running process exits 7 at next transition
```

`Ctrl-C` triggers a graceful shutdown: the active run finishes with `Cancelled` (exit 7), checkpoints the WAL, and stays resumable via `runs resume`.

## Commands

| Command | Description |
|---|---|
| `converge init` | Generates a valid starter `converge.toml` (`--preset local\|mixed\|cloud`, `--output`, `--force`) |
| `converge models` | Lists configured portfolio models, `api_key_env` status, and `context_window` margins (`--enabled-only`, `--json`, `--check`) |
| `converge run --task T` / `--file F` | Runs one task through the portfolio; `--output`, `--format json\|text`, `--schema <JSON>`, `--task-type`, `--strategy`, `--consensus`, `--max-rounds`, `--progress` |
| `converge doctor` | Checks config, `api_key_env` vars, endpoint health (`/models`), Docker/host sandbox, validator names, `context_windows`, `command` executability (`+x`), `profile_file`, and database path (`--json`, `--skip-network`) |
| `converge replay <run-id>` | Keyless (`replay_at`) decision verification; `--output` writes JSON to a file, `--diff` prints mismatching fields |
| `converge runs list` | Recent runs (id, status, started_at, termination, truncated prompt) |
| `converge runs show <run-id>` | Prints `run_id`, `status`, `current_round`, `termination`, task, and `result` as JSON (`null` when no result) |
| `converge runs events <run-id>` | Prints recorded lifecycle events in chronological order (`--kind`, `--round`, `--json`) |
| `converge runs resume <run-id>` | Continues an interrupted run from its checkpoint |
| `converge runs cancel <run-id>` | Marks a run `cancelled` |
| `converge validate [path]` | Validates config against §10 rules (default: `converge.toml`) |
| `converge benchmark …` | Runs the Phase 0 decision gate ([`RUNBOOK.md`](RUNBOOK.md)) |
| `converge dataset --dataset D --output DIR` | Runs a JSONL dataset line-by-line with incremental `runs.jsonl` + `report.md`; `--limit`, `--strategy`, `--consensus`, `--resume`, `--compare --runs 3` |
| `converge profile --runs R --output DIR` | Seeds `profiles.json` from gate artifacts; `--arm` (defaults to the baseline arm) |

### Run guarantees

- `max_requests` counts provider dispatches, including retries and format repairs. A saved response can be reused at the cap. Token totals use reported usage and stored estimates for missing counters.
- `--schema` requires the built-in `json-schema` validator. It supports type, object and array constraints, value and numeric constraints, and schema combinations such as `anyOf`. Unsupported rules such as `pattern` and `$ref` produce a configuration error.
- Dataset `--resume` reuses records only for matching inputs. Older JSONL records without fingerprints are run again. The majority comparison saves the selected candidate as the run result.
- Existing SQLite databases receive an additive migration for dispatch and usage accounting.

## Exit Codes (§9)

| Code | Meaning |
|---|---|
| 0 | `Converged`, `MaxRoundsReached` |
| 1 | General error (storage, provider, unknown run) |
| 2 | Config validation error |
| 3 | `InsufficientCandidates` |
| 4 | `QualityGateFailed`, `CriticalDisagreement` |
| 5 | `BudgetExhausted`, `Timeout` |
| 6 | `ReplayUnavailable` |
| 7 | `Cancelled` |
| 8 | `ReplayMismatch` |

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/check-no-anyhow.sh          # enforces no anyhow on the library surface (§6.3)
python3 scripts/check_tasks_terms.py     # checks TASKS.md backticked terms exist in DESIGN.md
python3 scripts/check_design_symbols.py  # checks DESIGN implementation-note symbols exist in Rust code
```

Tests without real model dependencies use `MockProvider`; benchmark runs, live endpoints, and `code` validation in containers require Docker.

## Documentation

- [`docs/architecture.md`](docs/architecture.md) — crate layers, round loop, persistence, cancellation/timeout
- [`docs/algorithms.md`](docs/algorithms.md) — scoring, ranking, convergence, synthesis, budget
- [`docs/providers.md`](docs/providers.md) — `ModelProvider`, wire formats, retry/idempotency
