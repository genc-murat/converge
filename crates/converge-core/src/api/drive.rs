//! §5 round loop (`Engine::drive`) decomposed into per-phase helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use converge_models::{
    Candidate, ConsensusMode, ConsensusResult, ConvergeError, ExecutionBudget, ModelConfig,
    ModelProfile, QualityField, ReviewSession, RunState, RunStatus, Strategy, Task, TaskType,
    TerminationReason, ValidationState,
};
use uuid::Uuid;

use super::Engine;
use super::decide::{
    DecisionInput, RoundState, active_set, decide, limits, needs_verify_repair, quality_gap,
    round_state, round1_early_converged, tokens, validators_enabled, zero_review_active,
};
use super::phases::{ReviewRound, RevisionRound, SynthesisRound};
use crate::rubric::Rubric;
use crate::{convergence, orchestration, revision, seeding, storage};

/// Inputs to [`Engine::drive`] from either a fresh `execute` or `runs resume`.
pub(super) struct DriveInput<'a> {
    pub(super) run_id: Uuid,
    pub(super) task: &'a Task,
    pub(super) models: Vec<ModelConfig>,
    pub(super) profiles: BTreeMap<String, ModelProfile>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) sessions: Vec<ReviewSession>,
    pub(super) previous: Option<RoundState>,
    pub(super) round: u8,
    pub(super) seed: u64,
    pub(super) temperature: f32,
    /// The budget both callers checked with [`Engine::checked_budget`] before writing a row.
    pub(super) budget: ExecutionBudget,
    pub(super) rubric: Rubric,
    pub(super) resume_models: Option<Vec<String>>,
}

/// Immutable per-round parameters shared across the generation, review, and revision phases.
#[derive(Clone, Copy)]
struct RoundContext<'a> {
    run_id: Uuid,
    round: u8,
    task: &'a Task,
    models: &'a [ModelConfig],
    rubric: &'a Rubric,
    budget: &'a ExecutionBudget,
    seed: u64,
    temperature: f32,
    deadline: Instant,
    profiles: &'a BTreeMap<String, ModelProfile>,
}

/// Mutable round-loop state updated by [`Engine::run_revision_phase`].
struct RevisionState<'a> {
    active: &'a mut Vec<Candidate>,
    candidates: &'a mut Vec<Candidate>,
    round_sessions: &'a [ReviewSession],
    sessions: &'a mut Vec<ReviewSession>,
    previous: Option<&'a RoundState>,
    profiles: &'a BTreeMap<String, ModelProfile>,
    state: &'a mut RoundState,
}

impl Engine {
    fn growth_target(
        &self,
        ctx: RoundContext<'_>,
        producers: usize,
        used: u32,
    ) -> Option<ModelConfig> {
        let unused: Vec<_> = self
            .config
            .enabled_models()
            .filter(|model| !ctx.models.iter().any(|active| active.id == model.id))
            .map(|model| {
                (
                    model.id.as_str(),
                    Self::selection_utility(ctx.profiles, &model.id, ctx.task.task_type),
                )
            })
            .collect();
        let id = crate::utility::growth(ctx.budget, ctx.round, producers, used, &unused)?;
        self.config
            .enabled_models()
            .find(|model| model.id == id)
            .cloned()
    }

    /// §7.2/§10: the run's budget with rules 9 and 21 applied. Both entry points call it before
    /// `drive`, so a rejected budget sends no request and deletes no prior round's rows.
    pub(super) fn checked_budget(&self, task: &Task) -> Result<ExecutionBudget, ConvergeError> {
        let budget = self.config.resolve_budget(task.budget.as_ref(), None)?;
        self.config
            .validate_for_run(task.strategy, task.consensus_mode, &budget)?;
        Ok(budget)
    }

    /// §5's round loop and the closing decision: what `execute` runs once the run and its task
    /// are recorded, and what `runs resume` enters with the rows already written (§12.1). The
    /// budget arrives checked, so the loop only enforces the ceiling.
    pub(super) async fn drive(
        &self,
        input: DriveInput<'_>,
    ) -> Result<ConsensusResult, ConvergeError> {
        let DriveInput {
            run_id,
            task,
            mut models,
            profiles,
            mut candidates,
            mut sessions,
            mut previous,
            mut round,
            seed,
            temperature,
            budget,
            rubric,
            mut resume_models,
        } = input;
        // §3.6: one wall clock for the whole run, read between the phases.
        let deadline = Instant::now() + Duration::from_secs(budget.run_timeout_seconds);
        let mut stopped = false;
        while !stopped && round <= budget.max_rounds {
            self.stop_if_done(run_id, round, deadline).await?;
            // §7.2: the ceiling stops the run before another phase is sent.
            let ceiling = self.ledger(run_id, &budget).await?;
            let rebuild = resume_models.take();
            if ceiling.exhausted() && rebuild.is_none() {
                break;
            }
            let ctx = RoundContext {
                run_id,
                round,
                task,
                models: &models,
                rubric: &rubric,
                budget: &budget,
                seed,
                temperature,
                deadline,
                profiles: &profiles,
            };
            let mut active = if round > 1
                && task.consensus_mode == ConsensusMode::VerifyOnly
                && validators_enabled(&self.config)
            {
                let prev_active = active_set(&candidates, round - 1);
                let prev_state = previous.as_ref().cloned().unwrap_or_else(|| {
                    round_state(
                        &self.config,
                        task,
                        &models,
                        &prev_active,
                        &sessions,
                        round - 1,
                        &profiles,
                    )
                });
                let revisions = self
                    .revise(&RevisionRound {
                        run_id,
                        round,
                        task,
                        active: &prev_active,
                        sessions: &[],
                        models: &models,
                        state: &prev_state,
                        budget: &budget,
                        seed: seed.wrapping_add(u64::from(round - 1)),
                        temperature,
                        replace: rebuild.is_some(),
                    })
                    .await?;
                self.stop_if_done(run_id, round, deadline).await?;
                if revisions.is_empty() {
                    break;
                }
                self.event(
                    run_id,
                    Some(round),
                    "revision_completed",
                    serde_json::json!({ "revisions": revisions.len() }),
                )
                .await?;
                let invalid = revisions
                    .iter()
                    .filter(|candidate| {
                        candidate
                            .validation
                            .as_ref()
                            .is_some_and(|validation| validation.status == ValidationState::Failed)
                    })
                    .count();
                self.event(
                    run_id,
                    Some(round),
                    "validation_completed",
                    serde_json::json!({ "candidates": revisions.len(), "failed": invalid }),
                )
                .await?;
                if invalid > 0 {
                    self.event(
                        run_id,
                        Some(round),
                        "validation_failed",
                        serde_json::json!({ "candidates": invalid }),
                    )
                    .await?;
                }
                candidates.extend(revisions.iter().cloned());
                revisions
            } else {
                let mut generated = self.run_generation_phase(ctx, rebuild.as_deref()).await?;
                self.stop_if_done(run_id, round, deadline).await?;

                self.run_validation_phase(run_id, round, task, &mut generated)
                    .await?;
                candidates.extend(generated.iter().cloned());
                generated
            };
            self.stop_if_done(run_id, round, deadline).await?;

            if zero_review_active(&self.config, task, &active) {
                let state = round_state(
                    &self.config,
                    task,
                    &self.config.models,
                    &active,
                    &sessions,
                    round,
                    &profiles,
                );
                self.event(
                    run_id,
                    Some(round),
                    "evaluation_completed",
                    serde_json::json!({
                        "candidates": active.len(),
                        "rater_agreement": state.rater,
                        "answer_agreement": state.answer_agreement,
                        "consensus_score": state.ordered.first().map(|ruled| ruled.consensus_score),
                        "quality_score": state.ordered.first().map(|ruled| ruled.quality_score),
                    }),
                )
                .await?;
                let repair_continues =
                    needs_verify_repair(&self.config, task, &active) && round < budget.max_rounds;
                storage::save_round(
                    &self.pool,
                    &RunState {
                        run_id,
                        status: RunStatus::Running,
                        termination: None,
                        current_round: if repair_continues { round + 1 } else { round },
                    },
                    &[],
                )
                .await?;
                if repair_continues {
                    previous = Some(state);
                    round += 1;
                    continue;
                }
                break;
            }

            let round_sessions = self
                .run_review_phase(ctx, &active, previous.as_ref())
                .await?;
            sessions.extend(round_sessions.iter().cloned());
            self.stop_if_done(run_id, round, deadline).await?;

            // §4.5: revision answers the critical-disagreement path once no reviewer is left.
            let mut state = round_state(
                &self.config,
                task,
                &self.config.models,
                &active,
                &sessions,
                round,
                &profiles,
            );
            self.event(
                run_id,
                Some(round),
                "evaluation_completed",
                serde_json::json!({
                    "candidates": active.len(),
                    "rater_agreement": state.rater,
                    "answer_agreement": state.answer_agreement,
                    "consensus_score": state.ordered.first().map(|ruled| ruled.consensus_score),
                    "quality_score": state.ordered.first().map(|ruled| ruled.quality_score),
                }),
            )
            .await?;

            let revised = self
                .run_revision_phase(
                    ctx,
                    RevisionState {
                        active: &mut active,
                        candidates: &mut candidates,
                        round_sessions: &round_sessions,
                        sessions: &mut sessions,
                        previous: previous.as_ref(),
                        profiles: &profiles,
                        state: &mut state,
                    },
                )
                .await?;

            // §5: convergence first, then the critical-disagreement stop, then growth — a
            // grown model is the reviewer the critical path would have added next round.
            let spent = self.ledger(run_id, &budget).await?;
            let used = spent.requests();
            let gap = quality_gap(previous.as_ref(), &state);
            let termination = if round1_early_converged(&self.config, round, &state) {
                Some(TerminationReason::Converged)
            } else {
                convergence::stop(
                    &convergence::AfterRound {
                        round,
                        candidates: active.len(),
                        previous: previous.as_ref().map(|state| state.producers.as_slice()),
                        current: &state.producers,
                        quality_gap: gap,
                        rater_agreement: state.rater,
                    },
                    &limits(&self.config, &budget),
                    spent.exhausted(),
                )
            };
            let growth = termination
                .is_none()
                .then(|| self.growth_target(ctx, active.len(), used))
                .flatten();
            let critical = revision::stop(
                state.rater,
                self.config.orchestration.critical_disagreement_below,
                growth.is_some(),
                !revised,
            );
            stopped = termination.is_some() || critical.is_some();
            if let Some(model) = growth {
                self.event(
                    run_id,
                    Some(round),
                    "model_added",
                    serde_json::json!({ "model_id": model.id }),
                )
                .await?;
                models.push(model);
            }
            storage::save_round(
                &self.pool,
                &RunState {
                    run_id,
                    status: RunStatus::Running,
                    termination: None,
                    current_round: if !stopped && round < budget.max_rounds {
                        round + 1
                    } else {
                        round
                    },
                },
                &[],
            )
            .await?;
            previous = Some(state);
            if !stopped {
                round += 1;
            }
        }

        self.stop_if_done(run_id, round, deadline).await?;
        // §4.7.1: synthesis is tried exactly once, after the stopping decision.
        self.synthesize(
            &SynthesisRound {
                run_id,
                round,
                task,
                models: &models,
                profiles: &profiles,
                budget: &budget,
                deadline,
                seed,
                temperature,
            },
            &mut candidates,
            &mut sessions,
        )
        .await?;
        self.stop_if_done(run_id, round, deadline).await?;
        let estimator = self.token_estimator();
        let spent = storage::spent_with_estimator(&self.pool, run_id, &*estimator).await?;
        let context_overflow = storage::has_event(&self.pool, run_id, "context_overflow").await?;
        let result = decide(&DecisionInput {
            config: &self.config,
            task,
            candidates: &candidates,
            sessions: &sessions,
            run_id,
            spent,
            profiles: &profiles,
            context_overflow,
        })?;
        self.stop_if_done(run_id, round, deadline).await?;
        storage::finish_run(&self.pool, &result).await?;
        if let Err(err) = self.decision_events(run_id, result.rounds, &result).await {
            tracing::warn!(%run_id, %err, "could not record final decision events");
        }
        // C2: post-run online profile update using external ground truth only; runs after
        // the run's result is persisted so `replay` still uses the pre-run `profile_snapshot`.
        self.update_profiles_after_run(task, &candidates);
        Ok(result)
    }

    fn update_profiles_after_run(&self, task: &Task, candidates: &[Candidate]) {
        // A schema describes the answer's shape, not the answer: it cannot say whether a
        // candidate is right, so it must not become ground truth.
        if task
            .expected_output
            .as_deref()
            .is_some_and(crate::validators::is_json_schema)
        {
            return;
        }
        let Some(deciding_round) = candidates.iter().map(|c| c.round).max() else {
            return;
        };
        let active = active_set(candidates, deciding_round);
        let observations: Vec<(&str, f64)> = active
            .iter()
            .filter_map(|candidate| {
                let obs = match candidate.validation.as_ref().map(|v| v.status) {
                    Some(ValidationState::Passed) => Some(1.0),
                    Some(ValidationState::Failed) => Some(0.0),
                    _ => task.expected_output.as_deref().and_then(|expected| {
                        if task.task_type == TaskType::Code && expected.contains("#[test]") {
                            None
                        } else if candidate.content.trim() == expected.trim() {
                            Some(1.0)
                        } else {
                            Some(0.0)
                        }
                    }),
                }?;
                Some((candidate.model_id.as_str(), obs))
            })
            .collect();
        if observations.is_empty() {
            return;
        }
        let snapshot = {
            let mut guard = self
                .profiles
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut changed = false;
            for (model_id, obs) in observations {
                let profile = guard
                    .entry(model_id.to_string())
                    .or_insert_with(|| ModelProfile::cold_start(model_id));
                if profile.observe(QualityField::Generation, obs).is_ok() {
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            guard.clone()
        };
        if let Some(path) = self.config.general.profile_file.as_deref() {
            if let Err(err) = seeding::save_profiles(path, &snapshot) {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "could not persist updated profiles after run"
                );
            }
        }
    }

    async fn run_generation_phase(
        &self,
        ctx: RoundContext<'_>,
        rebuild: Option<&[String]>,
    ) -> Result<Vec<Candidate>, ConvergeError> {
        let RoundContext {
            run_id,
            round,
            task,
            models,
            budget,
            seed,
            temperature,
            ..
        } = ctx;
        let generation = Instant::now();
        let sink = self
            .event_sinks
            .read()
            .ok()
            .and_then(|guard| guard.get(&run_id).cloned());
        let recovered: Vec<_> = rebuild
            .filter(|ids| !ids.is_empty())
            .map(|ids| {
                models
                    .iter()
                    .filter(|model| ids.contains(&model.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let models = if recovered.is_empty() {
            models
        } else {
            &recovered
        };
        let estimator = self.token_estimator();
        let active = orchestration::GenerationRound {
            run_id,
            round,
            task,
            models,
            temperature,
            max_output_tokens: budget.max_output_tokens,
            seed,
            min_successful_generations: if task.strategy == Strategy::SingleBest {
                1
            } else {
                self.config.orchestration.min_successful_generations
            },
            max_parallel_requests: budget.max_parallel_requests,
            max_requests: budget.max_requests,
            request_timeout: Duration::from_secs(budget.request_timeout_seconds),
            max_retries: self.config.network.max_retries,
        }
        .generate_with_sink(
            &self.pool,
            Arc::clone(&self.provider),
            orchestration::GenerationOptions {
                estimator: &*estimator,
                usage_estimator: Arc::clone(&estimator),
                sink: sink.as_ref(),
                replace: rebuild.is_some(),
                max_total_tokens: budget.max_total_tokens,
                wait_for_all: task.consensus_mode == ConsensusMode::MajorityVote,
            },
        )
        .await?
        .candidates;
        let (input_tokens, output_tokens) = tokens(&active);
        self.event(
            run_id,
            Some(round),
            "generation_completed",
            serde_json::json!({
                "candidates": active.len(),
                "models": models.len(),
                "latency_ms": generation.elapsed().as_millis() as u64,
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
            }),
        )
        .await?;
        Ok(active)
    }

    async fn run_validation_phase(
        &self,
        run_id: Uuid,
        round: u8,
        task: &Task,
        active: &mut [Candidate],
    ) -> Result<(), ConvergeError> {
        self.validate(task, active).await;
        storage::save_validations(&self.pool, active).await?;
        let invalid = active
            .iter()
            .filter(|candidate| {
                candidate
                    .validation
                    .as_ref()
                    .is_some_and(|validation| validation.status == ValidationState::Failed)
            })
            .count();
        self.event(
            run_id,
            Some(round),
            "validation_completed",
            serde_json::json!({ "candidates": active.len(), "failed": invalid }),
        )
        .await?;
        if invalid > 0 {
            self.event(
                run_id,
                Some(round),
                "validation_failed",
                serde_json::json!({ "candidates": invalid }),
            )
            .await?;
        }
        Ok(())
    }

    async fn run_review_phase(
        &self,
        ctx: RoundContext<'_>,
        active: &[Candidate],
        previous: Option<&RoundState>,
    ) -> Result<Vec<ReviewSession>, ConvergeError> {
        let RoundContext {
            run_id,
            round,
            task,
            models,
            rubric,
            budget,
            seed,
            temperature,
            deadline,
            ..
        } = ctx;
        let reviewing = Instant::now();
        let round_sessions = self
            .review(&ReviewRound {
                run_id,
                round,
                task,
                reviewers: models,
                candidates: active,
                previous: previous.map(|state| state.ordered.as_slice()),
                rubric,
                max_output_tokens: budget.max_output_tokens,
                keep: None,
                profiles: ctx.profiles,
                budget,
                seed,
                temperature,
            })
            .await?;
        self.stop_if_done(run_id, round, deadline).await?;
        self.event(
            run_id,
            Some(round),
            "review_completed",
            serde_json::json!({
                "sessions": round_sessions.len(),
                "latency_ms": reviewing.elapsed().as_millis() as u64,
            }),
        )
        .await?;
        Ok(round_sessions)
    }

    async fn run_revision_phase(
        &self,
        ctx: RoundContext<'_>,
        rev: RevisionState<'_>,
    ) -> Result<bool, ConvergeError> {
        let RoundContext {
            run_id,
            round,
            task,
            models,
            rubric,
            budget,
            seed,
            temperature,
            deadline,
            ..
        } = ctx;
        let RevisionState {
            active,
            candidates,
            round_sessions,
            sessions,
            previous,
            profiles,
            state,
        } = rev;
        if !revision::required(
            state.rater,
            self.config.orchestration.critical_disagreement_below,
            false,
        ) {
            return Ok(false);
        }
        let replacements = self
            .revise(&RevisionRound {
                run_id,
                round,
                task,
                active,
                sessions: round_sessions,
                models,
                state,
                budget,
                seed,
                temperature,
                replace: false,
            })
            .await?;
        self.stop_if_done(run_id, round, deadline).await?;
        if replacements.is_empty() {
            return Ok(false);
        }
        let placed = revision::apply(active, &replacements);
        candidates.extend(replacements.iter().cloned());
        if placed {
            // §4.5: only the reviewers that saw a replaced candidate judge again;
            // the rest saw an unchanged set, and their stored score cannot repeat.
            let replaced: BTreeSet<Uuid> = replacements
                .iter()
                .filter_map(|candidate| candidate.parent_id)
                .collect();
            // §11.1: the re-eval's scores belong to the revisions; the originals
            // already spent this round's row for their reviewer.
            let revised: BTreeSet<Uuid> =
                replacements.iter().map(|candidate| candidate.id).collect();
            let asked: Vec<ModelConfig> = models
                .iter()
                .filter(|model| {
                    round_sessions.iter().any(|session| {
                        session.reviewer_id == model.id
                            && session
                                .visible_candidates
                                .iter()
                                .any(|id| replaced.contains(id))
                    })
                })
                .cloned()
                .collect();
            if !asked.is_empty() {
                sessions.extend(
                    self.review(&ReviewRound {
                        run_id,
                        round,
                        task,
                        reviewers: &asked,
                        candidates: active,
                        previous: previous.map(|state| state.ordered.as_slice()),
                        rubric,
                        max_output_tokens: budget.max_output_tokens,
                        keep: Some(&revised),
                        profiles,
                        budget,
                        seed,
                        temperature,
                    })
                    .await?,
                );
            }
        }
        self.event(
            run_id,
            Some(round),
            "revision_completed",
            serde_json::json!({ "revisions": replacements.len() }),
        )
        .await?;
        *state = round_state(
            &self.config,
            task,
            &self.config.models,
            active,
            sessions,
            round,
            profiles,
        );
        Ok(placed)
    }
}
