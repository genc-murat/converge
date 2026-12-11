# Algorithms

This document summarizes the decision steps of the round loop. Normative definitions and formulas live in [`DESIGN.md`](../DESIGN.md) §3–§5; in any discrepancy, `DESIGN.md` governs.

## 1. Round Loop

Each round executes in sequence (`converge-core` → `api::Engine::drive`):

1. **Stop check** — SIGINT interruption, cancelled status row, or run timeout.
2. **Generation** — concurrent requests up to active producers; quorum closes once `min_successful_generations` answers succeed and remaining in-flight requests are cancelled (`LlmPhase::Generation`).
3. **Validation** — enabled validators (`code-compile`, `code-test`, `command`, `json-schema`, plus custom validators registered via `Converge::register_validator`) assign `passed`/`failed`/`skipped`/`not_configured`; enabling both `code-compile` and `code-test` shares a single `cargo test --offline` build.
4. **Review** — skipped in `VerifyOnly` (default for validator-enabled `Code`), `SingleBest`, and verified single-code short-circuits. Otherwise each reviewer ranks its visible set and scores four rubric criteria (`0–10`). Unreadable replies trigger one `format_repair` attempt before dropping the reviewer. Post-revision re-evaluations record under `job = reeval`, and synthesis judges (§4.7.1) record under `synthesis` with `format_repair` under `job = judge`, avoiding `llm_requests` key collisions (§8.3).
5. **Decision** — scores, agreement, quality gate; revision and `Job::Reeval` re-evaluation under critical disagreement (or direct `VALIDATION_FEEDBACK` repair in `VerifyOnly`).
6. **Convergence** — checks whether the run stops (`Converged`, `MaxRoundsReached`, `BudgetExhausted`).

Once the loop stops, **synthesis** is attempted once under `Hybrid`, followed by the **fallback chain** if synthesis is skipped or rejected.

## 2. Modes and Portfolio

- Evaluation switches between **compact** (up to 3 candidates) and **full** (4+ candidates) modes based on active candidate count, governing `rater_agreement` computation and convergence rules.
- `Adaptive` starts with `initial_models` and may add models (§3.3) within `max_models`, `max_requests`, `max_total_tokens`, and `run_timeout_seconds` using `utility::growth` (ε-greedy). `AllModels` enables the full portfolio; `SingleBest` selects only the top `selection_utility` model.
- Task-type defaults: `TaskType::Code` with enabled validators defaults to `VerifyOnly` via `Config::default_consensus_for` (`P0-10`); validator-less `TaskType::Generation` tasks default to `SingleBest` under `Adaptive` via `Config::default_strategy_for` (explicit `--strategy`/`--consensus` flags or task files override these defaults).

## 3. Reviewer Panel and Visible Set

- A candidate's eligible reviewer pool is all enabled models except its own producer (`reviewers::Pool`).
- Selection is deterministic: descending utility `U`, family diversity preference, and renewal rules (§3.4).
- Reviewers never see their own candidate; visible ordering uses `1.0` cold prior in Round 1 or prior `consensus_score` afterward, permuted deterministically from `run_id`, round, and `reviewer_id`.
- Effective independent panel votes are reported via `effective_votes` (`n_eff`).

## 4. Scores

| Metric | Meaning |
|---|---|
| `S_i` | Reviewer's weighted rubric score for candidate `i` (profile rubric weights) |
| `W_j` | Reviewer weight `= review_quality_j` (calibration factor `1.0` in MVP), normalized |
| `r̄_i` | Aggregated normalized rank of candidate `i` across reviewers (`0–1`, lower is better) |
| `consensus_score_i` | `10 · (1 − r̄_i)` |
| `quality_score_i` | Same weighted aggregation over `S_i`; truncated candidates are capped at `min(score, 5.0)` |
| `rater_agreement` | Inter-reviewer concordance (pairwise correlation; compact score spread fallback) |
| `answer_agreement` | Largest cluster share of equivalent answers |
| `confidence_signal` | `0.4·consensus/10 + 0.3·rater_agreement + 0.3·answer_agreement` |

Aggregation adapts to reviewer count: 1 reviewer passes through (`insufficient_reviewers`), 2 takes weighted mean, 3 takes weighted median, and 4+ takes a trimmed weighted mean dropping the highest and lowest extremes. When `family_weight_cap` is set, excess family weight is capped and renormalized across other families.

Confidence bands map `confidence_signal < low_confidence_below` → `Low`, `> high_confidence_above` → `High`, else `Medium`. When `consensus.effective_votes_ratio` is configured and `n_eff / n` falls below threshold, the confidence band steps down once (`High` → `Medium` → `Low`).

## 5. Ranking and Final Selection

- Reviewer orderings map to normalized ranks; tied ranks form a `RankGroup` aggregated per producer.
- §4.2.7 ordering uses `ValidationFirst` when validation evidence exists, otherwise `RankFirst`.
- Fallback walks candidates in order, selecting the first passing both quality gate and validation (`Fallback`), or otherwise the highest `quality_score` (`BestCandidate`).

## 6. Quality Gate

`quality_score_final >= minimum_quality_score` is a hard inclusive gate. A gate veto still returns a completed result with `final_source = BestCandidate`, `Low` confidence band, `quality_gate_failed` flag, and `QualityGateFailed` termination (exit 4).

## 7. Revision and Re-eval

When `rater_agreement < critical_disagreement_below` and no reviewer can be added, one revision pass runs (§4.5), linking revisions via `parent_id`. In partial revisions, only reviewers who saw revised candidates re-evaluate under `Job::Reeval`, preserving existing round evaluations for unchanged survivors. In `VerifyOnly`, when all candidates fail validation and `round < max_rounds`, direct repair revision runs using `VALIDATION_FEEDBACK` without rubric scores (`RUBRIC_FEEDBACK` omitted). Failed revision attempts emit `revision_failed`.

## 8. Convergence

At round end (`convergence::stop`), checked in order:

1. **Converged** — producer `RankGroup` ordering matches the prior round exactly (in compact mode, also requires top candidate `|Δquality_score| < min_score_gap` and `rater_agreement ≥ reviewer_add_below`); additionally, when `consensus.early_stop_agreement` is configured, Round 1 converges early if quality, margin, and agreement thresholds are all met. `VerifyOnly` converges as soon as a valid candidate exists or validation does not require repair.
2. **MaxRoundsReached** — `max_rounds` reached (including unrepaired `VerifyOnly` runs).
3. **BudgetExhausted** — `max_requests` or `max_total_tokens` reached.

`CriticalDisagreement`, `Timeout`, and `QualityGateFailed` follow their dedicated termination rules.

## 9. Synthesis (§4.7.1)

Executed once after stopping in `Hybrid` mode only (skipped when `consensus.synthesis_max_quality_gap` is exceeded by a gate-passing #1 lead over #2, or when verifiable code has a sole passing candidate):

- Synthesizer is the highest-`U` producer owning neither `C1` nor `C2`; judges number `min(3, a−1)` and include both owners for pair coverage.
- Judges compare `win_rate(S, C1)` and `win_rate(S, C2)`. Pairs with `< 2` votes tighten the required threshold to `1.0` and raise `synthesis_single_vote`.
- Acceptance requires both pairs passing threshold → `final_source = Synthesis`, `consensus_score = 10·(win_rate(S,C1) + win_rate(S,C2))/2`. Rejection raises `synthesis_rejected` (or `insufficient_synthesis_pairs`) and falls back to the selection chain.
- `RankOnly` spends zero synthesis requests.

## 10. Budget and Timeouts

- Request floor: `4·m_eff·max_rounds + 1 + min(3, m_eff−1)` (recommended default: floor + 20 reserve).
- Each provider dispatch consumes from `max_requests`, including retries and format repairs. The separate growth reserve governs portfolio growth and can set the `budget_exhausted` flag.
- Token estimation uses `ConservativeByteEstimator` (`est_tokens(text) = ceil(utf8_byte_len / 3) + 8` per message plus 16 prompt overhead) or `SubwordHeuristicEstimator` when configured via `Converge::set_token_estimator`. If `est_prompt + max_output_tokens > context_window`, `max_output_tokens` is lowered; below `256` raises `context_overflow`.
- `max_total_tokens` uses reported usage and stored estimates for missing counters. The engine checks observed spending before dispatch. Responses already in flight can raise the final total above the ceiling.
- `run_timeout_seconds` bounds the entire run across phase transitions (`Timeout`, exit 5).

## 11. Determinism

`seed` and `temperature` come from configuration (or CLI/run overrides); visible permutations, nonces, and ε-greedy picks derive from `StdRng::seed_from_u64`, ensuring identical inputs reproduce identical decisions during `replay` (any divergence exits 8).
