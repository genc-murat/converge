# Profile Seeding Procedure (§3.1, task `PR-05`)

This document specifies **how** model capability profiles (`generation_quality`, `review_quality`) are seeded from the golden task dataset. Normative definitions live in `DESIGN.md` §3.1; this file records the procedure, inputs, and persistence rules. Implementation resides in `converge-core` (profile types in `converge-models`, seeding in `seeding`, task `P2-09`), invoked via `converge profile --runs <runs.jsonl> --output <dir> --arm single-best-of-n`.

## 1. Source

- The sole source is the **in-repo golden task set** (§15.1.12, `PR-01`); external, derived, or translated datasets are disallowed.
- Updates require **external validation** or a golden reference score: container validation (`PR-03`) for `code` tasks, blind-judge scoring against reference answers (`PR-02`) for `generation` tasks.
- Agreement with consensus alone is never rewarded (prevents herd reinforcement, §3.1).
- `review_quality` updates from golden tasks only; never from unverified live tasks.

## 2. Inputs

| Input | Purpose |
|---|---|
| Frozen task set + SHA-256 | Same tasks produce identical observations; seeding must stay reproducible |
| Portfolio list (`ModelConfig.id`/`model_name`) | Observations key on portfolio `id` without conflating upstream names (§8.1) |
| Run artifacts (`runs.jsonl`, `summary.json`) | Source of per-task scores and `label_source` |
| `phase0.gate.toml` hash | Binds seeded profiles to the active threshold/protocol version |

## 3. Formula

Counters are per capability field: `ProfileObservations.generation` and `.review` (§3.1).

```
Q_n = (profile_prior_weight · profile_prior + Σ x_i) / (profile_prior_weight + n)
```

- `profile_prior = 0.5`, `profile_prior_weight = 3` (cold start).
- `x_i ∈ [0, 1]`: for `code` tasks `score == 1.0` → `1.0`, else `0.0` (§15.1.4 binary endpoint); for `generation` tasks the blind judge score.
- The first real observation moves one quarter of the distance from the prior: `p0 = 0.5`, `x_1 = 1.0` → `Q_1 = 0.625`.

## 4. Steps

1. Freeze the task dataset and record its SHA-256 (§15.1.12); changes to the frozen dataset restart seeding.
2. Execute the golden tasks under arm A (`single-best-of-n`) with matching `max_tokens`, `temperature`, `prompt_template_id`, and `budget` (§15.1.10 equalization).
3. Produce scores: container score (`PR-03`) for `code`, blind-judge reference score (`PR-02`) for `generation`. Preserve `label_source` (`validation_passed` or `blind_judge_reference`).
4. Record **one observation per model per task**; duplicate task+seed pairs are skipped.
5. Increment the `generation` counter for `generation_quality` (or `review` for `review_quality`) and apply the §3 formula.
6. Write `profile_snapshot` (§11.1): quality fields, counters, `weak_signal_bonus`, `task_specialties`. Omit `latency`/`cost` — these are recomputed from in-run observations.
7. Verify: `0 ≤ Q_n ≤ 1`, counter increments match accepted observation counts, and the snapshot preserves prior counts `n` for auditability.

## 5. Boundaries

- `weak_signal_bonus` never changes during seeding: it comes strictly from rank streaks (`>= 5` consecutive observations, `+0.02` per observation, capped at `0.1`) and never enters reviewer calibration.
- When calibration data is absent, all reviewer weights stay equal and `uncalibrated_reviewers` is emitted.
- A given dataset version is seeded once; new tasks require a new dataset hash and fresh seeding.
- Seed inputs (dataset hash, gate hash, run artifacts) are persisted alongside the snapshot; non-reproducible seeds are invalid.
- Offline seeding populates `generation_quality` only, as gate artifacts carry no peer-review calibration scores.
- Wiring into live runs goes through `[general] profile_file` (`~` expanded in `Config::parse`): the file is read once in `Engine::with_provider`, each selected model's profile enters `runs.profile_snapshot`, and unlisted models start cold. Any `latency`/`cost` in the file resets to `profile_prior` (§3.1); malformed JSON or out-of-`[0, 1]` quality values fail as a `Config` error (exit 2).
- Post-run online updates (`update_profiles_after_run`): when external validation (`ValidationStatus`) or `expected_output` evidence is available, `generation_quality` is updated and atomically written back via `save_profiles` if `general.profile_file` is set; because this runs after `results` are persisted, `replay` and `resume` continue reading the run-start `runs.profile_snapshot`.
