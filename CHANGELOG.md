# Changelog

## Unreleased

## v0.6.0 — 2026-12-11

- Resume rebuilds a checkpoint from recorded replies, including at an exhausted request quota. Resume and replay use the recorded decision configuration. SQLite commits the terminal status and result together.
- Each provider attempt consumes a dispatch slot. Missing input and output counters are estimated independently and stored with the reply. Legacy SQLite databases upgrade through an additive migration. The CLI can read stored results after migration. Replay and recovery of unfinished runs require the recorded code version.
- The CLI and engine reject unsupported JSON Schema keywords before execution when the built-in validator is enabled.
- Dataset resume checks an input fingerprint. The majority comparison waits for the generation panel and persists its chosen result for replay.
- The Phase 0 code scorer limits CPU, memory and processes, and explicitly removes named containers after completion or timeout.
- Profile updates use external validation or a reference answer as ground truth. The SQLite loaders check round numbers before converting them to `u8`.
- **Dependency & security updates**:
  - Updated `serde_json` (`1.0.154` → `1.0.157`, resolving `RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`, `RUSTSEC-2026-0659`) and `serde` / `serde_core` / `serde_derive` (`1.0.229` → `1.0.230`, moving off yanked `1.0.229`).
  - Documented upstream advisory ignores in `deny.toml` and `.cargo/audit.toml` for `sqlx-sqlite` (`RUSTSEC-2026-0459`, requires Rust 1.88+ for `libsqlite3-sys >= 0.39`) and inactive `sqlx-mysql` (`RUSTSEC-2023-0071`).
- **CI workflow**:
  - Updated `.github/workflows/ci.yml` to run `cargo audit` directly via `taiki-e/install-action@cargo-audit` under least-privilege `permissions: contents: read` (avoiding `checks: write` permission errors).
- **Non-verifiable `Hybrid` tuning measurement (`scripts/measure-non-verifiable.sh`)**:
  - Added optional `SYNTHESIS_MAX_QUALITY_GAP` and `EARLY_STOP_AGREEMENT` overrides to `scripts/measure-non-verifiable.sh`.
  - Repeated the 30-task (`15` analysis + `15` generation) local Ollama (`gemma2:9b` + `llama3.1:8b` + `mistral:7b`, blind judge `qwen2.5:14b-instruct`) comparison on `v0.5.3` with `early_stop_agreement = 0.85` and `synthesis_max_quality_gap = 1.5`: **9/30 (30%)** tasks converged early in Round 1, lowering `adaptive_hybrid` mean tokens (`9629.4 → 8625.3`, **-10.4%**) and latency (`104.1 s → 86.3 s`, **-17.0%**) with `0` `context_overflow` events while raising `adaptive_hybrid` blind score overall (`8.100 → 8.550`) and on Generation (`7.267 → 8.200`, `+0.933`). Results continue to confirm `SingleBest` (`247` tokens, score `8.267`) as the right default for validator-less `Generation`, and motivate tighter `synthesis_max_quality_gap` (e.g. `0.5`) when synthesis should fire only on near-ties.

## v0.5.3 — 2026-12-10

`Cargo.toml` workspace version is `0.5.3`; this patch release fixes validator subprocess isolation under CI color/coverage environments.

### Highlights

- **Validator `cargo` isolation and ANSI stripping (`CodeCompile`, `CodeTest`)**:
  - Pass `--color never` and `CARGO_TERM_COLOR=never`, and clear inherited `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, and `CARGO_TARGET_DIR` when spawning host candidate `cargo check` / `cargo test` processes.
  - Strip ANSI CSI escape sequences in `compiler_excerpt` and `panic_excerpt` and filter `error: process didn't exit successfully` so `failed_checks_carry_the_reason` reliably captures compiler diagnostics even under `CARGO_TERM_COLOR=always` and `cargo llvm-cov`.

## v0.5.2 — 2026-12-10

`Cargo.toml` workspace version is `0.5.2`; this release adds prebuilt Windows binaries and improves Windows path and CI compatibility alongside the `v0.5.0`/`v0.5.1` release pipeline fixes.

### Highlights

- **Cross-platform GitHub Releases (`x86_64-linux`, `aarch64-macos`, `x86_64-windows`)**:
  - Updated macOS build runner from retired `macos-14` to `macos-15` and replaced Python 3.11-only `tomllib` in `Cargo.toml` version verification with a Python 3.8+-compatible stdlib parser.
  - Added `windows-latest` (`x86_64-windows`) release build producing `converge-v*-x86_64-windows.zip` (containing `converge.exe`, `README.md`, `LICENSE`, and `config/converge.example.toml`) plus matching `.sha256` checksum.
- **Windows path and executable lookup ergonomics**:
  - `config`: `expand_tilde` falls back to `%USERPROFILE%` when `$HOME` is unset and expands `~\…` as well as `~/…`.
  - `converge doctor`: `executable_exists` resolves `PATHEXT` extensions (e.g. `.exe`, `.cmd`, `.bat`) on Windows when checking `[validators].command` executables.

## v0.5.1 — 2026-12-10

`Cargo.toml` workspace version is `0.5.1`; this maintenance release hardens `converge init`, `converge models`, and `converge runs events` following a fresh-eyes review of `v0.5.0`.

### Highlights

- **`converge models --check` & dynamic table alignment**:
  - Enabled models with missing/empty `api_key_env` variables now report `"missing <VAR>"` and exit `1` under `converge models --check` (matching `converge doctor`), instead of silently skipping with exit `0`.
  - Enabled model endpoints are probed concurrently via `tokio::task::JoinSet` rather than sequentially.
  - Table rendering computes dynamic column widths from headers and rows so long env var names (such as `ANTHROPIC_API_KEY (missing)`) and `[clamped]` context indicators remain aligned.
- **`converge init` guards & hints**:
  - Refuses directory targets with a clear `Config` error (exit `2`), even when `--force` is passed.
  - Prints `converge --config <path> doctor --skip-network` in the next-step hint whenever `--output` specifies a non-default path.
- **`converge runs events` empty-filter output**:
  - Emits `no matching events` when `--kind` or `--round` filters match zero rows.

## v0.5.0 — 2026-12-10

`Cargo.toml` workspace version is `0.5.0`; this minor feature release adds DESIGN §3.6 pre-request `context_window` clamping & overflow guards, CLI portfolio scaffolding and inspection commands (`init`, `models`, `runs events`), and full English localization (`migrations/20260101000000_init.sql` schema and `templates::VERSION = "1"` remain unchanged).

### Highlights

- **Pre-request `context_window` clamping & overflow guards (DESIGN §3.6)**:
  - `budget` & `request`: added `PROMPT_FRAMING_OVERHEAD` (16), `CONTEXT_SAFETY_MARGIN` (64), `MIN_OUTPUT_TOKENS` (256), `est_prompt`, `est_prompt_with`, `fit_context_window`, `fit_request_context`, and `request::apply_context_window`; `config` rejects `context_window == 0` under rule 2.
  - Orchestration & phases: generation, review/judge, revision, and synthesis clamp `max_output_tokens` when `prompt_tokens + max_output_tokens > context_window`, or skip the provider call and `llm_requests` row before execution when headroom drops below `MIN_OUTPUT_TOKENS`, emitting `context_overflow` events (including live `RunStream` delivery for generation) and setting `Flag::ContextOverflow` identically in `drive` and `replay`. Total generation overflow fails cleanly with `ProviderError::ContextOverflow`.
  - Storage & CLI: `storage::discard_round` clears `context_overflow` rows for the discarded round on resume; `converge doctor` adds a non-fatal `context_windows` warning when any enabled model has `context_window < budget.max_output_tokens`.
- **CLI ergonomics (`converge init`, `converge models`, `converge runs events`)**:
  - `converge init`: scaffolds validated `converge.toml` portfolios for `--preset local`, `mixed`, and `cloud` (refuses overwrite without `--force`).
  - `converge models`: displays configured portfolio models, `api_key_env` readiness, and `[clamped]` `context_window` warnings (`--enabled-only`, `--json`, and optional `--check` live `/models` probing).
  - `converge runs events <run-id>`: prints chronological `run_events` rows from SQLite (`--kind`, `--round`, `--json`) via `storage::load_event_log`.
- **Full English localization**:
  - Localized all CLI output, dataset/benchmark Markdown reports, `config/converge.example.toml`, scripts, `README.md`, `docs/`, `TASKS.md`, and `DESIGN.md` to English while keeping every DESIGN implementation-note symbol and frozen `phase0.gate.toml` hash intact.

## v0.4.1 — 2026-12-10

`Cargo.toml` workspace version is `0.4.1`; this maintenance release resolves all security, decision/replay parity, provider routing, CLI/`doctor`, and CI/script findings from the post-`v0.4.0` full-codebase audit (`migrations/20260101000000_init.sql` schema and `templates::VERSION = "1"` remain unchanged).

### Highlights

- **Security and sandbox hardening**:
  - `converge-providers`: `http::build_client` disables HTTP redirects (`RedirectPolicy::none()`), `EndpointEntry::fmt` redacts `api_key`, empty/whitespace/`\r`/`\n` `api_key_env` names are rejected, `retry_after_ms` uses saturating multiplication, `Endpoint::parse` rejects `?`, `#`, ASCII whitespace, control characters, and unbracketed colons, and link-local ranges (`169.254/16`, `fe80::/10`, cloud metadata) are excluded from `is_private_ip`.
  - Container sandbox (`container_user_command`, `container_test_command`, `container_command`): adds `--cap-drop ALL` and `--security-opt no-new-privileges:true`; maps UID `0` directory owners to `65534:65534` (`nobody`); validates `command_image` against flag/whitespace injection (`validate_command_image`); writes `stdin` concurrently via `tokio::join!` inside `run_with_timeout_and_input` to avoid >64 KB pipe deadlocks.
- **Decision logic, partial revision, and keyless `replay` parity**:
  - `storage`: adds `Job::Reeval` (`"reeval"`) so post-revision re-evaluation never collides with initial `Job::Round` rows in `llm_requests`; restricts `spent_with_estimator` fallback estimation/flags to `status = 'success'` rows; deletes `llm_requests` for discarded rounds in `discard_round`; preserves `Cancelled` status in `fail_run`; wraps `save_validations` in a SQLite transaction.
  - `decide` / `drive` / `replay`: scopes `ledger.exhausted()` in `decide` to `round == last_round`; ensures failed `VerifyOnly` repair runs terminate with `MaxRoundsReached`/`BudgetExhausted` instead of `Converged`; preserves unrevised candidate fallback scores during partial revision in `round_state`; keeps non-wholly-superseded pre-revision sessions and filters `Job::Judge` (`Synthesis` only) and `Job::Reeval` (`Revision` only) evaluations identically in `replay::reparse`; uses persisted `profile_snapshot` consistently across `drive` and `resume`; guards against `u8` round overflow. Adds keyless `Converge::replay_at`.
  - `converge-consensus`: enforces `min_shared_tasks` before the all-constant shortcut and clamps `1 + (k - 1) * rho <= 0` in `effective_votes`; guards non-finite and negative `review_quality` in `weights`.
- **Providers, orchestration, config, and dataset fixes**:
  - `AnthropicProvider` clamps temperature to `0.0..=1.0` and strips unsupported JSON Schema keywords (`minimum`, `maximum`, `minLength`, etc.); `GeminiProvider` skips `"thought": true` parts and validates model names; `PortfolioProvider` routes `ollama`/`ollama-native` aliases through `OpenAiCompatibleProvider` (`/v1`); all three providers share `http::probe_endpoints`.
  - `request`: fixes `backoff` retry-1 wait index and shift overflow (`max_retries <= 20`). `orchestration` & `phases`: moves `limiter.acquire` inside `JoinSet::spawn`, emits `quorum_cancelled` only when non-empty, tracks queued replacements in `replace_reviewers`, adds deadline & budget headroom checks to `synthesize`, and makes `Feedback` optional (`Option<&Feedback>`) in `revision_user_prompt`.
  - `config` & `dataset`: expands `~` on `general.profile_file`, validates `[validators]`/`[orchestration]`/`network.max_retries` bounds and resolved `ExecutionBudget` across all modes in `validate_for_run`; rejects empty `task_id` and invalid `task_type` eagerly in `dataset::load`, restricts `MajorityVote` to final-round candidates, and deduplicates `--compare --resume` caches cleanly.
- **CLI, `doctor`, release workflow, and scripts**:
  - `converge replay` uses `Converge::replay_at` without constructing providers or requiring API keys; `converge run --file --task-type` applies the task type before resolving omitted strategy/consensus defaults; `--schema` requires at least one recognized JSON Schema keyword and warns if `"json-schema"` is disabled; `dataset --compare` conflicts with `--strategy` and `--consensus`.
  - `converge doctor`: checks `general.profile_file` existence and validity, verifies Unix execute bits (`+x`) on executables, rejects directory database paths, and warns on unknown validator names.
  - CI/Release & scripts: `.github/workflows/release.yml` scopes `contents: write` to the release job, checks tag–`Cargo.toml` version parity, uses `ubuntu-22.04`, supports `--prerelease`, and tightens changelog extraction; `ci.yml` pins `RUSTUP_TOOLCHAIN: "1.85"` on the MSRV job; `phase0-run-360.sh` uses portable UTC timestamps; `measure-non-verifiable.sh` evaluates all `run_idx` repeats; `measure-verify-repair.sh` checks `termination == "converged"`.

## v0.4.0 — 2026-12-10

`Cargo.toml` workspace version is `0.4.0`; workspace crates remain `publish = false`, and release binaries are published via `.github/workflows/release.yml`.

### Highlights

- **Native Anthropic and Gemini providers (`PortfolioProvider`)**: Added `"anthropic"` (`AnthropicProvider`: `/messages` + `/models`, `anthropic-version: 2023-06-01`, `x-api-key`, `output_config.format`) and `"gemini"` / `"google-gemini"` (`GeminiProvider`: `/models/{model}:generateContent` + `/models`, `x-goog-api-key`, `systemInstruction`, `generationConfig`); extracted shared HTTP utilities in [http.rs](crates/converge-providers/src/http.rs) and wired `Engine::new` to `PortfolioProvider` for mixed portfolios across `openai-compatible`, `anthropic`, and `gemini`.
- **CLI ergonomics and `converge doctor`**:
  - `converge doctor` (`--json`, `--skip-network`): checks config validity, `api_key_env` vars, live endpoint `/models` health, Docker/host sandbox, `command` availability, and database path in one command.
  - `converge run`: added `--schema <PATH>` (passes JSON Schema file as `expected_output`) and `--format json|text`; `observability::init_tracing` writes logs to `stderr` so `stdout` JSON remains clean. Added `converge-cli` integration test suite.
- **`CommandValidator` Docker sandbox and live `VerifyOnly` repair benchmark**: `ValidatorConfig.command_image` runs `CommandValidator` inside a network-less, read-only Docker container with user UID/GID and CPU/RAM/PID limits via `/work/candidate.txt` + `stdin`. In a 50-task live Ollama (`gemma2:9b` + `llama3.1:8b` + `mistral:7b`) + Docker (`code-compile`, `code-test`, `max_rounds = 2`) run (`scripts/measure-verify-repair.sh`), Round-1 pass was **30/50 (60.0%)**, Round-2 `VALIDATION_FEEDBACK` recovery was **9/20 (45.0%)**, and overall pass rate was **39/50 (78.0%, +18.0 pp)** with `0` errors/timeouts.
- **Non-verifiable `Analysis`/`Generation` comparison and `compare_strategies --resume`**: `compare_strategies` writes incremental per-arm `<arm>-runs.jsonl` (`ComparisonRecord`) and supports `--compare --resume`. In a 30-task (`15` analysis + `15` generation from `datasets/phase0.jsonl`) live blind-judge evaluation using `qwen2.5:14b-instruct` with AB/BA position debiasing (`scripts/measure-non-verifiable.sh`), `single_best` scored **8.600** overall (**8.200** on Generation at 245 tokens/task), `majority_vote` **8.200** (763 tokens), and `adaptive_hybrid` **8.100** (earning **+13.3 pp** [4W/9T/2L] vs `single_best` and **+20.0 pp** net wins vs `majority_vote` on Analysis, at 9,629 tokens and 100% 2-round cost).
- **Evidence-driven `default_strategy_for` routing**: `Config::default_strategy_for` and `Converge::default_strategy_for` route validator-less `TaskType::Generation` tasks to `Strategy::SingleBest` under default `Adaptive` (preserving format/length compliance and ~39x lower token cost), while `Analysis`, validator-enabled `Generation`, and explicit `--strategy` / task-file choices keep `Adaptive` / the chosen strategy.
- **Constraint-preserving `Hybrid` prompts, decisive-lead synthesis gate, and Round-1 early convergence**:
  - `synthesis_user_prompt` and `revision_user_prompt` preserve `CONSTRAINTS` blocks and concise no-preamble output rules while keeping `templates::VERSION = "1"` replay compatibility.
  - Added `ConsensusConfig.synthesis_max_quality_gap` (skips synthesis when #1 leads #2 cleanly) and `ConsensusConfig.early_stop_agreement` + `convergence::early_stop_round1` (converges in Round 1 under high quality, margin, and agreement), applied identically in `drive` and `replay`.
- **GitHub Releases automation**: Added `.github/workflows/release.yml` to build `x86_64-linux` and `aarch64-macos` tarballs + `SHA256SUMS.txt` on `v*` tags and publish releases using `CHANGELOG.md` notes.

## v0.3.0 — 2026-12-10

`Cargo.toml` workspace version is `0.3.0`; workspace crates and `bench/phase0` remain `publish = false`.

### Highlights

- **HTTP timeout propagation (`HttpTimeouts`)**: `OpenAiCompatibleProvider::from_models_with_timeouts` and `Engine::new` propagate configured `connect_timeout_seconds` to `reqwest` while leaving request timeout enforcement to `request::generate` per resolved run budget; `health_check` retains its own timeout.
- **Concurrent, single-build async validation**: `CodeCompile` and `CodeTest` run asynchronously on `tokio::process` (`run_with_timeout`); `Engine::validate` validates candidates concurrently via `JoinSet` + `Semaphore` (up to 4 in parallel); enabling both `code-compile` and `code-test` shares a single `compile_and_test` build.
- **Compiler/test feedback and code extraction**: Failed `code-compile` and `code-test` runs extract `compiler_excerpt` / `panic_excerpt` into `details` and forward `VALIDATION_FEEDBACK` blocks into revision prompts; `extract_code` (`converge-core` and `bench/phase0`) selects the longest `rust`/`rs` fenced block.
- **CLI `--config` / `CONVERGE_CONFIG` and repo cleanup**: Global `--config <PATH>` and `CONVERGE_CONFIG` env var added across all subcommands; stale root `gate_proto.py` copy removed.
- **Lint and signature cleanup**: Eliminated all `#[allow(clippy::too_many_arguments)]` suppressions via `BudgetValues`, `DriveInput`, `RoundContext`, and `RevisionState`; enabled `clippy::must_use_candidate = "warn"` across the workspace and annotated 108 pure functions/methods with `#[must_use]`.
- **`code`-focused 5.0 pp Phase 0 gate and `converge benchmark import`**: Updated [phase0.gate.toml](phase0.gate.toml) for `task_families = ["code"]`, `target_delta_pp = 5.0`, and pilot-sized `min_tasks = 360` (`sha256:96b56a3348e5b3f265c932e80adca229947f5655492c3938536eefb290db93af`); added `converge benchmark import` for MultiPL-E (`humaneval-rs`, `mbpp-rs`) and Rust JSONL ingestion with §15.1.12 validation.
- **Phase 0 (`P0-10`) 360-task live measurement**: Completed 360 `code` tasks x 3 seeds on live Ollama + Docker (4,320 equal-generations + 2,160 equal-requests = 6,480 rows) producing binding `gate.json` (`decision: remove_review_layer`, exit `10`, `invalid_reasons: []`): `Δ_multi = +6.0 pp` (CI95 `[+2.8, +9.4]`, `p = 0.0004`, `p_mcnemar = 0.0079`), `n_eff = 1.6792` (`ρ̄ = 0.3933`), while peer review yielded `Δ_review = 0.0 pp` (`panel-rank = 0.6000` vs `panel-verify-only = 0.6000`, 30% fewer requests and ~2x lower latency).
- **`P0-10` hybrid routing (`default_consensus_for`)**: Added `Config::default_consensus_for`, `Converge::default_consensus_for`, and `Converge::load_task_file`; CLI (`converge run`) and dataset runners route verifiable `TaskType::Code` tasks with enabled validators to `ConsensusMode::VerifyOnly` by default while preserving `Hybrid` / `RankOnly` for non-verifiable task types and explicit overrides.
- **Built-in `command` and `json-schema` validators**: Added `ValidatorConfig.command` (`CommandValidator`) and zero-dependency `JsonSchemaValidator` as built-in validators in `converge-core`.
- **`VerifyOnly` verify-and-repair loop**: When all candidates fail validation in `VerifyOnly` mode and `round < max_rounds`, `Engine::drive` runs direct `revise` repair with `VALIDATION_FEEDBACK` without peer review, and `decide`/`replay` share identical `Converged` / `MaxRoundsReached` / `BudgetExhausted` termination rules.

## v0.2.0 — 2026-12-07

`Cargo.toml` workspace version is `0.2.0`; workspace crates and `bench/phase0` remain `publish = false`.

### Highlights

- **Modular consensus crate (`crates/converge-consensus`)**: Extracted 10 pure consensus modules (`ranking`, `weights`, `quality`, `agreement`, `convergence`, `revision`, `synthesis`, `reviewers`, `effective_votes`, `selection`) into a standalone crate re-exported by `converge-core`; added `agreement::majority_winner` for §4.3.2 cluster-majority selection.
- **Pluggable validation (`Validator`, `CodeTest`)**: Added async `Validator` trait, `Converge::register_validator`, and `CodeTest` (`code-test`) running inline/external `#[test]` suites inside hardened Docker sandboxes (`Skipped` when 0 tests run).
- **Library and streaming API**: Added `ExecuteOptions`, `Converge::execute_with_options`, `Converge::execute_stream` (`RunStream` / `ProgressEvent` + `parse_failed` events), `Converge::list_runs`, and `converge run --progress`.
- **Pluggable token estimation (`TokenEstimator`)**: Added `ConservativeByteEstimator`, zero-dependency `SubwordHeuristicEstimator`, and `Converge::set_token_estimator` wired through `Ledger`, `replay`, and `storage::spent_with_estimator`.
- **Adaptive selector, online learning, guided decoding, and calibration**: Wired `utility::utility` + `StdRng` ε-greedy selection, evidence-backed online profile updates with atomic `profiles.json` saving (`save_profiles`), `response_format` schema forwarding for `structured_output = true`, `dataset::ece`, and `effective_votes_ratio` band discounting.
- **Storage, routing, and resilience**: Split `storage/` into focused modules (`mod`, `runs`, `candidates`, `requests`, `tests` + schema contract test); keyed endpoint clients by `endpoint_id` (`ModelConfig.id`); added incremental `dataset --resume` and `--limit`; removed `let`-chains for MSRV 1.85 compatibility.
- **`P2-10` equal-budget 3-arm comparison**: Added `Converge::compare_strategies` (`SingleBest`, `MajorityVote`, `AdaptiveHybrid`) and `converge dataset --compare --runs 3`.
- **Phase 0 real pilot v2 & gate fix**: Fixed `bench/phase0/src/gate.rs` to read `delta_multi` from step-2 `equal-requests` scores and infer model families correctly; completed 50 tasks x 3 seeds real Ollama + Docker pilot v2.

## v0.1.0 — 2026-12-05

Initial MVP release (`Cargo.toml` version `0.1.0`, `publish = false`).

### Highlights

- **Core (`converge-core`)**: `execute`/`resume`/`replay`, round loop (`Engine::drive`), quality gate, convergence, synthesis and fallback chain, SQLite persistence (8 tables), and `run_events` event logging.
