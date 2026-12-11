//! Phase execution helpers for `Engine`: validation, peer review, revision, and synthesis.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use converge_models::{
    Candidate, CandidateKind, CheckStatus, ConsensusMode, ConvergeError, ExecutionBudget,
    FinishReason, ModelConfig, ModelProfile, ProviderError, ReviewSession, Strategy, Task,
    TokenUsage, ValidationCheck, ValidationStatus,
};
use converge_providers::{GenerationRequest, ModelProvider};
use sqlx::SqlitePool;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::Engine;
use super::decide::{
    RoundState, active_set, review_policy, round_state, score, synthesis_pair_for,
    zero_review_active,
};
use super::stream::{EventSinks, emit_event};
use crate::budget::TokenEstimator;
use crate::request::{Policy, Record};
use crate::rubric::Rubric;
use crate::storage::{self, Job, LlmPhase};
use crate::{concurrency, data, review, reviewers, validators, visible};

/// §7.8: the most candidates validated at once. Each may be a `cargo` build (or a container),
/// so the bound follows the host's cores and stays small regardless.
const MAX_PARALLEL_VALIDATIONS: usize = 4;

fn validation_parallelism() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, MAX_PARALLEL_VALIDATIONS)
}

/// One position in a candidate's ordered check list.
enum Slot {
    Single(Arc<dyn validators::Validator>),
    /// The built-in `code-compile`, answered by the shared [`validators::compile_and_test`].
    PairedCompile,
    /// The built-in `code-test`, answered by the shared [`validators::compile_and_test`].
    PairedTest,
}

impl Slot {
    fn name(&self) -> &str {
        match self {
            Self::Single(validator) => validator.name(),
            Self::PairedCompile => validators::CodeCompile::NAME,
            Self::PairedTest => validators::CodeTest::NAME,
        }
    }
}

/// One round's review phase: what is reviewed and with which resolved parameters — the
/// review analogue of [`crate::orchestration::GenerationRound`].
pub(super) struct ReviewRound<'a> {
    pub(super) profiles: &'a BTreeMap<String, ModelProfile>,
    pub(super) run_id: Uuid,
    pub(super) round: u8,
    pub(super) task: &'a Task,
    /// Who is asked: the whole portfolio, or the reviewers a re-eval has to run again.
    pub(super) reviewers: &'a [ModelConfig],
    pub(super) candidates: &'a [Candidate],
    /// The previous round's order: the §3.4 visible-set key after round 1.
    pub(super) previous: Option<&'a [super::decide::Ruled]>,
    pub(super) rubric: &'a Rubric,
    pub(super) max_output_tokens: u32,
    /// §4.5 re-eval: only the revised candidates get a stored evaluation; the others' scores
    /// are unchanged, and their unique row already exists.
    pub(super) keep: Option<&'a BTreeSet<Uuid>>,
    /// §7.2: the run's resolved budget, so a task or CLI override reaches the reviewers.
    pub(super) budget: &'a ExecutionBudget,
    pub(super) seed: u64,
    pub(super) temperature: f32,
}

/// §8.4: how much warmer the single format repair is than the run itself. At the run's own
/// temperature a new seed mostly reproduces the same unreadable reply: on two saved malformed
/// prompts, seeds 43-52 recovered 5 of 20 at `temperature = 0.2` and 5 of 10 at 0.2 + this step.
/// One of those prompts recovered 5 of 5 and the other 1 of 5, so the step buys a real resample
/// without rescuing a model whose own JSON writing is broken.
const REPAIR_TEMPERATURE_STEP: f32 = 0.4;

/// §8.3: one review request, the unit a round runs concurrently. The prompt is fixed before
/// the task is spawned, so the request order does not depend on who answers first.
struct ReviewJob {
    run_id: Uuid,
    round: u8,
    model: ModelConfig,
    prompt: String,
    visible: Vec<Uuid>,
    max_output_tokens: u32,
    policy: Policy,
    rubric: Rubric,
    keep: Option<BTreeSet<Uuid>>,
    /// §8.3: the job whose request this is. It names the row together with the phase, so a
    /// round reviewer's `format_repair` and a synthesis judge's — which can be the same model
    /// in the same round — stay two rows instead of overwriting each other.
    job: Job,
}

impl ReviewJob {
    /// The row this job owns. A recorded answer under the same key is reused, so the key also
    /// tells whether the job still needs room in the budget (§7.2).
    fn record(&self) -> Record<'_> {
        Record {
            run_id: self.run_id,
            phase: self.job.phase(),
            job: self.job,
            round: self.round,
            model_id: &self.model.id,
        }
    }
}

/// One `review` request through its own row (§8.3). A provider failure is a dropped answer,
/// not a failed run; a storage failure still ends the run.
async fn review_reply(
    pool: &SqlitePool,
    provider: &dyn ModelProvider,
    record: &Record<'_>,
    request: GenerationRequest,
    policy: Policy,
    estimator: &dyn TokenEstimator,
) -> Result<Option<String>, ConvergeError> {
    match crate::request::generate(pool, provider, record, request, policy, estimator).await {
        Ok(response) => Ok(Some(response.content)),
        Err(ConvergeError::Provider(err)) => {
            tracing::debug!(model = %record.model_id, %err, "review request failed");
            Ok(None)
        }
        Err(ConvergeError::BudgetExhausted) => Ok(None),
        Err(err) => Err(err),
    }
}

/// One reviewer's exchange: the review, and §8.4's single repair unless the job is a judge's.
/// §11.2: a reviewer whose reply could not be read is dropped; the event names it.
async fn parse_failed(
    pool: &SqlitePool,
    sinks: &EventSinks,
    job: &ReviewJob,
) -> Result<(), ConvergeError> {
    emit_event(
        pool,
        sinks,
        job.run_id,
        Some(job.round),
        "parse_failed",
        serde_json::json!({ "model": job.model.id }),
    )
    .await
}

async fn reviewer_session(
    pool: &SqlitePool,
    sinks: &EventSinks,
    provider: &dyn ModelProvider,
    estimator: Arc<dyn TokenEstimator>,
    seed: u64,
    temperature: f32,
    job: ReviewJob,
) -> Result<Option<ReviewSession>, ConvergeError> {
    let record = job.record();
    let mut request = GenerationRequest {
        model: job.model.model_name.clone(),
        system_prompt: review::system_prompt().to_string(),
        user_prompt: job.prompt.clone(),
        temperature,
        max_output_tokens: job.max_output_tokens,
        seed: Some(seed),
        response_format: job
            .model
            .capabilities
            .structured_output
            .then(review::response_format_schema),
        endpoint_id: Some(job.model.id.clone()),
    };
    if let Err(err) =
        crate::request::apply_context_window(&mut request, job.model.context_window, &*estimator)
    {
        let ProviderError::ContextOverflow { prompt, max_output } = err else {
            return Err(ConvergeError::Provider(err));
        };
        emit_event(
            pool,
            sinks,
            job.run_id,
            Some(job.round),
            "context_overflow",
            serde_json::json!({
                "model": job.model.id,
                "phase": job.job.phase(),
                "prompt_tokens": prompt,
                "max_output_tokens": max_output,
                "context_window": job.model.context_window,
            }),
        )
        .await?;
        return Ok(None);
    }
    let Some(reply) = review_reply(
        pool,
        provider,
        &record,
        request.clone(),
        job.policy,
        &*estimator,
    )
    .await?
    else {
        return Ok(None);
    };
    let answer = match review::read(&reply, &job.visible, &job.model.capabilities, false) {
        review::Reply::Parsed(parsed) => parsed,
        review::Reply::Drop => {
            parse_failed(pool, sinks, &job).await?;
            return Ok(None);
        }
        review::Reply::Repair => {
            // §8.4: the single repair is the same `review` prompt asked once more under
            // `format_repair` (§4.9 defines no separate repair text), read strictly; a
            // second failure drops the reviewer. It is a real resample, not a resend: the
            // seed moves by one and the temperature rises by [`REPAIR_TEMPERATURE_STEP`]
            // (capped at 1.0), because a seeded provider reproduces the unreadable reply
            // byte for byte — and at the run's low temperature even a new seed usually does.
            // A synthesis judge spends it under `Job::Judge`, so its row cannot land on the
            // same round reviewer's repair row (§8.3).
            let repair = Record {
                phase: LlmPhase::FormatRepair,
                ..record
            };
            let resampled = GenerationRequest {
                seed: Some(seed.wrapping_add(1)),
                temperature: (temperature + REPAIR_TEMPERATURE_STEP).min(1.0),
                ..request
            };
            let Some(second) =
                review_reply(pool, provider, &repair, resampled, job.policy, &*estimator).await?
            else {
                return Ok(None);
            };
            match review::read(&second, &job.visible, &job.model.capabilities, true) {
                review::Reply::Parsed(parsed) => parsed,
                _ => {
                    parse_failed(pool, sinks, &job).await?;
                    return Ok(None);
                }
            }
        }
    };
    let mut session = review::session(
        &answer,
        &job.visible,
        job.run_id,
        job.round,
        &job.model.id,
        &job.rubric,
    );
    if let Some(keep) = &job.keep {
        session
            .evaluations
            .retain(|evaluation| keep.contains(&evaluation.candidate_id));
        if session.evaluations.is_empty() {
            return Ok(None);
        }
    }
    Ok(Some(session))
}

/// §4.5: one revision pass — the round it belongs to and the rows it reads.
pub(super) struct RevisionRound<'a> {
    pub(super) run_id: Uuid,
    pub(super) round: u8,
    pub(super) task: &'a Task,
    pub(super) active: &'a [Candidate],
    pub(super) sessions: &'a [ReviewSession],
    pub(super) models: &'a [ModelConfig],
    pub(super) state: &'a RoundState,
    pub(super) budget: &'a ExecutionBudget,
    pub(super) seed: u64,
    pub(super) temperature: f32,
    pub(super) replace: bool,
}

/// §4.7.1: the one synthesis attempt — the round it closes and the portfolio it reads.
pub(super) struct SynthesisRound<'a> {
    pub(super) run_id: Uuid,
    pub(super) round: u8,
    pub(super) task: &'a Task,
    pub(super) models: &'a [ModelConfig],
    pub(super) profiles: &'a BTreeMap<String, ModelProfile>,
    pub(super) budget: &'a ExecutionBudget,
    pub(super) deadline: Instant,
    pub(super) seed: u64,
    pub(super) temperature: f32,
}

impl Engine {
    /// §4.6/§7.8: runs every enabled validator (custom registered overrides or built-in
    /// `code-compile` / `code-test`) over each candidate and stores `ValidationStatus`.
    ///
    /// Candidates are validated concurrently, at most [`MAX_PARALLEL_VALIDATIONS`] at a time
    /// (each one may be a compiler run). Within a candidate the checks keep the configured
    /// order. When both built-ins are active, [`validators::compile_and_test`] serves them
    /// from one build where it can.
    pub(super) async fn validate(&self, task: &Task, candidates: &mut [Candidate]) {
        if candidates.is_empty() {
            return;
        }
        let configured = !self.config.validators.enabled.is_empty();
        let (sandbox, timeout) = (
            self.config.validators.sandbox,
            Duration::from_secs(self.config.validators.timeout_seconds),
        );
        let registered = self.validators_snapshot();
        let compile = validators::CodeCompile { sandbox, timeout };
        let test = validators::CodeTest { sandbox, timeout };
        let builtin = |name: &str| {
            !registered.contains_key(name)
                && self.config.validators.enabled.iter().any(|on| on == name)
        };
        // §7.8: both built-ins (not overridden by a registration) share one build.
        let paired = builtin(validators::CodeCompile::NAME) && builtin(validators::CodeTest::NAME);

        let mut plan: Vec<Slot> = Vec::new();
        for name in &self.config.validators.enabled {
            if let Some(custom) = registered.get(name) {
                plan.push(Slot::Single(Arc::clone(custom)));
                continue;
            }
            match name.as_str() {
                validators::CodeCompile::NAME if paired => plan.push(Slot::PairedCompile),
                validators::CodeTest::NAME if paired => plan.push(Slot::PairedTest),
                validators::CodeCompile::NAME => plan.push(Slot::Single(Arc::new(compile))),
                validators::CodeTest::NAME => plan.push(Slot::Single(Arc::new(test))),
                validators::CommandValidator::NAME => {
                    plan.push(Slot::Single(Arc::new(
                        validators::CommandValidator::new(
                            self.config.validators.command.clone(),
                            timeout,
                        )
                        .with_sandbox(sandbox)
                        .with_image(self.config.validators.command_image.clone()),
                    )));
                }
                validators::JsonSchemaValidator::NAME => {
                    plan.push(Slot::Single(Arc::new(
                        validators::JsonSchemaValidator::new(),
                    )));
                }
                _ => {
                    tracing::warn!(validator = %name, "enabled validator is not registered; skipping");
                }
            }
        }
        let plan = Arc::new(plan);
        let task = Arc::new(task.clone());
        let limit = Arc::new(tokio::sync::Semaphore::new(validation_parallelism()));

        let mut jobs = JoinSet::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let (plan, task, limit) = (Arc::clone(&plan), Arc::clone(&task), Arc::clone(&limit));
            let candidate = candidate.clone();
            jobs.spawn(async move {
                let _permit = limit.acquire_owned().await.ok();
                let mut pair: Option<(ValidationCheck, ValidationCheck)> = None;
                let mut checks = Vec::with_capacity(plan.len());
                for slot in plan.iter() {
                    let check = match slot {
                        Slot::Single(validator) => validator.validate(&candidate, &task).await,
                        Slot::PairedCompile | Slot::PairedTest => {
                            let (compiled, tested) = match &pair {
                                Some(existing) => existing,
                                None => {
                                    let computed = validators::compile_and_test(
                                        compile, test, &candidate, &task,
                                    )
                                    .await;
                                    pair.insert(computed)
                                }
                            };
                            if matches!(slot, Slot::PairedCompile) {
                                compiled.clone()
                            } else {
                                tested.clone()
                            }
                        }
                    };
                    checks.push(check);
                }
                (index, checks)
            });
        }

        while let Some(joined) = jobs.join_next().await {
            let (index, checks) = match joined {
                Ok(done) => done,
                Err(err) => {
                    // A panicking custom validator does not end the run; its candidate is
                    // given an `Error` per validator below.
                    tracing::warn!(%err, "validation task failed");
                    continue;
                }
            };
            let assessment = validators::assess(&checks, configured);
            candidates[index].validation = Some(ValidationStatus {
                status: assessment.state,
                checks,
            });
        }
        // A candidate whose task panicked still gets a recorded (errored) verdict.
        for candidate in candidates.iter_mut().filter(|c| c.validation.is_none()) {
            let checks: Vec<ValidationCheck> = plan
                .iter()
                .map(|slot| ValidationCheck {
                    name: slot.name().to_string(),
                    status: CheckStatus::Error,
                    details: "validator task failed".to_string(),
                })
                .collect();
            let assessment = validators::assess(&checks, configured);
            candidate.validation = Some(ValidationStatus {
                status: assessment.state,
                checks,
            });
        }
    }

    /// §3.4/§4.2: one `review` request per asked reviewer over its own visible set, and the
    /// persisted sessions. A reviewer that answers nothing or cannot be read is dropped, so
    /// the panel a candidate keeps is exactly the reviewers that scored it. `keep` is the
    /// §4.5 re-eval: only the revised candidates' scores are stored, because the unchanged
    /// ones already have their single row for this round.
    pub(super) async fn review(
        &self,
        round: &ReviewRound<'_>,
    ) -> Result<Vec<ReviewSession>, ConvergeError> {
        let policy = review_policy(round.budget, self.config.network.max_retries);
        let mut jobs = Vec::new();
        for model in round.reviewers {
            if let Some(job) = self.review_job(model, round, round.candidates, None, policy)? {
                jobs.push(job);
            }
        }
        let attempted: Vec<(String, Vec<Uuid>)> = jobs
            .iter()
            .map(|job| (job.model.id.clone(), job.visible.clone()))
            .collect();
        let mut sessions = self
            .phase_sessions(jobs, round.budget, round.seed, round.temperature)
            .await?;
        // §4.5: a re-eval runs only the revised candidates, so the round's own pass already
        // looked for injections and filled its panels — neither is repeated here.
        if round.keep.is_none() {
            self.note_injection(round).await?;
            sessions.extend(
                self.replace_reviewers(round, &attempted, &sessions, policy)
                    .await?,
            );
        }
        storage::save_review_sessions(&self.pool, &sessions).await?;
        Ok(sessions)
    }

    /// §8.3: one review request, prepared before any task is spawned. §3.4: the view leaves
    /// the reviewer's own candidate out; after round 1 the previous round's `consensus_score`
    /// orders it, and `1.0` is the cold prior. `None` when nothing is left to review.
    fn review_job(
        &self,
        model: &ModelConfig,
        round: &ReviewRound<'_>,
        candidates: &[Candidate],
        ensure: Option<Uuid>,
        policy: Policy,
    ) -> Result<Option<ReviewJob>, ConvergeError> {
        let mut view = visible::ReviewerView {
            run_id: round.run_id,
            round: round.round,
            seed: round.seed,
            reviewer_id: &model.id,
        }
        .visible_set(candidates, |candidate| score(round.previous, candidate));
        // §3.5 renewal: the replacement has to see the candidate whose panel failed, even
        // when this pass's rotation would have left it out of the view.
        if let Some(id) = ensure {
            if !view.iter().any(|candidate| candidate.id == id) {
                if let Some(candidate) = candidates.iter().find(|candidate| candidate.id == id) {
                    view.push(candidate);
                }
            }
        }
        let (prompt, eliminated) = review::user_prompt(round.task, &view)?;
        let visible: Vec<Uuid> = view
            .iter()
            .map(|candidate| candidate.id)
            .filter(|id| !eliminated.contains(id))
            .collect();
        if visible.is_empty() {
            return Ok(None);
        }
        Ok(Some(ReviewJob {
            run_id: round.run_id,
            round: round.round,
            model: model.clone(),
            prompt,
            visible,
            max_output_tokens: round.max_output_tokens,
            policy,
            rubric: *round.rubric,
            keep: round.keep.cloned(),
            job: if round.keep.is_some() {
                Job::Reeval
            } else {
                Job::Round
            },
        }))
    }

    /// §4.9 rule 2 / §11.2: a forged delimiter in the task text or in a candidate is an
    /// injection attempt that `escape` already neutralized; the run records that it happened
    /// once per round, so the log carries the attempt without one row per candidate.
    async fn note_injection(&self, round: &ReviewRound<'_>) -> Result<(), ConvergeError> {
        let task = data::forged(&round.task.prompt);
        let candidates = round
            .candidates
            .iter()
            .filter(|candidate| data::forged(&candidate.content))
            .count();
        if task || candidates > 0 {
            self.event(
                round.run_id,
                Some(round.round),
                "injection_detected",
                serde_json::json!({ "task": task, "candidates": candidates }),
            )
            .await?;
        }
        Ok(())
    }

    /// §3.5: a candidate whose reviewers all failed is renewed by the highest-`U` model that
    /// has not been on it — not by a new panel. `renew` skips the owner and everyone already
    /// assigned, so the replacement sees that candidate alone and the round's other panels
    /// keep their own reviewers. When nothing is left, `reviewer_pool_exhausted` records that
    /// the need arose and could not be met.
    async fn replace_reviewers(
        &self,
        round: &ReviewRound<'_>,
        attempted: &[(String, Vec<Uuid>)],
        sessions: &[ReviewSession],
        policy: Policy,
    ) -> Result<Vec<ReviewSession>, ConvergeError> {
        // §3.4 rule 1: the pool is the enabled portfolio, not the round's reviewers — the
        // point of renewal is the model the round did not start with (§3.3 growth adds it
        // later). Rule 4: the renewal order is `U` descending, and §3.2's cold prior is the
        // panel's starting utility; the profile weights belong to the samplers.
        let enabled: Vec<&ModelConfig> = self.config.enabled_models().collect();
        let pool = reviewers::Pool::new(
            enabled
                .iter()
                .map(|model| reviewers::Reviewer {
                    id: model.id.clone(),
                    family: model.family.clone(),
                    utility: Self::reviewer_utility(round.profiles, &model.id),
                })
                .collect(),
        );
        let mut jobs = Vec::new();
        let mut queued: BTreeSet<String> = BTreeSet::new();
        for candidate in round.candidates {
            let assigned: Vec<String> = attempted
                .iter()
                .filter(|(_, visible)| visible.contains(&candidate.id))
                .map(|(model, _)| model.clone())
                .collect();
            let answered = sessions.iter().any(|session| {
                session
                    .evaluations
                    .iter()
                    .any(|evaluation| evaluation.candidate_id == candidate.id)
            });
            if answered {
                continue;
            }
            let mut blocked = assigned.clone();
            for model_id in &queued {
                if !blocked.contains(model_id) {
                    blocked.push(model_id.clone());
                }
            }
            let Ok(next) = pool.renew(&candidate.model_id, &blocked) else {
                self.event(
                    round.run_id,
                    Some(round.round),
                    "reviewer_pool_exhausted",
                    serde_json::json!({ "candidate_id": candidate.id }),
                )
                .await?;
                continue;
            };
            let Some(model) = enabled.iter().copied().find(|model| model.id == next) else {
                continue;
            };
            queued.insert(next.to_string());
            self.event(
                round.run_id,
                Some(round.round),
                "reviewer_replaced",
                serde_json::json!({
                    "candidate_id": candidate.id,
                    "from": assigned,
                    "to": next,
                }),
            )
            .await?;
            if let Some(job) =
                self.review_job(model, round, round.candidates, Some(candidate.id), policy)?
            {
                jobs.push(job);
            }
        }
        self.phase_sessions(jobs, round.budget, round.seed, round.temperature)
            .await
    }

    /// §3.6: one phase's sessions — the jobs in flight together, under the endpoint's
    /// semaphore — and their answers kept in job order, so a round's rows do not depend on
    /// who answered first.
    async fn phase_sessions(
        &self,
        jobs: Vec<ReviewJob>,
        budget: &ExecutionBudget,
        seed: u64,
        temperature: f32,
    ) -> Result<Vec<ReviewSession>, ConvergeError> {
        let limiter = Arc::new(concurrency::Limiter::new(
            &self.config.models,
            budget.max_parallel_requests,
        ));
        let estimator = self.token_estimator();
        // §7.2: the phase opens its requests together, so it reads the ledger once and stops
        // opening when it has no room; a row an earlier attempt recorded is reused for free.
        let Some(run_id) = jobs.first().map(|job| job.run_id) else {
            return Ok(Vec::new());
        };
        let spent = self.ledger(run_id, budget).await?;
        let mut room = budget.max_requests.saturating_sub(spent.requests());
        let mut tasks = JoinSet::new();
        for (position, mut job) in jobs.into_iter().enumerate() {
            job.policy.cache_only |= spent.exhausted();
            // §7.2: a recorded row answers without a request, so it uses no room; a job
            // without one needs room and is skipped when the cap leaves none.
            let recorded =
                storage::recorded_request(&self.pool, job.run_id, &job.record().idempotency_key())
                    .await?
                    .is_some();
            if !recorded {
                if room == 0 || job.policy.cache_only {
                    continue;
                }
                room -= 1;
            }
            let endpoint = job.model.endpoint.clone();
            let limiter = Arc::clone(&limiter);
            let provider = Arc::clone(&self.provider);
            let estimator = Arc::clone(&estimator);
            let pool = self.pool.clone();
            let sinks = Arc::clone(&self.event_sinks);
            tasks.spawn(async move {
                // §8.3: the endpoint's permit and the global one are held for the request.
                let _permits = match limiter.acquire(&endpoint).await {
                    Ok(permits) => permits,
                    Err(err) => return (position, Err(err)),
                };
                let session =
                    reviewer_session(&pool, &sinks, &*provider, estimator, seed, temperature, job)
                        .await;
                (position, session)
            });
        }
        let mut finished = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            // Only a panicking review task lands here.
            let (position, session) = match joined {
                Ok(done) => done,
                Err(err) => {
                    return Err(ConvergeError::Provider(ProviderError::Internal(format!(
                        "review task failed: {err}"
                    ))));
                }
            };
            finished.push((position, session?));
        }
        finished.sort_by_key(|(position, _)| *position);
        Ok(finished
            .into_iter()
            .filter_map(|(_, session)| session)
            .collect())
    }

    /// §4.5: one `revision` request per active candidate — the model revises its own answer
    /// from the anonymous rubric feedback only. A failed request leaves the original in place
    /// and records `revision_failed`; the candidates that do answer are stored, validated and
    /// returned for `revision::apply`.
    pub(super) async fn revise(
        &self,
        round: &RevisionRound<'_>,
    ) -> Result<Vec<Candidate>, ConvergeError> {
        let RevisionRound {
            run_id,
            round,
            task,
            active,
            sessions,
            models,
            state,
            budget,
            seed,
            temperature,
            replace,
        } = *round;
        let mut policy = Policy {
            cache_only: false,
            max_requests: budget.max_requests,
            max_total_tokens: budget.max_total_tokens,
            request_timeout: Duration::from_secs(budget.request_timeout_seconds),
            max_retries: self.config.network.max_retries,
        };
        let estimator = self.token_estimator();
        let borrowed: Vec<&ReviewSession> = sessions.iter().collect();
        let mut revisions = Vec::new();
        for candidate in active {
            let Some(model) = models.iter().find(|model| model.id == candidate.model_id) else {
                continue;
            };
            // §7.2: the request ceiling is checked on the recorded spend before each request.
            policy.cache_only = self.ledger(run_id, budget).await?.exhausted();
            let feedback = (!sessions.is_empty()).then(|| {
                let mut fb = review::Feedback::of(candidate, &borrowed);
                fb.rank_position = state
                    .ordered
                    .iter()
                    .position(|ruled| ruled.candidate.id == candidate.id)
                    .and_then(|position| u8::try_from(position).ok())
                    .unwrap_or(0);
                fb
            });
            let mut request = GenerationRequest {
                model: model.model_name.clone(),
                system_prompt: review::revision_system_prompt().to_string(),
                user_prompt: review::revision_user_prompt(
                    task,
                    &candidate.content,
                    feedback.as_ref(),
                    review::validation_feedback(candidate).as_deref(),
                ),
                temperature,
                max_output_tokens: budget.max_output_tokens,
                seed: Some(seed),
                response_format: None,
                endpoint_id: Some(model.id.clone()),
            };
            if let Err(err) = crate::request::apply_context_window(
                &mut request,
                model.context_window,
                &*estimator,
            ) {
                let ProviderError::ContextOverflow { prompt, max_output } = err else {
                    return Err(ConvergeError::Provider(err));
                };
                self.event(
                    run_id,
                    Some(round),
                    "context_overflow",
                    serde_json::json!({
                        "model": model.id,
                        "phase": "revision",
                        "prompt_tokens": prompt,
                        "max_output_tokens": max_output,
                        "context_window": model.context_window,
                    }),
                )
                .await?;
                self.event(
                    run_id,
                    Some(round),
                    "revision_failed",
                    serde_json::json!({ "model_id": model.id }),
                )
                .await?;
                continue;
            }
            let record = Record {
                run_id,
                phase: LlmPhase::Revision,
                job: Job::Round,
                round,
                model_id: &model.id,
            };
            match crate::request::generate(
                &self.pool,
                &*self.provider,
                &record,
                request,
                policy,
                &*estimator,
            )
            .await
            {
                Ok(response) => revisions.push(Candidate {
                    id: crate::orchestration::candidate_id(
                        run_id,
                        round,
                        &format!("revision:{}", model.id),
                    ),
                    run_id,
                    round,
                    model_id: model.id.clone(),
                    parent_id: Some(candidate.id),
                    kind: CandidateKind::Revision,
                    content: response.content,
                    truncated: response.finish_reason == FinishReason::Length,
                    finish_reason: response.finish_reason,
                    validation: None,
                    token_usage: TokenUsage {
                        input_tokens: response.input_tokens,
                        output_tokens: response.output_tokens,
                    },
                    latency_ms: response.latency_ms,
                    created_at: Utc::now(),
                }),
                Err(ConvergeError::Provider(err)) => {
                    tracing::debug!(model = %model.id, %err, "revision request failed");
                    self.event(
                        run_id,
                        Some(round),
                        "revision_failed",
                        serde_json::json!({ "model_id": model.id }),
                    )
                    .await?;
                }
                Err(ConvergeError::BudgetExhausted) => {}
                Err(err) => return Err(err),
            }
        }
        self.validate(task, &mut revisions).await;
        if replace && !revisions.is_empty() {
            storage::replace_round_candidates(&self.pool, run_id, round, &revisions).await?;
        } else {
            storage::save_candidates(&self.pool, &revisions).await?;
        }
        Ok(revisions)
    }

    /// §4.7.1: the one synthesis attempt, after the stopping decision. `Hybrid` only — a
    /// `RankOnly` run spends no request on it. The synthesizer writes `S` from the best two
    /// candidates, and the panel's review answers are the pairwise votes `Tally` reads.
    pub(super) async fn synthesize(
        &self,
        round: &SynthesisRound<'_>,
        candidates: &mut Vec<Candidate>,
        sessions: &mut Vec<ReviewSession>,
    ) -> Result<(), ConvergeError> {
        let SynthesisRound {
            run_id,
            round,
            task,
            models,
            profiles,
            budget,
            deadline,
            seed,
            temperature,
        } = *round;
        if task.strategy == Strategy::SingleBest || task.consensus_mode != ConsensusMode::Hybrid {
            return Ok(());
        }
        let active = active_set(candidates, round);
        if active.len() < 2 || zero_review_active(&self.config, task, &active) {
            return Ok(());
        }
        let state = round_state(
            &self.config,
            task,
            models,
            &active,
            sessions,
            round,
            profiles,
        );
        let Some((first, second)) = synthesis_pair_for(&state, &self.config.consensus) else {
            return Ok(());
        };
        let pool = reviewers::Pool::new(
            models
                .iter()
                .map(|model| reviewers::Reviewer {
                    id: model.id.clone(),
                    family: model.family.clone(),
                    utility: Self::model_utility(profiles, &model.id),
                })
                .collect(),
        );
        let producers: Vec<&str> = active
            .iter()
            .map(|candidate| candidate.model_id.as_str())
            .collect();
        let Some(panel) = pool.synthesis(
            &producers,
            (first.candidate.id, &first.candidate.model_id),
            (second.candidate.id, &second.candidate.model_id),
            active.len(),
        ) else {
            return Ok(());
        };
        let Some(synthesizer) = models.iter().find(|model| model.id == panel.synthesizer) else {
            return Ok(());
        };
        self.stop_if_done(run_id, round, deadline).await?;
        let cost = 1 + u32::try_from(panel.reviewers.len()).unwrap_or(u32::MAX);
        // §7.2: synthesis spends from the same ceiling the run's own requests do.
        let ledger = self.ledger(run_id, budget).await?;
        let cache_only =
            ledger.exhausted() || ledger.requests().saturating_add(cost) > budget.max_requests;
        let policy = Policy {
            cache_only,
            max_requests: budget.max_requests,
            max_total_tokens: budget.max_total_tokens,
            request_timeout: Duration::from_secs(budget.request_timeout_seconds),
            max_retries: self.config.network.max_retries,
        };
        let estimator = self.token_estimator();
        let mut request = GenerationRequest {
            model: synthesizer.model_name.clone(),
            system_prompt: review::synthesis_system_prompt().to_string(),
            user_prompt: review::synthesis_user_prompt(
                task,
                &first.candidate.content,
                &second.candidate.content,
            ),
            temperature,
            max_output_tokens: budget.max_output_tokens,
            seed: Some(seed),
            response_format: None,
            endpoint_id: Some(synthesizer.id.clone()),
        };
        if let Err(err) = crate::request::apply_context_window(
            &mut request,
            synthesizer.context_window,
            &*estimator,
        ) {
            let ProviderError::ContextOverflow { prompt, max_output } = err else {
                return Err(ConvergeError::Provider(err));
            };
            self.event(
                run_id,
                Some(round),
                "context_overflow",
                serde_json::json!({
                    "model": synthesizer.id,
                    "phase": "synthesis",
                    "prompt_tokens": prompt,
                    "max_output_tokens": max_output,
                    "context_window": synthesizer.context_window,
                }),
            )
            .await?;
            return Ok(());
        }
        let record = Record {
            run_id,
            phase: LlmPhase::Synthesis,
            job: Job::Round,
            round,
            model_id: &synthesizer.id,
        };
        if cache_only
            && storage::recorded_request(&self.pool, run_id, &record.idempotency_key())
                .await?
                .is_none()
        {
            return Ok(());
        }
        self.event(
            run_id,
            Some(round),
            "synthesis_attempted",
            serde_json::json!({
                "synthesizer": synthesizer.id,
                "judges": panel.reviewers.len(),
            }),
        )
        .await?;
        let response = match crate::request::generate(
            &self.pool,
            &*self.provider,
            &record,
            request,
            policy,
            &*estimator,
        )
        .await
        {
            Ok(response) => response,
            Err(ConvergeError::Provider(err)) => {
                tracing::debug!(model = %synthesizer.id, %err, "synthesis request failed");
                return Ok(());
            }
            Err(ConvergeError::BudgetExhausted) => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut synthesis = Candidate {
            id: crate::orchestration::candidate_id(
                run_id,
                round,
                &format!("synthesis:{}", synthesizer.id),
            ),
            run_id,
            round,
            model_id: synthesizer.id.clone(),
            parent_id: None,
            kind: CandidateKind::Synthesis,
            content: response.content,
            truncated: response.finish_reason == FinishReason::Length,
            finish_reason: response.finish_reason,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: response.input_tokens,
                output_tokens: response.output_tokens,
            },
            latency_ms: response.latency_ms,
            created_at: Utc::now(),
        };
        self.validate(task, std::slice::from_mut(&mut synthesis))
            .await;
        self.stop_if_done(run_id, round, deadline).await?;
        storage::save_candidates(&self.pool, std::slice::from_ref(&synthesis)).await?;
        storage::save_validations(&self.pool, std::slice::from_ref(&synthesis)).await?;

        let rubric = Rubric::resolve(task.task_type, &self.config.consensus)?;
        // §4.7.1/§11.1: each judge votes with its ranking, and only `S` is new enough to
        // have a score row of its own.
        let keep = Some(BTreeSet::from([synthesis.id]));
        let mut jobs = Vec::new();
        for seat in &panel.reviewers {
            let Some(reviewer) = models.iter().find(|model| model.id == seat.id) else {
                continue;
            };
            let mut view: Vec<&Candidate> = vec![&synthesis];
            for id in &seat.sees {
                if let Some(candidate) = active.iter().find(|candidate| candidate.id == *id) {
                    view.push(candidate);
                }
            }
            let (prompt, eliminated) = review::user_prompt(task, &view)?;
            let visible: Vec<Uuid> = view
                .iter()
                .map(|candidate| candidate.id)
                .filter(|id| !eliminated.contains(id))
                .collect();
            jobs.push(ReviewJob {
                run_id,
                round,
                model: reviewer.clone(),
                prompt,
                visible,
                max_output_tokens: budget.max_output_tokens,
                policy,
                rubric,
                keep: keep.clone(),
                job: Job::Judge,
            });
        }
        let judged = self.phase_sessions(jobs, budget, seed, temperature).await?;
        storage::save_review_sessions(&self.pool, &judged).await?;
        sessions.extend(judged);
        candidates.push(synthesis);
        Ok(())
    }
}
