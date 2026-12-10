# Architecture

This document summarizes the crate layers, run lifecycle, and persistence model of `converge` v0.5.2. Normative rules live in [`DESIGN.md`](../DESIGN.md) §6–§13; only the current implementation structure is outlined here.

## 1. Layers

Dependency direction is strictly unidirectional: a layer knows only the layers below it (DESIGN §6.3). The provider layer has no knowledge of consensus algorithms, and storage has no knowledge of decision logic.

```
converge-cli          command tree, JSON reports, live stream (--progress), SIGINT
     │
converge-core         public API + engine, round loop, decision/replay, modular storage, validators
     ├──────────► converge-consensus   pure consensus algorithms (ranking, weights, gate, synthesis, agreement)
     ├──────────► converge-providers   openai-compatible / anthropic / gemini clients, PortfolioProvider, MockProvider, endpoint rules
     └──────────► converge-models      shared data models, error types, exit codes
```

`bench/phase0` is a separate crate running the Phase 0 decision gate (`converge benchmark`); it depends on `converge-models` and `converge-providers`, never on `converge-core`.

In v0.2.0, pure consensus algorithms were extracted into `converge-consensus` and re-exported by `converge-core`; streaming (`RunStream`), custom `Validator` registration (`register_validator`), and pluggable `TokenEstimator` (`set_token_estimator`) are part of the public API.

## 2. `converge-core` Modules

| Module | Responsibility |
|---|---|
| `api` | `Converge`/`Engine`, `execute`/`drive`/`resume`, `replay`/`replay_at`, transition stops |
| `config` | TOML schema and §10 validation, budget resolution (`CLI > Task.budget > TOML`) |
| `orchestration` | Generation phase: parallel requests, quorum and cancellation, candidate capture |
| `reviewers` | Reviewer pool and deterministic panel selection |
| `visible` | Per-reviewer visible candidate set and permutation |
| `review` | `review` prompt template and strict JSON parsing |
| `ranking` | Normalized ranks from reviewer orderings, `RankGroup` |
| `weights` | Reviewer weights and aggregation of `r̄`/`consensus_score` |
| `quality` | `quality_score`, truncated cap, and quality gate |
| `agreement` | `rater_agreement`, `answer_agreement` |
| `effective_votes` | Effective independent panel vote count (`n_eff`) |
| `revision` | Revision and re-eval under critical disagreement |
| `convergence` | Round stopping condition |
| `synthesis` | Pairwise synthesis verdict and fallback chain |
| `rubric` | Rubric resolution and weight normalization |
| `templates` | Prompt template versioning and snapshot verification |
| `dataset` | JSONL dataset batch runner, `runs.jsonl`/`report.md` |
| `seeding` | `profiles.json` seeding (§3.1) |
| `selection` | §4.2.7 final ordering (`ValidationFirst` / `RankFirst`) |
| `budget` | Request/token accounting, `request_floor`, growth reserve |
| `concurrency` | Per-endpoint semaphore limits |
| `request` | Logical LLM request: retries, idempotency key, `llm_requests` persistence |
| `storage` | SQLite setup, migrations, task/run/candidate/session persistence |
| `validators` | `code-compile`, `code-test`, `command`, and `json-schema` validators + §4.6 score |
| `data` | Untrusted data blocks: nonces, delimiter escaping, `max_data_chars` |
| `utility` | Selection utility `U` and ε-greedy choice |
| `text` | Snake-case enum/schema names |

## 3. Run Lifecycle

`Converge::execute(task)` → `Engine::execute` (persists run/task rows) → `Engine::drive`. `Converge::resume(run_id)` enters the same `drive` loop from recorded rows so round loop, synthesis, decision, and persistence remain unified.

```
open run ─► round loop:
             1. stop_if_done      interrupted / cancelled row / run timeout
             2. generation        candidates, llm_requests
             3. validation        candidates.validation
             4. review            review_sessions, evaluations (skipped in VerifyOnly / verified single-code / SingleBest)
             5. decision          r̄, quality, agreement, revision/re-eval
             6. convergence       stopping reason (or advance round)
stop ────► synthesis (Hybrid, once) ─► fallback ─► results + runs checkpoint
```

- **Task-type default routing (`P0-10` & non-verifiable policy):** With enabled validators, `TaskType::Code` tasks default to `VerifyOnly` via `Config::default_consensus_for`; when all candidates fail validation and `round < max_rounds`, subsequent rounds run direct repair (`revise` with `VALIDATION_FEEDBACK`) skipping peer review. Validator-less `TaskType::Generation` tasks default to `Strategy::SingleBest` under `Adaptive` via `Config::default_strategy_for`; `Analysis` tasks keep `Adaptive` + `Hybrid` (CLI flags `--strategy`/`--consensus` or task files override explicitly). `ConsensusConfig.synthesis_max_quality_gap` skips synthesis on decisive leads, and `early_stop_agreement` enables Round-1 convergence.
- **Transition stops:** `stop_if_done` checks SIGINT (`interrupted`), `runs.status = cancelled`, and run deadline between phases. Active phases complete cleanly; cancellation returns `Cancelled` (exit 7) and run timeouts persist `failed`/`timeout` (`Timeout`, exit 5). Both leave checkpoints resumable via `runs resume`.
- **Resume:** Loads `runs.current_round`, `profile_snapshot`, candidates, sessions, `llm_requests.response_json`, and `model_added` events, recomputes the prior `RoundState`, and discards any partial state for `current_round`. Completed runs return the stored result; cancelled runs fail with `Cancelled`.
- **Replay:** The decision layer runs as a pure function over recorded config, task, candidates, sessions, and `profile_snapshot` (`Converge::replay_at` opens SQLite directly without building providers or reading API keys). Replies are read from `llm_requests` (`round`, `reeval`, `judge`); any field divergence returns `ReplayMismatch` (exit 8, printed with `--diff`). Matching replay exits 0.

## 4. Concurrency

- Requests within a phase execute concurrently (generation, reviewers, synthesis judges); permits are bounded per endpoint and globally by `max_parallel_requests`: effective concurrency is `min(endpoint_limit, global)`. Models sharing an endpoint share its semaphore with `endpoint_limit = min(max_concurrency of enabled models on endpoint)`.
- Storage row ordering is deterministic and independent of response arrival order: jobs are dispatched in fixed round/panel order and results are committed in that order.
- `max_requests` is enforced before dispatching requests (including retries and format repairs). Token accounting closes once the response is stored or estimated on unreported successes.
- Before every dispatch (generation, review/judge/format-repair, revision, synthesis), `apply_context_window` checks `est_prompt + max_output_tokens <= context_window` using the active `TokenEstimator`, clamps `max_output_tokens` to `context_window - est_prompt - 64` when needed, and skips the request without writing `llm_requests` (recording `context_overflow`) if fewer than `256` output tokens remain.

## 5. Persistence

The SQLite schema lives in `migrations/20260101000000_init.sql` across DESIGN §11.1's eight tables: `tasks`, `runs`, `candidates`, `review_sessions`, `evaluations`, `llm_requests`, `run_events`, and `results`. Until v1, the schema remains in a single initial migration; schema edits reject mismatched databases by checksum. Post-v1 schema changes will add incremental migrations.

- Without `general.database`, runs use an in-memory SQLite database and persist nothing to disk (§10 rule 20); `runs list/show` and `replay` require `general.database`.
- Connections run in WAL mode; graceful shutdown and timeouts run `PRAGMA wal_checkpoint(TRUNCATE)`.
- `runs.status` values: `pending`, `running`, `completed`, `failed`, `cancelled`. `runs.termination` captures §7.7 outcomes; `results` rows exist for completed runs only.

## 6. Validation Sandbox

`code-compile` provides compilation evidence, not execution evidence; `code-test` runs `cargo test --offline`. `sandbox = "none"` runs validators on the host (development/testing); `sandbox = "container"` runs `code-compile`, `code-test`, and `command` inside hardened Docker containers (with `[validators].command_image` or the pinned Rust image, `/work/candidate.txt`, and concurrent `stdin` streaming): `--network none`, `--read-only` + `--tmpfs /tmp`, `--cap-drop ALL --security-opt no-new-privileges:true`, mount owner `--user` (mapping root UID `0` to `65534:65534`), `--cpus 1 --memory 256m --pids-limit 128`, and forced container cleanup on timeout. `timeout_seconds` applies in both modes.

## 7. Observability

JSON `tracing` output filtered by `RUST_LOG` writes to `stderr` (`converge-cli`, `observability::init_tracing`) to keep `stdout` clean for JSON results; `run_events` records lifecycle events (`run_id`, `round`, `kind`, `payload`) including phase latency/token/agreement metrics, `reviewer_replaced`, `reviewer_pool_exhausted`, and `injection_detected`.

## 8. Boundaries

- `openai-compatible`, `anthropic`, `gemini`, and `ollama` (`openai-compatible` over `/v1`) providers use `reqwest` + `rustls` over `http://` and `https://` (connection-pooled, `RedirectPolicy::none()`, no OpenSSL).
- Single-process, single-SQLite-file execution; distributed coordination and semantic/embedding clustering belong to future releases.
