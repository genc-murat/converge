//! §11.5 deterministic replay and stored-reply reparse helpers for `Engine`.

use std::collections::{BTreeMap, BTreeSet};

use converge_models::{
    Candidate, CandidateKind, ConsensusResult, ConvergeError, ModelProfile, ReviewSession,
};
use converge_providers::GenerationResponse;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::decide::{DecisionInput, decide};
use super::{Engine, TokenEstimator};
use crate::config::Config;
use crate::rubric::Rubric;
use crate::storage::{self, Job, LlmPhase, ReplayInputs};
use crate::{review, templates};

impl Engine {
    /// §11.5: the decision recomputed over the run's snapshots and recorded replies — no
    /// request is made, and the config on disk is never consulted (rule 3).
    pub async fn replay(&self, run_id: Uuid) -> Result<ConsensusResult, ConvergeError> {
        let estimator = self.token_estimator();
        replay_pool(&self.pool, &*estimator, run_id).await
    }
}

/// Keyless/provider-free replay shared between [`Engine::replay`] and [`super::Converge::replay_at`].
pub(super) async fn replay_pool(
    pool: &SqlitePool,
    estimator: &dyn TokenEstimator,
    run_id: Uuid,
) -> Result<ConsensusResult, ConvergeError> {
    let inputs = storage::load_replay_inputs(pool, run_id)
        .await?
        .ok_or_else(|| ConvergeError::Storage(format!("run {run_id} not found")))?;
    let (config, rubric, profiles) = decision_snapshots(run_id, &inputs)?;
    let task = storage::load_task(pool, inputs.task_id)
        .await?
        .ok_or_else(|| ConvergeError::Storage(format!("task {} not found", inputs.task_id)))?;
    let original = storage::load_result(pool, run_id)
        .await?
        .ok_or_else(|| ConvergeError::ReplayUnavailable(format!("run {run_id} has no result")))?;
    let candidates = storage::load_candidates(pool, run_id).await?;
    let recorded = storage::load_review_sessions(pool, run_id).await?;
    let replies = storage::load_replies(pool, run_id).await?;
    let sessions = reparse(&config, &rubric, run_id, &recorded, &replies, &candidates)?;

    let spent = storage::spent_with_estimator(pool, run_id, estimator).await?;
    let context_overflow = storage::has_event(pool, run_id, "context_overflow").await?;
    let replay = decide(&DecisionInput {
        config: &config,
        task: &task,
        candidates: &candidates,
        sessions: &sessions,
        run_id,
        spent,
        profiles: &profiles,
        context_overflow,
    })?;

    let differing = differences(&original, &replay);
    if !differing.is_empty() {
        return Err(ConvergeError::ReplayMismatch(format!(
            "run {run_id} differs in {}",
            differing.join(", ")
        )));
    }
    Ok(replay)
}

pub(super) fn decision_snapshots(
    run_id: Uuid,
    inputs: &ReplayInputs,
) -> Result<(Config, Rubric, BTreeMap<String, ModelProfile>), ConvergeError> {
    if let Some(missing) = inputs.missing() {
        return Err(ConvergeError::ReplayUnavailable(format!(
            "run {run_id} has no {missing}"
        )));
    }
    // Rule 4's prerequisite: the decision layer is only reproducible on the code that
    // made it.
    if inputs.code_version != crate::CODE_VERSION {
        return Err(ConvergeError::ReplayUnavailable(format!(
            "run {run_id} was recorded by code version {}, this binary is {}",
            inputs.code_version,
            crate::CODE_VERSION
        )));
    }
    let config = Config::parse(&inputs.config_snapshot).map_err(|err| {
        ConvergeError::ReplayUnavailable(format!("the config snapshot does not parse: {err}"))
    })?;
    // §11.5 rule 2: the recorded template text has to be the one this build renders.
    templates::verify(&inputs.prompt_template_snapshot)?;
    let rubric: Rubric = serde_json::from_str(&inputs.rubric_snapshot).map_err(|err| {
        ConvergeError::ReplayUnavailable(format!("the rubric snapshot does not parse: {err}"))
    })?;
    let profiles: BTreeMap<String, ModelProfile> = serde_json::from_str(&inputs.profile_snapshot)
        .map_err(|err| {
        ConvergeError::ReplayUnavailable(format!("the profile snapshot does not parse: {err}"))
    })?;
    Ok((config, rubric, profiles))
}

/// §11.5 rule 1: the panel is read back from `llm_requests.response_json`, so a replay redoes
/// the §8.4 parse as well as the decision. A session whose reply cannot be read is the one
/// that produced no usable answer, so it drops out exactly as it did during the run.
pub(super) fn reparse(
    config: &Config,
    rubric: &Rubric,
    run_id: Uuid,
    recorded: &[ReviewSession],
    replies: &[storage::RecordedReply],
    candidates: &[Candidate],
) -> Result<Vec<ReviewSession>, ConvergeError> {
    // §4.5: a reply is recorded once per reviewer, round and job (§8.3). Pre-revision
    // `Job::Round` sessions whose entire visible set was superseded have no active
    // survivors and are skipped; sessions containing unrevised survivors are retained so
    // `round_state` has fallback scores for partial revisions.
    let superseded: BTreeSet<Uuid> = candidates
        .iter()
        .filter_map(|candidate| candidate.parent_id)
        .collect();
    let mut sessions = Vec::with_capacity(recorded.len());
    for session in recorded {
        let Some(model) = config
            .models
            .iter()
            .find(|model| model.id == session.reviewer_id)
        else {
            return Err(ConvergeError::ReplayUnavailable(format!(
                "reviewer `{}` is not in the config snapshot",
                session.reviewer_id
            )));
        };
        let visible = &session.visible_candidates;
        // §4.9: a synthesis judge answers under the `review` template but on its own request,
        // so its reply is recorded under `synthesis`; a re-eval judge sees a `Revision`
        // candidate produced in `session.round` and is recorded under `reeval`.
        let synthesis = visible.iter().any(|id| {
            candidates
                .iter()
                .any(|candidate| candidate.id == *id && candidate.kind == CandidateKind::Synthesis)
        });
        let reeval = !synthesis
            && visible.iter().any(|id| {
                candidates.iter().any(|candidate| {
                    candidate.id == *id
                        && candidate.round == session.round
                        && candidate.kind == CandidateKind::Revision
                })
            });
        if !synthesis
            && !reeval
            && !visible.is_empty()
            && visible
                .iter()
                .all(|candidate| superseded.contains(candidate))
        {
            continue;
        }
        let job = if synthesis {
            Job::Judge
        } else if reeval {
            Job::Reeval
        } else {
            Job::Round
        };
        let (reply_job, reply) =
            match recorded_reply(replies, model, session.round, job, job.phase()) {
                Ok(reply) => (job, reply),
                // Backwards compatibility for runs recorded before `Job::Reeval` split.
                Err(err) if reeval => {
                    match recorded_reply(
                        replies,
                        model,
                        session.round,
                        Job::Round,
                        LlmPhase::Review,
                    ) {
                        Ok(reply) => (Job::Round, reply),
                        Err(_) => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            };
        let answer = match review::read(&reply, visible, &model.capabilities, false) {
            review::Reply::Parsed(parsed) => parsed,
            review::Reply::Repair => {
                let repair = recorded_reply(
                    replies,
                    model,
                    session.round,
                    reply_job,
                    LlmPhase::FormatRepair,
                )?;
                match review::read(&repair, visible, &model.capabilities, true) {
                    review::Reply::Parsed(parsed) => parsed,
                    _ => continue,
                }
            }
            review::Reply::Drop => continue,
        };
        let mut parsed =
            review::session(&answer, visible, run_id, session.round, &model.id, rubric);
        if synthesis {
            let synthesis_ids: BTreeSet<Uuid> = candidates
                .iter()
                .filter(|candidate| {
                    candidate.round == session.round && candidate.kind == CandidateKind::Synthesis
                })
                .map(|candidate| candidate.id)
                .collect();
            parsed
                .evaluations
                .retain(|evaluation| synthesis_ids.contains(&evaluation.candidate_id));
        } else if reeval {
            let revised_ids: BTreeSet<Uuid> = candidates
                .iter()
                .filter(|candidate| {
                    candidate.round == session.round && candidate.kind == CandidateKind::Revision
                })
                .map(|candidate| candidate.id)
                .collect();
            parsed
                .evaluations
                .retain(|evaluation| revised_ids.contains(&evaluation.candidate_id));
        }
        sessions.push(parsed);
    }
    Ok(sessions)
}

/// §11.5: one model's recorded reply for a phase, or `ReplayUnavailable` when the run did
/// not keep it — a reviewer that never answered has no session, so every session must have
/// one.
fn recorded_reply(
    replies: &[storage::RecordedReply],
    model: &converge_models::ModelConfig,
    round: u8,
    job: Job,
    phase: LlmPhase,
) -> Result<String, ConvergeError> {
    let find_for = |key: &str| {
        replies
            .iter()
            .find(|reply| {
                reply.phase == phase
                    && reply.job == job
                    && reply.round == round
                    && reply.model_id == key
            })
            .and_then(|reply| reply.response_json.as_deref())
            .and_then(|json| serde_json::from_str::<GenerationResponse>(json).ok())
            .map(|response| response.content)
    };
    find_for(&model.id)
        .or_else(|| find_for(&model.model_name))
        .ok_or_else(|| {
            ConvergeError::ReplayUnavailable(format!(
                "no recorded {job:?} {phase:?} reply for `{}` in round {round}",
                model.id
            ))
        })
}

/// §11.5 rule 5: the §7.6 fields that no longer match, by their JSON names. The serialized
/// form is compared so a new result field cannot be forgotten; `result` stands in when a
/// result does not serialize at all.
fn differences(original: &ConsensusResult, replay: &ConsensusResult) -> Vec<String> {
    let (Ok(serde_json::Value::Object(before)), Ok(serde_json::Value::Object(after))) =
        (serde_json::to_value(original), serde_json::to_value(replay))
    else {
        return vec!["result".to_string()];
    };
    before
        .into_iter()
        .filter(|(field, value)| after.get(field.as_str()) != Some(value))
        .map(|(field, _)| field)
        .collect()
}
