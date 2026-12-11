//! Pure decision functions for scoring, ranking, convergence, and final result synthesis.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use converge_models::{
    Candidate, CandidateKind, ConfidenceBand, ConsensusMode, ConsensusResult, ConvergeError,
    ExecutionBudget, Flag, ModelConfig, ModelProfile, ReviewSession, Strategy, Task,
    TerminationReason, ValidationState,
};
use uuid::Uuid;

use crate::budget::{Ledger, Spending};
use crate::config::Config;
use crate::request::Policy;
use crate::{
    agreement, convergence, data, quality, ranking, revision, selection, synthesis, validators,
    weights,
};

/// §5: one round's recorded votes, aggregated once — the convergence arm and the final
/// result both read it, and `replay` reads it back from the same rows.
#[derive(Clone)]
pub(super) struct RoundState {
    /// The §4.2.7 order, best first.
    pub(super) ordered: Vec<Ruled>,
    pub(super) flags: Vec<Flag>,
    /// The round's `r̄`.
    pub(super) rater: f64,
    pub(super) answer_agreement: f64,
    pub(super) producers: Vec<ranking::ProducerGroup>,
}

/// §4.2.7: one candidate with the scores the decision reads.
#[derive(Clone)]
pub(super) struct Ruled {
    pub(super) candidate: Candidate,
    pub(super) quality_score: f64,
    pub(super) v: f64,
    pub(super) consensus_score: f64,
}

/// §4.7.1: what the recorded synthesis attempt came to. `accepted` is the verdict plus the
/// quality gate and the validator; `flags` always carry the verdict's own flags.
struct SynthesisOutcome {
    ruled: Ruled,
    /// The two candidates the synthesizer was shown, in consensus order (§4.7.2).
    pair: (Uuid, Uuid),
    accepted: bool,
    flags: Vec<Flag>,
}

/// Inputs to the deterministic §5/§11.5 decision computation.
pub(super) struct DecisionInput<'a> {
    pub(super) config: &'a Config,
    pub(super) task: &'a Task,
    pub(super) candidates: &'a [Candidate],
    pub(super) sessions: &'a [ReviewSession],
    pub(super) run_id: Uuid,
    pub(super) spent: Spending,
    pub(super) profiles: &'a BTreeMap<String, ModelProfile>,
    pub(super) context_overflow: bool,
}

/// §5/§11.5: the whole decision, over the recorded rows — `execute`'s round loop with no
/// request, no clock and no config from disk. `execute` calls it with the rows it just wrote
/// and `replay` with the rows it read back, so the two are one computation.
pub(super) fn decide(input: &DecisionInput<'_>) -> Result<ConsensusResult, ConvergeError> {
    let DecisionInput {
        config,
        task,
        candidates,
        sessions,
        run_id,
        spent,
        profiles,
        context_overflow,
    } = *input;
    let budget = config.resolve_budget(task.budget.as_ref(), None)?;
    // §11.5: the ceiling is judged on the run's recorded requests, the same rows `replay`
    // reads, so execute and replay reach one termination.
    let ledger = Ledger::new(budget.clone()).with_spent(spent);
    let rounds: Vec<u8> = candidates
        .iter()
        .map(|candidate| candidate.round)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let last_round = *rounds.last().ok_or(ConvergeError::InsufficientCandidates {
        need: config.orchestration.min_successful_generations,
        got: 0,
    })?;
    // The count is the deciding round's own set: `candidates` also holds the earlier rounds,
    // and "need 3, got 6" told a reader nothing about what actually fell short.
    let insufficient = || ConvergeError::InsufficientCandidates {
        need: config.orchestration.min_successful_generations,
        got: active_set(candidates, last_round).len(),
    };

    // §5: the first round that stops decides; a run that never does stops on its last
    // recorded round, which is where `execute` stopped asking.
    let mut previous: Option<RoundState> = None;
    let mut terminal = None;
    let mut terminal_zero_review = false;
    for &round in &rounds {
        let active = active_set(candidates, round);
        let round_sess = round_sessions(sessions, round, &active);
        let is_zero_review = zero_review_active(config, task, &active) && round_sess.is_empty();
        let state = round_state(
            config,
            task,
            &config.models,
            &active,
            sessions,
            round,
            profiles,
        );
        if is_zero_review {
            if needs_verify_repair(config, task, &active) && round < last_round {
                previous = Some(state);
                continue;
            }
            let reason = if needs_verify_repair(config, task, &active) {
                if ledger.exhausted() || !ledger.can_request() {
                    TerminationReason::BudgetExhausted
                } else {
                    TerminationReason::MaxRoundsReached
                }
            } else {
                TerminationReason::Converged
            };
            terminal = Some((state, reason));
            terminal_zero_review = true;
            break;
        }
        let stopped = if round1_early_converged(config, round, &state) {
            Some(TerminationReason::Converged)
        } else {
            convergence::stop(
                &convergence::AfterRound {
                    round,
                    candidates: active.len(),
                    previous: previous.as_ref().map(|state| state.producers.as_slice()),
                    current: &state.producers,
                    quality_gap: quality_gap(previous.as_ref(), &state),
                    rater_agreement: state.rater,
                },
                &limits(config, &budget),
                round == last_round && ledger.exhausted(),
            )
        };
        if stopped.is_some() || round == last_round {
            terminal = Some((
                state,
                stopped.unwrap_or(TerminationReason::MaxRoundsReached),
            ));
            break;
        }
        previous = Some(state);
    }
    // The candidate list is non-empty, so the last recorded round always ends the loop.
    let (state, mut termination) = terminal.expect("the loop ends on its last round");
    let mut flags = state.flags.clone();
    if context_overflow {
        push(&mut flags, Flag::ContextOverflow);
    }
    // §3.6: the ledger's own flags — a provider that left the usage out, and the growth
    // reserve being spent. Both come from the recorded requests, so a replay agrees.
    for flag in ledger.flags(state.producers.len()) {
        push(&mut flags, flag);
    }

    let minimum = config.consensus.minimum_quality_score;
    let mut forced_band = None;
    let mut synthesis_pair = None;
    let (final_ruled, mut final_source, confidence_signal, mut confidence_band) =
        if terminal_zero_review {
            let final_ruled = if task.consensus_mode == ConsensusMode::MajorityVote {
                let active = active_set(candidates, last_round);
                let families = config
                    .models
                    .iter()
                    .map(|model| (model.id.clone(), model.family.clone()))
                    .collect();
                let (winner, _, _) = crate::agreement::majority_winner(
                    &active,
                    task.task_type,
                    &config.validators.enabled,
                    &families,
                )
                .ok_or_else(insufficient)?;
                state
                    .ordered
                    .iter()
                    .find(|ruled| ruled.candidate.id == winner.id)
            } else {
                state.ordered.first()
            }
            .cloned()
            .ok_or_else(insufficient)?;
            let val_status = final_ruled
                .candidate
                .validation
                .as_ref()
                .map_or(ValidationState::NotConfigured, |v| v.status);
            let signal = match val_status {
                ValidationState::Passed => {
                    0.4 * 1.0 + 0.3 * state.answer_agreement + 0.3 * final_ruled.v
                }
                ValidationState::Failed => 0.0,
                ValidationState::NotConfigured | ValidationState::Skipped => 0.5,
            };
            let band_val = band(
                signal,
                config.consensus.low_confidence_below,
                config.consensus.high_confidence_above,
            );
            (
                final_ruled,
                converge_models::FinalSource::BestCandidate,
                signal,
                band_val,
            )
        } else {
            // §5: the critical-disagreement stop — no reviewer to add, and revision already spent.
            if termination != TerminationReason::Converged {
                let revised = candidates.iter().any(|candidate| {
                    candidate.round == last_round && candidate.kind == CandidateKind::Revision
                });
                forced_band = revision::stop(
                    state.rater,
                    config.orchestration.critical_disagreement_below,
                    false,
                    !revised,
                )
                .map(|stopped| {
                    termination = stopped.termination;
                    push(&mut flags, stopped.flag);
                    stopped.confidence_band
                });
            }

            // §4.7.1 then §4.7.2: an accepted synthesis is the final answer; otherwise the chain.
            let outcome = synthesis_outcome(config, task, &state, candidates, sessions, last_round);
            let chain = || -> Result<(Ruled, converge_models::FinalSource), ConvergeError> {
                let ordered: Vec<(Candidate, f64)> = state
                    .ordered
                    .iter()
                    .map(|ruled| (ruled.candidate.clone(), ruled.quality_score))
                    .collect();
                let (final_candidate, source) =
                    synthesis::fallback(&ordered, minimum).ok_or_else(insufficient)?;
                let ruled = state
                    .ordered
                    .iter()
                    .find(|ruled| ruled.candidate.id == final_candidate.id)
                    .expect("the fallback chain picks from the ordered candidates")
                    .clone();
                Ok((ruled, source))
            };
            let (final_ruled, final_source) = match outcome {
                Some(outcome) if outcome.accepted => {
                    synthesis_pair = Some(outcome.pair);
                    (outcome.ruled, converge_models::FinalSource::Synthesis)
                }
                Some(outcome) => {
                    for flag in outcome.flags {
                        push(&mut flags, flag);
                    }
                    chain()?
                }
                None => chain()?,
            };
            let confidence_signal = 0.4 * (final_ruled.consensus_score / 10.0)
                + 0.3 * state.rater
                + 0.3 * final_ruled.v;
            let mut confidence_band = band(
                confidence_signal,
                config.consensus.low_confidence_below,
                config.consensus.high_confidence_above,
            );
            if flags.contains(&Flag::InsufficientReviewers) {
                confidence_band = step_down(confidence_band);
            }
            (
                final_ruled,
                final_source,
                confidence_signal,
                confidence_band,
            )
        };
    if let Some(ratio) = config.consensus.effective_votes_ratio {
        confidence_band = crate::effective_votes::discount_band(confidence_band, ratio);
    }
    let validation = final_ruled
        .candidate
        .validation
        .clone()
        .expect("every candidate is validated before the decision");
    if validation.status == ValidationState::Failed {
        push(&mut flags, Flag::ValidationFailed);
        confidence_band = ConfidenceBand::Low;
    }
    if final_ruled.candidate.truncated {
        push(&mut flags, Flag::Truncated);
    }
    if let Some(forced) = forced_band {
        confidence_band = forced;
    }
    // §4.2.6/§5: the quality gate is its own mandatory stop (not applied on zero-review).
    if !terminal_zero_review {
        if let Some(veto) = quality::gate(final_ruled.quality_score, minimum) {
            push(&mut flags, veto.flag);
            confidence_band = ConfidenceBand::Low;
            final_source = veto.final_source;
            termination = veto.termination;
        }
    }

    // §7.6: an accepted synthesis carries the two candidates it was built from; a fallback
    // carries only the final one. The pair comes from the synthesis verdict, not from a
    // second reading of the ranking, so the two cannot disagree.
    let mut selected_candidates = vec![final_ruled.candidate.id];
    if final_source == converge_models::FinalSource::Synthesis {
        if let Some((first, second)) = synthesis_pair {
            selected_candidates.extend([first, second]);
        }
    }

    Ok(ConsensusResult {
        run_id,
        answer: final_ruled.candidate.content.clone(),
        final_candidate_id: final_ruled.candidate.id,
        final_source,
        confidence_band,
        confidence_signal,
        consensus_score: final_ruled.consensus_score,
        quality_score: final_ruled.quality_score,
        rater_agreement: state.rater,
        answer_agreement: state.answer_agreement,
        rounds: last_round,
        selected_candidates,
        // §7.6: the flags carry what is unresolved; this list stays empty in v0.1.
        unresolved_issues: Vec::new(),
        flags,
        termination,
        validation,
    })
}

/// §3.4: the active set of one round — its generated candidates, with a revision standing in
/// for the original it replaced. A synthesis is judged beside the set, never in it.
pub(super) fn active_set(candidates: &[Candidate], round: u8) -> Vec<Candidate> {
    let superseded: BTreeSet<Uuid> = candidates
        .iter()
        .filter(|candidate| candidate.round == round && candidate.parent_id.is_some())
        .filter_map(|candidate| candidate.parent_id)
        .collect();
    candidates
        .iter()
        .filter(|candidate| {
            candidate.round == round
                && candidate.kind != CandidateKind::Synthesis
                && !superseded.contains(&candidate.id)
        })
        .cloned()
        .collect()
}

/// §11.1: one round's sessions over the active set. A session that saw a candidate the set no
/// longer holds (a synthesis, or an original its revision replaced) is not a vote on this set:
/// its ranking and scores already cover exactly what it saw, so nothing else has to be clipped.
/// When a reviewer answered twice — the re-eval after a revision — the later answer is the one
/// that counts, which is also the order a replay reads back.
fn round_sessions(
    sessions: &[ReviewSession],
    round: u8,
    active: &[Candidate],
) -> Vec<ReviewSession> {
    let ids: BTreeSet<Uuid> = active.iter().map(|candidate| candidate.id).collect();
    let mut kept: Vec<ReviewSession> = Vec::new();
    for session in sessions.iter().filter(|session| session.round == round) {
        if !session
            .visible_candidates
            .iter()
            .all(|candidate| ids.contains(candidate))
        {
            continue;
        }
        kept.retain(|earlier| earlier.reviewer_id != session.reviewer_id);
        kept.push(session.clone());
    }
    kept
}

/// §7.2/§8.3: a review request's policy — the round's resolved budget, so a task or CLI
/// override reaches the reviewers the way it reaches generation and revision.
pub(super) fn review_policy(budget: &ExecutionBudget, max_retries: u32) -> Policy {
    Policy {
        cache_only: false,
        max_requests: budget.max_requests,
        max_total_tokens: budget.max_total_tokens,
        request_timeout: Duration::from_secs(budget.request_timeout_seconds),
        max_retries,
    }
}

/// §5: the limits the convergence arm reads.
pub(super) fn limits(config: &Config, budget: &ExecutionBudget) -> convergence::Limits {
    convergence::Limits {
        max_rounds: budget.max_rounds,
        min_score_gap: config.consensus.min_score_gap,
        reviewer_add_below: config.orchestration.reviewer_add_below,
    }
}

/// §4.7.1: validation-aware synthesis pair — when any candidate passed external
/// validation, only `Passed` candidates are eligible (preserving `state.ordered` order,
/// and returning `None` if fewer than 2 passed so a sole verified winner is never
/// overwritten by synthesis). Otherwise falls back to the top two by consensus score.
pub(super) fn synthesis_pair(state: &RoundState) -> Option<(&Ruled, &Ruled)> {
    let has_passed = state.ordered.iter().any(|ruled| {
        ruled
            .candidate
            .validation
            .as_ref()
            .is_some_and(|validation| validation.status == ValidationState::Passed)
    });
    if has_passed {
        let passed: Vec<&Ruled> = state
            .ordered
            .iter()
            .filter(|ruled| {
                ruled
                    .candidate
                    .validation
                    .as_ref()
                    .is_some_and(|validation| validation.status == ValidationState::Passed)
            })
            .collect();
        let (Some(first), Some(second)) = (passed.first(), passed.get(1)) else {
            return None;
        };
        return Some((*first, *second));
    }
    let ranked = by_consensus(state);
    let (Some(first), Some(second)) = (ranked.first(), ranked.get(1)) else {
        return None;
    };
    Some((*first, *second))
}

/// Decisive-lead synthesis gate: skips `Hybrid` synthesis when `consensus.synthesis_max_quality_gap`
/// is configured, the #1 candidate clears `minimum_quality_score`, and its quality lead over #2
/// strictly exceeds that cap.
pub(super) fn synthesis_pair_for<'a>(
    state: &'a RoundState,
    consensus: &crate::config::ConsensusConfig,
) -> Option<(&'a Ruled, &'a Ruled)> {
    let (first, second) = synthesis_pair(state)?;
    if let Some(max_gap) = consensus.synthesis_max_quality_gap {
        if first.quality_score >= consensus.minimum_quality_score
            && (first.quality_score - second.quality_score) > max_gap
        {
            return None;
        }
    }
    Some((first, second))
}

/// Optional Round-1 unanimous/high-agreement early convergence shared by `drive` and `replay`.
pub(super) fn round1_early_converged(config: &Config, round: u8, state: &RoundState) -> bool {
    if state.flags.contains(&Flag::InsufficientAgreementData) {
        return false;
    }
    let ranked = by_consensus(state);
    let (Some(first), Some(second)) = (ranked.first(), ranked.get(1)) else {
        return false;
    };
    convergence::early_stop_round1(
        round,
        state.rater,
        first.quality_score,
        config.consensus.minimum_quality_score,
        first.consensus_score - second.consensus_score,
        config.consensus.min_score_gap,
        config.consensus.early_stop_agreement,
    )
}

/// §5: compact mode's Δ — the best candidate's producer's `quality_score` against the same
/// producer's candidate last round; `None` when that producer had none.
pub(super) fn quality_gap(previous: Option<&RoundState>, current: &RoundState) -> Option<f64> {
    let previous = previous?;
    let best = by_consensus(current).first().copied()?;
    let before = previous
        .ordered
        .iter()
        .find(|ruled| ruled.candidate.model_id == best.candidate.model_id)?;
    Some(best.quality_score - before.quality_score)
}

/// §11.2/§14.2: the token totals an event reports; a provider that reports nothing counts 0.
pub(super) fn tokens(candidates: &[Candidate]) -> (u64, u64) {
    candidates
        .iter()
        .fold((0, 0), |(input, output), candidate| {
            (
                input + candidate.token_usage.input_tokens.unwrap_or(0),
                output + candidate.token_usage.output_tokens.unwrap_or(0),
            )
        })
}

/// §3.4: the visible-set key — the previous round's `consensus_score` of the same producer,
/// and the cold prior `1.0` on the first round.
pub(super) fn score(previous: Option<&[Ruled]>, candidate: &Candidate) -> f64 {
    previous
        .and_then(|ruled| {
            ruled
                .iter()
                .find(|ruled| ruled.candidate.model_id == candidate.model_id)
        })
        .map_or(1.0, |ruled| ruled.consensus_score)
}

/// §4.7.1: the round's candidates by `consensus_score` descending, ties by `candidate_id`
/// ascending — the first two are `C1` and `C2`.
pub(super) fn by_consensus(state: &RoundState) -> Vec<&Ruled> {
    let mut ruled: Vec<&Ruled> = state.ordered.iter().collect();
    ruled.sort_by(|left, right| {
        right
            .consensus_score
            .total_cmp(&left.consensus_score)
            .then_with(|| left.candidate.id.cmp(&right.candidate.id))
    });
    ruled
}

/// Whether a `VerifyOnly` round with enabled validators needs another repair round:
/// no active candidate passed validation and at least one failed.
pub(super) fn needs_verify_repair(config: &Config, task: &Task, active: &[Candidate]) -> bool {
    if task.consensus_mode != ConsensusMode::VerifyOnly || !validators_enabled(config) {
        return false;
    }
    let any_passed = active.iter().any(|c| {
        c.validation
            .as_ref()
            .is_some_and(|v| v.status == ValidationState::Passed)
    });
    let any_failed = active.iter().any(|c| {
        c.validation
            .as_ref()
            .is_some_and(|v| v.status == ValidationState::Failed)
    });
    !any_passed && any_failed
}

/// Whether the active round resolves directly from external validation or single-model
/// execution with zero peer review and zero synthesis.
pub(super) fn zero_review_active(config: &Config, task: &Task, active: &[Candidate]) -> bool {
    if task.strategy == Strategy::SingleBest
        || matches!(
            task.consensus_mode,
            ConsensusMode::VerifyOnly | ConsensusMode::MajorityVote
        )
    {
        return true;
    }
    if !validators_enabled(config) {
        return false;
    }
    let mut passed_code: Option<&str> = None;
    for candidate in active {
        let is_passed = candidate
            .validation
            .as_ref()
            .is_some_and(|val| val.status == ValidationState::Passed);
        if !is_passed {
            continue;
        }
        let code = validators::extract_code(&candidate.content).trim();
        match passed_code {
            None => passed_code = Some(code),
            Some(first) if first != code => return false,
            Some(_) => {}
        }
    }
    passed_code.is_some()
}

/// §4.2–§4.6 over one round's recorded answers: weights, the §4.2.4 ranks and scores, the
/// §4.2.7 order, the §4.3 agreements and the §5 producer ranking.
pub(super) fn round_state(
    config: &Config,
    task: &Task,
    models: &[ModelConfig],
    candidates: &[Candidate],
    all_sessions: &[ReviewSession],
    round: u8,
    profiles: &BTreeMap<String, ModelProfile>,
) -> RoundState {
    let sessions = round_sessions(all_sessions, round, candidates);
    let active_ids: BTreeSet<Uuid> = candidates.iter().map(|candidate| candidate.id).collect();
    let mut prior_scores: BTreeMap<(&str, Uuid), f64> = BTreeMap::new();
    for session in all_sessions.iter().filter(|session| session.round == round) {
        for evaluation in &session.evaluations {
            if active_ids.contains(&evaluation.candidate_id) {
                prior_scores
                    .entry((session.reviewer_id.as_str(), evaluation.candidate_id))
                    .or_insert(evaluation.weighted_score);
            }
        }
    }
    let validators_enabled = validators_enabled(config);
    let mut flags = Vec::new();
    // §4.9 rule 3: a candidate too long for a data block is never shown to a reviewer.
    if candidates
        .iter()
        .any(|candidate| !data::fits(&candidate.content))
    {
        push(&mut flags, Flag::ContextOverflow);
    }

    let families: HashMap<String, String> = models
        .iter()
        .map(|model| (model.id.clone(), model.family.clone()))
        .collect();

    if sessions.is_empty() && zero_review_active(config, task, candidates) {
        let mut sorted: Vec<&Candidate> = candidates.iter().collect();
        let val_priority = |candidate: &Candidate| -> u8 {
            if !validators_enabled {
                return 1;
            }
            match candidate
                .validation
                .as_ref()
                .map_or(ValidationState::NotConfigured, |v| v.status)
            {
                ValidationState::Passed => 0,
                ValidationState::NotConfigured | ValidationState::Skipped => 1,
                ValidationState::Failed => 2,
            }
        };
        let seeded_quality = |candidate: &Candidate| -> f64 {
            profiles
                .get(&candidate.model_id)
                .filter(|profile| profile.observations.generation > 0)
                .map_or(0.5, |profile| profile.generation_quality)
        };
        sorted.sort_by(|a, b| {
            val_priority(a)
                .cmp(&val_priority(b))
                .then_with(|| {
                    validation_score(b, validators_enabled)
                        .total_cmp(&validation_score(a, validators_enabled))
                })
                .then_with(|| seeded_quality(b).total_cmp(&seeded_quality(a)))
                .then_with(|| a.id.cmp(&b.id))
        });

        let len = sorted.len();
        let denom = len.saturating_sub(1).max(1) as f64;
        let mut ordered = Vec::with_capacity(len);
        let mut producer_inputs = Vec::with_capacity(len);
        for (pos, candidate) in sorted.into_iter().enumerate() {
            let rank = pos as f64 / denom;
            let v = validation_score(candidate, validators_enabled);
            let is_passed = validators_enabled
                && candidate
                    .validation
                    .as_ref()
                    .is_some_and(|val| val.status == ValidationState::Passed);
            let quality_score = if is_passed {
                10.0
            } else {
                (seeded_quality(candidate) * 10.0).clamp(0.0, 10.0)
            };
            producer_inputs.push((candidate.model_id.as_str(), rank, quality_score));
            ordered.push(Ruled {
                candidate: candidate.clone(),
                quality_score,
                v,
                consensus_score: 10.0 * (1.0 - rank),
            });
        }
        let producers = ranking::producers(&producer_inputs);
        let answers = agreement::answer_agreement(
            candidates,
            task.task_type,
            &config.validators.enabled,
            &families,
        );
        if answers.degenerate {
            push(&mut flags, Flag::AnswerAgreementDegenerate);
        }
        return RoundState {
            ordered,
            flags,
            rater: answers.value,
            answer_agreement: answers.value,
            producers,
        };
    }

    let panel_weights = weights::reviewer_weights(
        &sessions
            .iter()
            .map(|session| session.reviewer_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|id| weights::Reviewer {
                family: family(models, &id).to_string(),
                review_quality: profiles
                    .get(&id)
                    .filter(|profile| profile.observations.review > 0)
                    .map(|profile| profile.review_quality),
                id,
            })
            .collect::<Vec<_>>(),
        config.orchestration.family_weight_cap,
    );
    if panel_weights.family_capped {
        push(&mut flags, Flag::FamilyWeightCapped);
    }
    if panel_weights.diversity_limited {
        push(&mut flags, Flag::ReviewerDiversityLimited);
    }
    if panel_weights.uncalibrated {
        push(&mut flags, Flag::UncalibratedReviewers);
    }

    // §4.2.4: every session's normalized ranks and scores, weighted by its reviewer.
    let mode = ranking::Mode::of(candidates.len());
    let mut ranks: BTreeMap<Uuid, Vec<(f64, f64)>> = BTreeMap::new();
    let mut scores: BTreeMap<Uuid, Vec<(f64, f64)>> = BTreeMap::new();
    let mut resolved_sessions: Vec<(&ReviewSession, BTreeMap<Uuid, f64>)> =
        Vec::with_capacity(sessions.len());
    for session in &sessions {
        let mut absolute: BTreeMap<Uuid, f64> = session
            .evaluations
            .iter()
            .map(|evaluation| (evaluation.candidate_id, evaluation.weighted_score))
            .collect();
        for cid in &session.visible_candidates {
            absolute.entry(*cid).or_insert_with(|| {
                prior_scores
                    .get(&(session.reviewer_id.as_str(), *cid))
                    .copied()
                    .unwrap_or(0.0)
            });
        }
        resolved_sessions.push((session, absolute));
    }
    for (session, absolute) in &resolved_sessions {
        let Some(weight) = panel_weights.weights.get(&session.reviewer_id) else {
            continue;
        };
        let normalized = ranking::normalized(&session.ranking, mode, |id| {
            absolute.get(&id).copied().unwrap_or(0.0)
        });
        for (id, rank) in normalized {
            ranks.entry(id).or_default().push((rank, *weight));
        }
        for (&id, &score) in absolute {
            scores.entry(id).or_default().push((score, *weight));
        }
    }

    let minimum_reviewers = config.orchestration.minimum_reviewers;
    let mut entries = Vec::new();
    for candidate in candidates {
        let Some(weighted) = ranks
            .get(&candidate.id)
            .and_then(|pairs| weights::weighted_rank(pairs))
        else {
            continue;
        };
        let Some(quality_score) = scores
            .get(&candidate.id)
            .and_then(|pairs| quality::quality_score(pairs, candidate.truncated))
        else {
            continue;
        };
        // §3.5: a panel shorter than `minimum_reviewers` keeps the candidate with the flag,
        // and §4.2.4 reports the single-reviewer case on its own.
        if ranks[&candidate.id].len() < minimum_reviewers || weighted.insufficient_reviewers {
            push(&mut flags, Flag::InsufficientReviewers);
        }
        entries.push(selection::Entry {
            candidate,
            rank: weighted.rank,
            quality_score,
            v: validation_score(candidate, validators_enabled),
        });
    }

    let selection_mode = selection::mode(validators_enabled, &entries);
    let ordered = order(
        &entries,
        selection_mode,
        config.consensus.minimum_quality_score,
    );
    let producers = ranking::producers(
        &entries
            .iter()
            .map(|entry| {
                (
                    entry.candidate.model_id.as_str(),
                    entry.rank,
                    entry.quality_score,
                )
            })
            .collect::<Vec<_>>(),
    );

    // §4.3.1/§4.3.2: the panel's and the answers' agreement over the same round.
    let votes: Vec<agreement::ReviewVote> = resolved_sessions
        .into_iter()
        .map(|(session, absolute)| agreement::ReviewVote {
            ranking: session.ranking.clone(),
            scores: absolute.into_iter().collect(),
        })
        .collect();
    let rater = agreement::rater_agreement(&votes, mode);
    if rater.insufficient_data {
        push(&mut flags, Flag::InsufficientAgreementData);
    }
    let answers = agreement::answer_agreement(
        candidates,
        task.task_type,
        &config.validators.enabled,
        &families,
    );
    if answers.degenerate {
        push(&mut flags, Flag::AnswerAgreementDegenerate);
    }

    RoundState {
        ordered: ordered
            .into_iter()
            .map(|entry| Ruled {
                candidate: entry.candidate.clone(),
                quality_score: entry.quality_score,
                v: entry.v,
                consensus_score: 10.0 * (1.0 - entry.rank),
            })
            .collect(),
        flags,
        rater: rater.value,
        answer_agreement: answers.value,
        producers,
    }
}

/// §4.7.1: the recorded synthesis attempt, if the run made one. `C1`/`C2` are the two best
/// candidates by `consensus_score`; the judging sessions are the ones that saw `S`.
fn synthesis_outcome(
    config: &Config,
    task: &Task,
    state: &RoundState,
    candidates: &[Candidate],
    sessions: &[ReviewSession],
    round: u8,
) -> Option<SynthesisOutcome> {
    let synthesis = candidates
        .iter()
        .find(|candidate| candidate.round == round && candidate.kind == CandidateKind::Synthesis)?;
    let (first, second) = synthesis_pair_for(state, &config.consensus)?;
    let judged: Vec<&ReviewSession> = sessions
        .iter()
        .filter(|session| {
            session.round == round && session.visible_candidates.contains(&synthesis.id)
        })
        .collect();

    let mut tally = synthesis::Tally::default();
    for session in &judged {
        tally.observe(
            &session.ranking,
            synthesis.id,
            first.candidate.id,
            second.candidate.id,
        );
    }
    let verdict = synthesis::verdict(task.consensus_mode, &tally)?;
    // §4.2.5 over the judges that scored `S`; the panel has no calibration, so every judge
    // weighs the same.
    let scores: Vec<(f64, f64)> = judged
        .iter()
        .flat_map(|session| {
            session
                .evaluations
                .iter()
                .filter(|evaluation| evaluation.candidate_id == synthesis.id)
                .map(|evaluation| (evaluation.weighted_score, 1.0))
        })
        .collect();
    let quality_score = quality::quality_score(&scores, synthesis.truncated).unwrap_or_default();
    let v = validation_score(synthesis, validators_enabled(config));
    let accepted = verdict.score.is_some()
        && quality::gate(quality_score, config.consensus.minimum_quality_score).is_none()
        && synthesis
            .validation
            .as_ref()
            .is_none_or(|validation| validation.status != ValidationState::Failed);
    Some(SynthesisOutcome {
        ruled: Ruled {
            candidate: synthesis.clone(),
            quality_score,
            v,
            consensus_score: verdict.score.unwrap_or_default(),
        },
        pair: (first.candidate.id, second.candidate.id),
        accepted,
        flags: verdict.flags,
    })
}

/// §4.6/§7.8: whether any validator is configured under `[validators].enabled`.
pub(super) fn validators_enabled(config: &Config) -> bool {
    !config.validators.enabled.is_empty()
}

/// §4.6: the candidate's `V`, read back from the checks it recorded.
fn validation_score(candidate: &Candidate, configured: bool) -> f64 {
    candidate.validation.as_ref().map_or(0.5, |validation| {
        validators::assess(&validation.checks, configured).v
    })
}

/// §11.1 `runs.config_hash`: a quick comparison key over the snapshot bytes.
pub(super) fn digest(snapshot: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(snapshot.as_bytes());
    format!(
        "sha256:{}",
        hash.iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

pub(super) fn family<'a>(models: &'a [ModelConfig], id: &str) -> &'a str {
    models
        .iter()
        .find(|model| model.id == id)
        .map_or("", |model| model.family.as_str())
}

/// §4.2.7: the full order, one `best` at a time — the chain is a total order, so picking the
/// top of what is left walks it without a second copy of the comparison.
pub(super) fn order<'a>(
    entries: &[selection::Entry<'a>],
    mode: selection::Mode,
    minimum_quality_score: f64,
) -> Vec<selection::Entry<'a>> {
    let mut remaining: Vec<selection::Entry<'a>> = entries.to_vec();
    let mut ordered = Vec::with_capacity(entries.len());
    while let Some(best) = selection::best(&remaining, mode, minimum_quality_score).copied() {
        remaining.retain(|entry| entry.candidate.id != best.candidate.id);
        ordered.push(best);
    }
    ordered
}

/// §4.6 band from the confidence signal; the thresholds are the config's.
fn band(signal: f64, low: f64, high: f64) -> ConfidenceBand {
    if signal < low {
        ConfidenceBand::Low
    } else if signal > high {
        ConfidenceBand::High
    } else {
        ConfidenceBand::Medium
    }
}

/// §4.6: one band step down, never below `Low`.
fn step_down(current: ConfidenceBand) -> ConfidenceBand {
    match current {
        ConfidenceBand::High => ConfidenceBand::Medium,
        ConfidenceBand::Medium | ConfidenceBand::Low => ConfidenceBand::Low,
    }
}

pub(super) fn push(flags: &mut Vec<Flag>, flag: Flag) {
    if !flags.contains(&flag) {
        flags.push(flag);
    }
}
