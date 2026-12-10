# Converge — Design Changelog (v1.0 → v1.3.26)

### v1.0 → v1.1 (summary)

| # | Issue | Resolution |
|---|---|---|
| 1 | Synthesis output was unverified | Synthesis undergoes judge panel; selection fallback on low score |
| 2 | Single `agreement_level` conflated two signals | Split into `rater_agreement` and `answer_agreement` |
| 3 | Fragile `Reliability` weighting and aggregation | Weights based on `review_quality`; trimmed mean/median + ranking |
| 4 | Budget defaults failed to cover round costs | Round cost model, `max_requests = 60` (corrected to **59** in v1.3.1; §3.6 table 59/72) |
| 5 | Mismatched Struct/TOML/JSON schemas | Unified schema: `family`, `context_window`, `max_requests`, `parent_id`, `finish_reason` |
| 6 | Root `examples/` and `tests/` would not build | Moved under crates; 4 crates for MVP |
| 7 | Ollama context clipping, per-model semaphore | Native Ollama provider, `context_window`, per-endpoint concurrency |
| 8 | Benchmark deferred to final phase | Benchmark moved to Phase 2; equal-budget baselines |

### v1.1 → v1.2 (summary)

| # | Finding | Resolution |
|---|---|---|
| 1 | Spec ended at 4.4 | Added unified schema, crate list, TOML, persistence, benchmark |
| 2 | Ranking + trimmed mean undefined | Defined rank-based scoring mathematics |
| 3 | Quorum cancellation could break "minimum 2 reviewers" rule | Added reviewer guarantee policy |
| 4 | Prompt injection defenses missing | Restored defenses + strict JSON parsing strategy |
| 5 | Missing policy for `finish_reason == "length"` | Partial-answer cap policy; compiler elimination for code |
| 6 | Confidence band thresholds undefined | Band thresholds + `reviewer_pool_exhausted` |
| 7 | EMA cold start stayed frozen | Prior + virtual observations + weak signal bonus |
| 8 | Replay boundary ambiguous | Replay = deterministic recomputation of the decision layer |
| 9 | Unsettled `anyhow`/`thiserror` and `sqlx` mode | Decided and documented |
| 10 | Missing budget math and equal-budget definition | Explicit calculation; equal token + equal request caps |

### v1.2 → v1.3 (preserved fixes)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Kendall W cannot be computed when reviewers rank different candidate sets | Pairwise concordance (full mode) + score-spread agreement (compact mode); cross-round tau-b is diagnostic only | 4.3, 5 |
| 2 | `minimum_quality_score` gate cannot operate on rank scale | Quality gate applies a **veto** on absolute rubric score; added `quality_score` to output; defined outcome path | 4.2, 5, 7.6 |
| 3 | Binary rank degeneracy with 3 models | Tied compact/full mode to **active candidate count**; absolute-score tie-breaker at n=2; recommended ≥4 candidates | 3.4, 4.2 |
| 4 | Synthesis comparison scale undefined | Disjoint pairwise comparison + win-rate acceptance; dropped common-set assumption | 4.7 |
| 5 | `CalibrationFactor` undefined; `review_quality` static without validators | Fixed at 1.0 in MVP; golden tasks come from Phase 2 benchmark; `uncalibrated_reviewers` flag | 3.1, 4.2 |
| 6 | Synthesis budget of "3 evaluations" impossible with 3 models | Judge count set to `min(3, m−1)`; tied to budget formula | 3.6, 10 |
| 7 | `reviewer_pool_exhausted` fired on every run with default config | Emitted only when an actual need goes unmet; compact mode allows `high` band | 3.4, 4.6 |
| 8 | Quorum conflicted with reviewer guarantees in review phase | Quorum applies to generation phase only | 3.5, 8.3 |
| 9 | Validation rules hardcoded 3-model assumption | Formula-driven checks; `minimum_reviewers >= 2`; `enabled >= 3` | 10 |
| 10 | Fallback candidate might fail external validation | Fallback prefers validated passing candidate; if all fail, `low` band + `validation_failed` | 4.7 |
| 11 | Missing reviewer pool expansion rule | Deterministic selection + `reviewer_pool_exhausted` | 3.4 |
| 12 | Reviewer renewal selection non-deterministic | Deterministic candidate ordering; `reviewer_replaced` event | 3.5 |
| 13 | Synthesis rejection conflicted with "selection fallback" | Rejection sets `synthesis_rejected` and shares the fallback chain | 4.7 |
| 14 | Unclear effect of `NotConfigured` on confidence band | V=0.5; does not independently block `high` band | 4.6 |
| 15 | Example JSON conflicted with confidence formula | Updated example values to match the formula | 4.8 |
| 16 | Unused keys like `max_models` | Defined usage or removed unused keys | 3.4, 10 |

### v1.3 → v1.3.1 (closure fixes)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Budget table (m=3: 60) conflicted with formula (59) | Single formula; table 59/72; reserve 20; lower bound includes `max_rounds` | 3.6, 10 |
| 2 | `max_requests` floor only validated single round | Lower bound `4·m·max_rounds + 1 + min(3, m−1)` | 10 |
| 3 | Post-veto outcome undefined | `QualityGateFailed`; best candidate returns with `low` + `quality_gate_failed`; completed run (not `Failed`) | 4.2, 4.6, 5, 7.6 |
| 4 | Quorum (2 of m=3) violated "at least 3 models" guarantee | `min_successful_generations = 3`; falling short yields `InsufficientCandidates` | 3.4, 3.5, 7.7 |
| 5 | `max_tokens` carried two conflicting meanings | Split into `max_total_tokens: u64` (run cap) and `max_output_tokens: u32` (per-request) | 7.2, 8.1, 8.2 |
| 6 | `Vec<Uuid>` ranking could not represent ties | `Vec<RankGroup>`; equal-rank groups; average-rank normalization | 4.2, 7.5 |
| 7 | `tau-b = 1` misfired on ties | Convergence defined as "identical root-lineage producer `RankGroup` chain"; tau-b diagnostic only | 5 |
| 8 | `min_rank_gap = 0.1` meaningless on normalized rank scale | Replaced by `min_score_gap = 0.5` (0–10 score scale); synthesis uses win-rate | 4.7, 5, 10 |
| 9 | `rater_agreement` could divide `0/0` | 0.5 fallback + `insufficient_agreement_data` flag instead of `Option` | 4.3, 4.6 |
| 10 | `answer_agreement` scalar undefined | Cluster-share pairwise formula; one vote per family | 4.3 |
| 11 | Synthesis subset conflicted with "single merged set" | Disjoint pairwise win-rate; no shared set required | 4.7 |
| 12 | Unclear which candidate final metrics described | Added `final_candidate_id`; `consensus_score`/`quality_score` belong to the final candidate | 4.7, 4.8, 7.6 |
| 13 | No config snapshot for replay | Added `config_snapshot`, `prompt_template_snapshot`, `rubric_snapshot`, `temperature`, `seed` | 7.7, 11.1, 11.5 |
| 14 | Initial reviewer choice and family cap undefined | Deterministic selection; `family_weight_cap = 0.60`; active `max_reviewers` | 3.4, 4.2 |
| 15 | Missing `Validator` trait, `ValidationCheck`, and config | Trait + structs + `[validators]`; built-ins in MVP, registration in v0.2 | 4.4, 7.8, 8.4, 10 |
| 16 | Missing types/dependencies and `Task::new` | Added `FinalSource`, `ConfidenceBand`, `ProviderHealth`, `ProviderCapabilities`, `ConvergeError`, `ProviderError`, `toml`, `async-trait`, `Task::new` | 6.4, 7, 13 |
| 17 | "Truncated always ranked lower" contradicted rank math | Applied "ahead only on ties" rule; no automatic reordering | 4.4 |
| 18 | `ExecutionBudget` and TOML `[budget]` differed | `[budget]` carries all fields; `BudgetOverrides` merges per field | 7.1, 7.2, 10 |
| 19 | Endpoint vs model concurrency conflict | Endpoint limit = `min(max_concurrency)` across enabled models on endpoint; combined with global `min` | 8.3 |
| 20 | Timeout and retries unlinked from budget | Separate `connect/request/run` timeouts; retries spend from `max_requests` | 8.3, 12 |
| 21 | Unescaped injection delimiter | Fresh random nonce per request; delimiter escaping in untrusted payloads | 4.7, 12 |
| 22 | `resolver = "2"` mismatched edition 2024 | Updated to `resolver = "3"` | 6.3 |

### v1.3.1 → v1.3.2 (independent audit closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Active candidate set across rounds undefined | Rounds resample independently; active set holds current round only; cross-round tracking via producer `model_id` | 4.5, 5 |
| 2 | Synthesizer and judge selection undefined | Synthesizer = highest-`U` producer owning neither C1 nor C2; synthesizer cannot judge its own synthesis | 4.7 |
| 3 | Visible triple selection for `m > 4` undefined | Deterministic order: descending prior `consensus_score` (Round 1 descending `U`), tie-broken by `candidate_id` | 3.4 |
| 4 | Missing `TerminationReason` for low-agreement stop; dead `critical_disagreement` flag | Added `CriticalDisagreement` variant + `Flag::CriticalDisagreement`; `Completed` + `Low` band | 5, 7.6, 7.7, 9 |
| 5 | `TokenUsage = None` accounting undefined | Treated as 0 + `token_usage_unavailable` (replaced by estimation-based accounting in v1.3.3) | 3.6, 7.4 |
| 6 | Non-persistent `RunState.current_round` | Added `runs.current_round` column; end-of-round checkpoint | 7.7, 11.1 |
| 7 | Code `answer_agreement` without validators undefined | Falls back to general Jaccard rule when validators are absent | 4.3.2 |
| 8 | Synthesis timing ambiguous | Executed once upon loop termination only | 4.7 |
| 9 | Rubric profile weights vs TOML weights conflict | `[consensus]` weights override active profile when specified | 4.1, 10 |
| 10 | Compact convergence Δ reference undefined | Δ compares best candidate's `quality_score` against same producer's previous round | 5 |
| 11 | Missing `tasks`/`results` tables and `Evaluation.id` | Added tables and `Evaluation.id` field | 7.5, 11.1 |
| 12 | Config section structs unspecified | Added §7.9 Config structs | 7.9 |
| 13 | Exit codes missing `MaxRoundsReached` and storage/provider errors | Clarified exit code 0 scope; storage/provider = 1 | 9 |
| 14 | Strict JSON brittle on 3–4B models | `structured_output` capability → guided decoding; tolerant pre-parse + single repair | 8.4, 12.2 |
| 15 | 300s run timeout unrealistic | Default bumped to 600s | 3.6, 10, 14.3 |
| 16 | `min_score_gap = 0.5` noisy under compressed scores | Added score dispersion metrics; threshold monitored | 4.2.5, 14.2 |
| 17 | Example `candidate-1` violated Uuid schema | Switched examples to Uuid format | 4.8 |
| 18 | Missing `context_overflow` event; unclear flag persistence | Added event; documented flag survival on result | 11.2 |
| 19 | `final_answer` naming inconsistency | Unified on `answer` | 14.2 |
| 20 | `ConsensusMode` vs compact/full "mode" ambiguity | Separated compact/full as "evaluation mode" | 3.4 |
| 21 | Missing `dirs`/`shellexpand` in dependency table | Clarified dependency/module boundaries | 6.4, 10 |
| 22 | Quorum cancellation budget impact undefined | Cancelled requests do not count toward `max_requests` | 3.6, 8.3 |
| 23 | Fixed Jaccard 0.85 too strict for creative generation | Per-task-type thresholds: 0.85 (`Code`), 0.60 (generative types) | 4.3.2 |
| 24 | Fixed presentation order creates position bias | Deterministic per-reviewer seeded permutation | 3.4 |
| 25 | Example config crippled reviewer addition (`effective = 2`) | Updated TOML comments showing effective ceiling | 10 |
| 26 | Unused `budget_exhausted` flag | Raised when reserve exhausts before completed termination | 3.6, 7.6 |
| 27 | Streak bonus `B` behavior on reset undefined | Accumulated `B` preserved; streak increment pauses | 3.1 |
| 28 | Synthesis acceptance could lower `consensus_score` | Documented as intentional; quality gate enforces floor | 4.7 |
| 29 | Self-reported `confidence` manipulation risk | Triggers reviewer addition only; calibration tracked in benchmark | 3.4, 14.2 |

### v1.3.2 → v1.3.3 (P0 closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Missing RNG for ε-greedy/nonces/permutations and hash crate for `config_hash` | Added `rand` + `sha2`; canonical JSON hashing rule | 6.4, 7.7, 18 |
| 2 | Example scores (`8.7`, `0.84`) unreachable under discrete arithmetic | Adjusted examples (`8.75`, `0.8333`; §4.6 revised in v1.3.7) | 4.6, 4.8 |
| 3 | `Strategy::AllModels` and `ConsensusMode::RankOnly` semantics | Defined §3.7 behavior, synthesis skip, `m_eff`, runtime budget gate | 3.7, 4.7, 5, 7.1, 10 |
| 4 | Prompt templates unspecified | Added 4 templates, strict JSON contract, and snapshot versioning | 4.9 |
| 5 | Pre-request token estimation & `TokenUsage::None` bypass | Added `est_tokens` pre-check and fallback accounting | 3.6, 7.4, 8.2 |
| 6 | `tasks`/`results` missing model fields | Added `tasks.budget`, `results.selected_candidates`, `results.unresolved_issues` | 11.1 |
| 7 | Missing `replay` CLI command and exit codes 6/8 | Added `converge replay` + exit semantics | 9, 11.5 |
| 8 | Insufficient `max_requests` check for `all_models` | Added validation rules 21–22 | 10 |

### v1.3.3 → v1.3.4 (P1 closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | `V` conflicted between ratio and failure flag | Separated `V = P/(P+F+E)`, `ValidationState::Skipped`, `Failed → Low` | 4.6, 7.6, 7.8 |
| 2 | `m` overloaded three meanings | Introduced `m0`, `m_eff`, `a` notation | 3.6, 4.5, 4.7, 5 |
| 3 | Adaptive growth trigger missing | Deterministic growth rule + explicit 20-request reserve + `model_added` | 3.3, 11.2 |
| 4 | Full-mode convergence mismatched across visible sets | Aggregated producer ranking; no cross-round per-reviewer check | 5 |
| 5 | Compact `min_score_gap` effectively exact-equal due to quantization | Defined over Δ `quality_score` | 4.2.5, 5 |
| 6 | Revision trigger conflict | Critical-disagreement fallback only; conditional re-eval | 3.6, 4.5 |
| 7 | Single-family cap & `answer_agreement` distortion | Cap skipped + `reviewer_diversity_limited`; `answer_agreement_degenerate` | 3.4, 4.2.3, 4.3.2 |
| 8 | Synthesis at `a = 3` accepted single vote | `synthesis_single_vote` + `win_rate = 1.0` requirement | 4.7 |
| 9 | `unresolved_issues` unpopulated | Deterministic generation rule | 4.8 |
| 10 | `config_snapshot` scope unclear | Defined effective resolved config snapshot | 7.7, 11.1, 11.5 |

### v1.3.4 → v1.3.5 (P2 closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | `deny_unknown_fields` missing on nested structs | Added to all config structs including `Model` and `Validator` | 7.3, 7.8, 7.9 |
| 2 | `huggingface` accepted in MVP config | Validation rule 23 rejects in MVP (exit 2) | 7.3, 10 |
| 3 | Single-reviewer penalty double-counted | Flag in §4.2.4; band step-down in §4.6 only | 4.2.4, 4.6 |
| 4 | Test 5 self-contradictory | Quorum test updated to `m=4` + new Test 31 (`m=3` wait) | 14.1 |
| 5 | Truncation cap missing for Classification | Profile-independent `quality_score = min(quality_score, 5.0)` | 4.4 |
| 6 | Exit code discrepancy (`CriticalDisagreement` vs `QualityGateFailed`) | Both exit 4 (`LowConfidence`); Test 32 added | 9, 14.1 |

### v1.3.5 → v1.3.6 (truncation closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | "Truncated eliminated" conflicted with `Low` return and fallback | Defined truncation as a quality cap (`5.0`), not elimination; added Test 33 | 4.2.6, 4.4, 4.7.2, 14.1 |

### v1.3.6 → v1.3.7 (fresh audit)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Unreachable example in §4.6 (`8.889`, `1/18`) | Replaced with `10.0` / `0.80` | 4.6 |
| 2 | Incorrect granularity claim (`0.025` / `2.5` steps) | Updated to integer rubric weights (`0.5`/`1.0`) | 5, 14.1 |
| 3 | `structured_output` applied to revision/synthesis | Restricted to `review` JSON; revision/synthesis remain plain text | 4.7.3, 4.9, 8.4, 12.2 |
| 4 | `ModelConfig.name` mandatory despite omission in examples | Added `#[serde(default)]` defaulting to `id` | 7.3 |
| 5 | `token_usage_unavailable` placed on `Candidate` | Moved to result `flags` list | 3.6, 7.4 |
| 6 | `m_eff` locked to `m0` | Starts at `m0`, increments on §3.3 growth | 3.6 |
| 7 | Replay missed `code_version` check | Added to §11.5 rule 4 | 11.5 |
| 8 | Minor cross-reference & test-fixture fixes | Fixed §7.9 ref, §8.3 config reference, Test 33 count | 7.9, 8.3, 14.1 |

### v1.3.7 → v1.3.8 (schema closure)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Missing validation column on `Candidate` & `candidates` | Added `Candidate.validation` + `candidates.validation` JSON column | 7.4, 7.8, 11.1, 11.5 |
| 2 | Classification persisted 4 fields for 2 criteria | Stores all 4 with 0 weights on completeness/practicality | 4.1, 7.5, 14.1 |

### v1.3.8 → v1.3.9 (audit verification)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Wrong minimum score step in §5 for 5 reviewers | Corrected step range to `1/3–1.0` | 5 |
| 2 | Override rule conflicted with Classification 2/3–1/3 | Clarified override applies to 4-criterion profiles only | 4.1 |
| 3 | Missing `Default` note on nested config sections | Documented in §7.9 | 7.9 |

### v1.3.9 → v1.3.10 (P1/P0/P2 + fresh review)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Quorum cancellation accounting between §7.2 and §8.3 | Unified single exception (`max_requests` vs tokens) | 7.2, 8.3 |
| 2 | Missing synthesis pair-coverage guarantee | C1/C2 owners mandatory synthesis judges | 4.7.1 |
| 3 | Partial-section TOML defaults ambiguous | Section-level defaults + per-field `Option` exceptions | 7.9 |
| 4 | `Evaluation`/`ScoreEntry` split & single confidence source | Separated wire vs persisted types + session-level confidence | 7.5 |
| 5 | `C_i`/`L` source window undefined | Per-run latency/cost mean formula defined | 3.2 |
| 6 | `GenerationRequest.model` wire naming | Defined explicit `id -> model_name -> request.model` naming chain (formalized in §8.1 v1.3.23) | 8.1 |
| 7 | CLI cancellation missing | `runs.status` polling + `CancellationToken` | 9 |
| 8 | Event vs flag matrix mismatch | Reconciled 8 shared + 9 flag-only + 1 termination-only = 18 | 11.2 |
| 9 | Integer assumption in §5 step table | Updated to weighted `S_i` step (`0.05`) | 5 |
| 10 | §4.8 example `quality_score = 8.4` reachability | Corrected to `8.0` | 4.8 |
| 11 | Bottom candidate starved in visible window | External-pool rotation; updated 5-candidate example | 3.4 |
| 12 | Missing `model_id`/`round` in `llm_requests` and `code_version` in `runs` | Added columns for replay parity | 11.1, 11.5 |
| 13 | Retries violated `UNIQUE(idempotency_key)` | Retries `UPDATE` existing row + emit `retry_attempted` | 8.3, 11.2 |
| 14 | Example config had `max_models=5` for 3 models | Aligned `max_models=3` + rule 7 | 10 |
| 15 | Full-mode convergence practically unreachable | Documented `MaxRoundsReached` as normal outcome | 5 |
| 16 | High `V` with `Low` band counter-intuitive | Explained score reporting vs strictness | 4.6 |
| 17 | Synthesis `>= 0.5` threshold rationale | Documented "no worse than alternatives" criterion | 4.7.1 |
| 18 | Built-in validator specifics missing | `code-compile`: `cargo check` in pinned container image | 7.8 |
| 19 | Security gaps (DNS rebinding, http, secret redaction) | Load-time private-IP check & userinfo ban documented; DNS rebinding deferred | 10, 11.1 |
| 20 | Missing `ModelProfile` schema | Added `ModelProfile` + per-field counters + `B` field | 3.1 |
| 21 | Test coverage gaps | Added Tests 35–45 | 14.1 |
| 22–28 | Round R1–R7 audit clarifications | Documented growth cap, replay consolidation, latency/cost window, failure rotation, no-DB cancel, format-repair row accounting, and Option merge | 3.1–11.5 |

### v1.3.10 → v1.3.11 (validation-first final selection)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Final selection ignored external validation ranking | Added `§4.2.7`: validation-first chain (gate → `ValidationState` → `V` → `quality_score` → `r̄` → `candidate_id`) | 4.2.7 |
| 2–11 | Aligned principles, `RankFirst`/`ValidationFirst`, fallback, replay, and Tests 46–48 | Rewrote Principle 1, tied `ValidationFirst` to `Passed`/`Failed` evidence without schema changes, added Kohler/LEVER citations & Tests 46–48 | 2, 3.7, 4.2.6–4.7.2, 5, 11.5, 14.1 |

### v1.3.11 → v1.3.12 (literature backing + `n_eff` + family correlation fix)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1–7 | Literature backing, opt-in family cap, telemetry `n_eff`, Tests 7/28/49–50 | Added **§20 Empirical Basis**, changed `family_weight_cap` to opt-in `Option<f64>`, added Kish §4.3.3 `n_eff`, marked `reviewer_diversity_limited` informational | 3.3, 3.4, 4.2.3, 4.3.3, 4.6, 7.9, 10, 14.1, 14.2, 20 |

### v1.3.12 → v1.3.13 (Phase 0 measurement gate)

| # | Gap | Resolution | Section |
|---|---|---|---|
| 1–9 | Binding Phase 0 experiment, 4 arms A–D, G1–G5 rules, `benchmark` subcommands | Added **§15.1 Phase 0 Decision Gate**, isolated Arm C (`panel-verify-only`), split equal-generation vs equal-request budgets, defined G1–G5, removal scope, invalidation rules, and CLI `benchmark (run/matrix/gate)` | 4.3.3, 9, 15.1 |

### v1.3.13 → v1.3.14 (statistical power hardening)

| # | Gap | Resolution | Section |
|---|---|---|---|
| 1–10 | Power analysis, graded primary endpoint, derived `min_tasks`, MDE inversion | Replaced arbitrary `min_tasks=150` with `ceil(7.849·σ̂_d²/Δ²)` (default 450), made continuous pass-rate/score primary endpoint with McNemar secondary, inverted below-target N to MDE, added per-family G1–G5 + Test 52 | 14.1, 15.1.4–15.1.7 |

### v1.3.14 → v1.3.15 (output schema + G2 threshold calibration)

| # | Gap | Resolution | Section |
|---|---|---|---|
| 1–7 | `gate.json`/`matrix.json` schemas, `exit_code` derivation, `n_eff = 1.5` floor | Specified §15.1.10 schemas, made `gate.json` authoritative, calibrated `min_effective_votes` from 2.0 to `1.5` (soft band `1.5–2.0`), added Tests 51 & 53 | 14.1, 15.1.6, 15.1.7, 15.1.10 |

### v1.3.15 → v1.3.16 (fresh audit)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1–23 | Separate `p_review`/`p_multi`, `multi ≻ review ≻ justified`, `summary.json`/`pilot.json` schemas, equalized protocol, `D−A` pilot contrast, oracle checks | Clarified p-values, status precedence, derived `target_delta_pp`, Test 14/45 preservation, `summary.json` (Test 54) & `pilot.json` schemas, pairwise `phi.matrix`/`phi.pairs` equality, and `D−A` pilot contrast | 4.8, 9, 14.1, 15.1 |

### v1.3.16 → v1.3.17 (Phase 0 harness behavior fixes)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1–9 | Binary `p_mcnemar`, `gate` input validation, `_check_gate` (Test 51), UTC `generated_at`, `BOOTSTRAP_N = 10_000` | Switched `p_mcnemar` to binary score flips, validated all inputs to `cmd_gate`, added Test 51 contract + 6 mutants, derived `applicable`, fixed UTC timestamps and pure-Python bootstrap N | 14.1, 15.1.4, 15.1.7, 15.1.10, 15.1.11 |

### v1.3.17 → v1.3.18 (Phase 0 dataset schema)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Unspecified `phase0.jsonl` format & loader contract | Added §15.1.12 JSONL schema, `cargo test` scoring rule, and 8 strict loader rules | 15.1.12 |

### v1.3.18 → v1.3.19 (blind judge definition)

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Underspecified blind judge model, prompt, label rule, and human sample | Added §15.1.13 (`blind_judge_model`, §4.9 `review` template, 300-item stratified sample) | 15.1.13, 15.1.7, 15.1.11 |

### v1.3.19 → v1.3.26 (calibration, sampling, harness & MVP closure)

| Version | Change | Section |
|---|---|---|
| v1.3.19 → v1.3.20 | Changed blind-judge proxy label from batch median to reference answer (`j_i >= j_ref`, `label_source = blind_judge_reference`) to avoid `-1/(n-1)` bias | 15.1.7, 15.1.10, 15.1.12, 15.1.13 |
| v1.3.20 → v1.3.21 | Simplified §15.1.13 (removed arbitrary exclusion cap and non-applicable budget text) | 15.1.13 |
| v1.3.21 → v1.3.22 | Increased `human_agreement` stratified sample from 100 to 300 items (±5.2 pp margin) | 15.1.3, 15.1.13 |
| v1.3.22 → v1.3.23 | Added single authoritative §8.1 naming rule (`ModelConfig.id -> model_name -> GenerationRequest.model`) | 8.1 |
| v1.3.23 → v1.3.24 | Fixed Phase 0 harness implementation in Rust (`bench/phase0`, `converge-models`/`converge-providers` only) with `gate_proto.py` retained as frozen oracle | 15.1.9, 15 roadmap |
| v1.3.24 → v1.3.25 | Clarified strict boundary between `bench/phase0` gate decision crate and Phase 2 production paths | 15 roadmap, 15.1.9 |
| v1.3.25 → v1.3.26 | Locked golden tasks to in-repo authored Rust/generation items under repo license (no external dataset derivatives) | 15.1.3, 15.1.12, 3.1 |

### v1.3.26 (Phase 6 closure)

Spec version remains `v1.3.26`: Phase 6 implemented the remaining guarantees without altering normative semantics:

| # | Finding | Resolution | Section |
|---|---|---|---|
| 1 | Interrupted runs lost progress | Extracted `Engine::drive`; `runs resume` continues from checkpoint; `SIGINT` + `stop_if_done` writes WAL checkpoint and returns `Cancelled` (exit 7) | 3.6, 9, 12.1 |
| 2 | Container sandbox limits scattered/unpinned | Centralized hardened `docker run` (`--network none`, `--read-only`, tmpfs, non-root `--user`, CPU/mem/PID caps, digest-pinned image) | 7.8, 12.2 |
| 3 | Sequential requests & missing run timeout | Concurrent phase execution via `JoinSet` in deterministic write order; single `run_timeout_seconds` deadline persisted as `failed`/`timeout` (exit 5) | 3.6, 8.3, 12.4 |
| 4 | Missing user documentation | Added README and `docs/` linked to normative `DESIGN.md` | 6.1 |
| 5 | Incomplete event emission & metrics | Centralized `Engine::event` and `terminal_event` preserving cancel/timeout exit codes | 11.2, 12.4 |
| 6 | Versioning and release notes missing | Initialized `0.1.0` (`publish = false`) and root `CHANGELOG.md` | 15 |
