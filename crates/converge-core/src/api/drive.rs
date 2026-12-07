//! §5 round loop (`Engine::drive`) decomposed into per-phase helpers.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use converge_models::{
    Candidate, ConsensusResult, ConvergeError, ExecutionBudget, ModelConfig, ReviewSession,
    RunState, RunStatus, Strategy, Task, ValidationState,
};
use uuid::Uuid;

use super::Engine;
use super::decide::{
    RoundState, decide, limits, quality_gap, round_state, tokens, zero_review_active,
};
use super::phases::{ReviewRound, RevisionRound, SynthesisRound};
use crate::rubric::Rubric;
use crate::{convergence, orchestration, revision, storage};

impl Engine {
    /// §5's round loop and the closing decision: what `execute` runs once the run and its task
    /// are recorded, and what `runs resume` enters with the rows already written (§12.1).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn drive(
        &self,
        run_id: Uuid,
        task: &Task,
        mut models: Vec<ModelConfig>,
        mut candidates: Vec<Candidate>,
        mut sessions: Vec<ReviewSession>,
        mut previous: Option<RoundState>,
        mut round: u8,
    ) -> Result<ConsensusResult, ConvergeError> {
        self.config.validate_for(task.strategy)?;
        let budget = self.config.resolve_budget(task.budget.as_ref(), None)?;
        // §3.6: one wall clock for the whole run, read between the phases.
        let deadline = Instant::now() + Duration::from_secs(budget.run_timeout_seconds);
        let rubric = Rubric::resolve(task.task_type, &self.config.consensus)?;
        let mut stopped = false;
        while !stopped {
            self.stop_if_done(run_id, round, deadline).await?;
            // §7.2: the ceiling stops the run before another phase is sent.
            let ceiling = self.ledger(run_id, &budget).await?;
            if !ceiling.can_request() || ceiling.exhausted() {
                break;
            }
            let mut active = self
                .run_generation_phase(run_id, round, task, &models, &budget)
                .await?;
            self.stop_if_done(run_id, round, deadline).await?;

            self.run_validation_phase(run_id, round, task, &mut active)
                .await?;
            candidates.extend(active.iter().cloned());

            if zero_review_active(&self.config, task, &active) {
                let state = round_state(
                    &self.config,
                    task,
                    &models,
                    &active,
                    &sessions,
                    round,
                    &self.profiles,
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
                storage::save_round(
                    &self.pool,
                    &RunState {
                        run_id,
                        status: RunStatus::Running,
                        termination: None,
                        current_round: round + 1,
                    },
                    &[],
                )
                .await?;
                break;
            }

            let round_sessions = self
                .run_review_phase(
                    run_id,
                    round,
                    task,
                    &models,
                    &active,
                    previous.as_ref(),
                    &rubric,
                    &budget,
                )
                .await?;
            sessions.extend(round_sessions.iter().cloned());
            self.stop_if_done(run_id, round, deadline).await?;

            // §4.5: revision answers the critical-disagreement path once no reviewer is left.
            let mut state = round_state(
                &self.config,
                task,
                &models,
                &active,
                &sessions,
                round,
                &self.profiles,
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
                    run_id,
                    round,
                    task,
                    &models,
                    &mut active,
                    &mut candidates,
                    &round_sessions,
                    &mut sessions,
                    previous.as_ref(),
                    &rubric,
                    &budget,
                    &mut state,
                )
                .await?;

            // §5: convergence first, then the critical-disagreement stop, then growth — a
            // grown model is the reviewer the critical path would have added next round.
            let spent = self.ledger(run_id, &budget).await?;
            let used = spent.requests();
            let gap = quality_gap(previous.as_ref(), &state);
            let termination = convergence::stop(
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
            );
            let growth = termination
                .is_none()
                .then(|| self.growth_target(&models, &budget, round, active.len(), used))
                .flatten();
            let critical = revision::stop(
                state.rater,
                self.config.orchestration.critical_disagreement_below,
                growth.is_some(),
                revised,
            );
            stopped = termination.is_some() || critical.is_some();
            if let Some(model) = growth {
                storage::append_event(
                    &self.pool,
                    &storage::RunEvent {
                        run_id,
                        round: Some(round),
                        kind: "model_added",
                        payload: &format!(r#"{{"model_id":"{}"}}"#, model.id),
                        created_at: Utc::now(),
                    },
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
                    current_round: round + 1,
                },
                &[],
            )
            .await?;
            previous = Some(state);
            if !stopped {
                round += 1;
            }
        }

        // §4.7.1: synthesis is tried exactly once, after the stopping decision.
        self.synthesize(
            &SynthesisRound {
                run_id,
                round,
                task,
                models: &models,
                budget: &budget,
            },
            &mut candidates,
            &mut sessions,
        )
        .await?;
        let spent = storage::spent(&self.pool, run_id).await?;
        let result = decide(
            &self.config,
            task,
            &candidates,
            &sessions,
            run_id,
            spent,
            &self.profiles,
        )?;
        self.decision_events(run_id, round, &result).await?;
        storage::save_result(&self.pool, &result).await?;
        // §7.7: the checkpoint names the round that would run next.
        storage::save_round(
            &self.pool,
            &RunState {
                run_id,
                status: result.termination.run_status(),
                termination: Some(result.termination),
                current_round: round + 1,
            },
            &[],
        )
        .await?;
        Ok(result)
    }

    async fn run_generation_phase(
        &self,
        run_id: Uuid,
        round: u8,
        task: &Task,
        models: &[ModelConfig],
        budget: &ExecutionBudget,
    ) -> Result<Vec<Candidate>, ConvergeError> {
        let generation = Instant::now();
        let active = orchestration::GenerationRound {
            run_id,
            round,
            task,
            models,
            temperature: self.config.general.temperature,
            max_output_tokens: budget.max_output_tokens,
            seed: self.config.general.seed,
            min_successful_generations: if task.strategy == Strategy::SingleBest {
                1
            } else {
                self.config.orchestration.min_successful_generations
            },
            max_parallel_requests: budget.max_parallel_requests,
            request_timeout: Duration::from_secs(budget.request_timeout_seconds),
            max_retries: self.config.network.max_retries,
        }
        .generate(&self.pool, Arc::clone(&self.provider))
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

    #[allow(clippy::too_many_arguments)]
    async fn run_review_phase(
        &self,
        run_id: Uuid,
        round: u8,
        task: &Task,
        models: &[ModelConfig],
        active: &[Candidate],
        previous: Option<&RoundState>,
        rubric: &Rubric,
        budget: &ExecutionBudget,
    ) -> Result<Vec<ReviewSession>, ConvergeError> {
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
                budget,
            })
            .await?;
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

    #[allow(clippy::too_many_arguments)]
    async fn run_revision_phase(
        &self,
        run_id: Uuid,
        round: u8,
        task: &Task,
        models: &[ModelConfig],
        active: &mut Vec<Candidate>,
        candidates: &mut Vec<Candidate>,
        round_sessions: &[ReviewSession],
        sessions: &mut Vec<ReviewSession>,
        previous: Option<&RoundState>,
        rubric: &Rubric,
        budget: &ExecutionBudget,
        state: &mut RoundState,
    ) -> Result<bool, ConvergeError> {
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
            })
            .await?;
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
                        budget,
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
            models,
            active,
            sessions,
            round,
            &self.profiles,
        );
        Ok(placed)
    }
}
