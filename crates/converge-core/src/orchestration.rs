//! Generation phase of a round: parallel requests, the quorum, quorum cancellation
//! and candidate recording (DESIGN §3.4, §3.5, §8.3; §14.1 tests 2, 3, 4, 5, 9, 11
//! and 31), plus the checkpoint a resumed run continues from (§7.7, §9; test 22).
//!
//! `runs.current_round` names the round to run next: a completed round moves it on, so
//! a resumed run neither repeats a finished round nor loses the answers already
//! recorded.
//!
//! Every selected model answers concurrently; a request carries
//! `ModelConfig.model_name`, never the portfolio `id` (§8.1). A request is bounded
//! by `request_timeout`; retries stay in the provider, which owns the §8.3 backoff
//! and the attempt accounting. Once the quorum is met the requests still running are
//! aborted (`quorum_cancelled`, §11.2). Candidates are recorded only then — below the
//! quorum the round writes nothing and the run stops with `InsufficientCandidates`
//! (§3.5).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use converge_models::{
    Candidate, CandidateKind, ConvergeError, FinishReason, ModelConfig, ProviderError, RunState,
    RunStatus, Task, TokenUsage,
};
use converge_providers::{GenerationRequest, GenerationResponse, ModelProvider};
use sqlx::SqlitePool;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::budget::{ConservativeByteEstimator, TokenEstimator};
use crate::concurrency;
use crate::data;
use crate::request;
use crate::storage::{self, LlmPhase};
use crate::templates;
use crate::text;

/// §7.7: a candidate's id follows from the run, the round and the slot it fills, so a
/// resumed round that regenerates a candidate keeps the id a recorded review reply names.
pub(crate) fn candidate_id(run_id: Uuid, round: u8, slot: &str) -> Uuid {
    Uuid::new_v5(&run_id, format!("candidate:{round}:{slot}").as_bytes())
}

/// One round of the generation phase (§3.4): which models answer, and the policy.
#[derive(Debug)]
pub struct GenerationRound<'a> {
    pub run_id: Uuid,
    pub round: u8,
    pub task: &'a Task,
    pub models: &'a [ModelConfig],
    pub temperature: f32,
    pub max_output_tokens: u32,
    pub seed: u64,
    /// `min_successful_generations` (§3.5): below it the run cannot continue.
    pub min_successful_generations: usize,
    /// `max_parallel_requests` (§8.3): the global ceiling on top of each endpoint's own.
    pub max_parallel_requests: usize,
    /// `max_requests` (§7.2): the round stops opening requests when the run has no room left.
    pub max_requests: u32,
    /// `request_timeout_seconds` (§8.3): the budget for one attempt.
    pub request_timeout: Duration,
    /// `[network].max_retries` (§8.3): attempts after the first.
    pub max_retries: u32,
}

/// What a round produced, including the requests the quorum made unnecessary.
#[derive(Debug, PartialEq)]
pub struct GeneratedRound {
    pub candidates: Vec<Candidate>,
    /// `ModelConfig.id`s aborted because the quorum was already met
    /// (`quorum_cancelled`).
    pub cancelled: Vec<String>,
}

pub(crate) struct GenerationOptions<'a> {
    pub estimator: &'a dyn TokenEstimator,
    pub usage_estimator: Arc<dyn TokenEstimator>,
    pub sink: Option<&'a tokio::sync::mpsc::UnboundedSender<crate::api::ProgressEvent>>,
    pub replace: bool,
    pub max_total_tokens: u64,
    pub wait_for_all: bool,
}

impl GenerationRound<'_> {
    /// Generates every model's answer concurrently under [`ConservativeByteEstimator`], then
    /// records the candidates with `storage::save_candidates` (the checkpoint stays with `drive`).
    pub async fn generate(
        &self,
        pool: &SqlitePool,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<GeneratedRound, ConvergeError> {
        self.generate_with_estimator(pool, provider, &ConservativeByteEstimator)
            .await
    }

    /// Generates every model's answer concurrently using `estimator` for the §3.6
    /// pre-request `context_window` check, then records candidates with
    /// `storage::save_candidates`.
    pub async fn generate_with_estimator(
        &self,
        pool: &SqlitePool,
        provider: Arc<dyn ModelProvider>,
        estimator: &dyn TokenEstimator,
    ) -> Result<GeneratedRound, ConvergeError> {
        self.generate_with_sink(
            pool,
            provider,
            GenerationOptions {
                estimator,
                usage_estimator: Arc::new(ConservativeByteEstimator),
                sink: None,
                replace: false,
                max_total_tokens: u64::MAX,
                wait_for_all: false,
            },
        )
        .await
    }

    pub(crate) async fn generate_with_sink(
        &self,
        pool: &SqlitePool,
        provider: Arc<dyn ModelProvider>,
        options: GenerationOptions<'_>,
    ) -> Result<GeneratedRound, ConvergeError> {
        let GenerationOptions {
            estimator,
            usage_estimator,
            sink,
            replace,
            max_total_tokens,
            wait_for_all,
        } = options;
        // §7.7: a round below the checkpoint already ran, and generating it again
        // would duplicate candidates and spend requests on a repeated round.
        let Some(run) = storage::load_run(pool, self.run_id).await? else {
            return Err(ConvergeError::Storage(format!(
                "run {} not found",
                self.run_id
            )));
        };
        let checkpoint = run.current_round;
        if self.round < checkpoint {
            return Err(ConvergeError::Storage(format!(
                "round {} precedes the checkpoint ({checkpoint})",
                self.round
            )));
        }

        // Every model answers the same template; the wire model name and the §4.9 nonce
        // differ, since the nonce is fresh for every request.
        let system_prompt = templates::GENERATION_SYSTEM.to_string();
        let policy = request::Policy {
            cache_only: false,
            max_requests: self.max_requests,
            max_total_tokens,
            request_timeout: self.request_timeout,
            max_retries: self.max_retries,
        };
        // §8.3: one semaphore per endpoint, the global cap over them.
        let limiter = Arc::new(concurrency::Limiter::new(
            self.models,
            self.max_parallel_requests,
        ));
        let mut tasks = JoinSet::new();
        let mut outstanding: BTreeSet<String> = BTreeSet::new();
        let mut overflow_count: usize = 0;
        let mut last_overflow: Option<(u64, u64)> = None;
        // §7.2: the round opens its requests one by one, so it reads the ledger once and
        // stops opening when it has no room left; a row an earlier attempt left is already
        // in `spent` and does not use room again.
        let spent = storage::spent_with_estimator(pool, self.run_id, &*usage_estimator).await?;
        let cache_only = spent.tokens >= max_total_tokens;
        let mut room = self.max_requests.saturating_sub(spent.requests);
        let mut budget_blocked = false;
        for model in self.models {
            let record = request::Record {
                run_id: self.run_id,
                phase: LlmPhase::Generation,
                job: storage::Job::Round,
                round: self.round,
                model_id: &model.id,
            };
            // §7.2: no room left stops a new request, but a row an earlier attempt recorded
            // is answered from that row for free (§7.7).
            if (cache_only || room == 0)
                && !storage::recorded_request(pool, self.run_id, &record.idempotency_key())
                    .await?
                    .is_some_and(|row| {
                        matches!(
                            row.status,
                            storage::RequestStatus::Success | storage::RequestStatus::Cancelled
                        )
                    })
            {
                tracing::debug!(model = %model.id, "max_requests leaves no room for this request");
                budget_blocked = true;
                continue;
            }
            let mut request = GenerationRequest {
                model: model.model_name.clone(),
                system_prompt: system_prompt.clone(),
                user_prompt: self.user_prompt()?,
                temperature: self.temperature,
                max_output_tokens: self.max_output_tokens,
                seed: Some(self.seed),
                response_format: None,
                endpoint_id: Some(model.id.clone()),
            };
            // §3.6 pre-check: shrink `max_output_tokens` to fit, or skip before writing a
            // request row / contacting the provider when < 256 tokens remain.
            if let Err(err) =
                request::apply_context_window(&mut request, model.context_window, estimator)
            {
                let ProviderError::ContextOverflow { prompt, max_output } = err else {
                    return Err(ConvergeError::Provider(err));
                };
                overflow_count += 1;
                last_overflow = Some((prompt, max_output));
                let overflow_payload = serde_json::json!({
                    "model": model.id,
                    "phase": "generation",
                    "prompt_tokens": prompt,
                    "max_output_tokens": max_output,
                    "context_window": model.context_window,
                });
                emit_round_event(
                    pool,
                    sink,
                    self.run_id,
                    self.round,
                    "context_overflow",
                    overflow_payload,
                )
                .await?;
                let failed_payload =
                    serde_json::json!({ "model": model.id, "error": err.to_string() });
                emit_round_event(
                    pool,
                    sink,
                    self.run_id,
                    self.round,
                    "generation_failed",
                    failed_payload,
                )
                .await?;
                continue;
            }
            let model_id = model.id.clone();
            outstanding.insert(model_id.clone());
            // §8.3: the request's row exists before it starts, so the round can mark
            // an aborted request `cancelled` without depending on the scheduler.
            let fresh = request::prepare(pool, &record, &request).await?;
            if fresh {
                room -= 1;
            }
            let endpoint = model.endpoint.clone();
            let limiter = Arc::clone(&limiter);
            let provider = Arc::clone(&provider);
            let usage_estimator = Arc::clone(&usage_estimator);
            let pool = pool.clone();
            let (run_id, round) = (self.run_id, self.round);
            tasks.spawn(async move {
                // §8.3: the permits are held until this request ends, so a round never has
                // more of them in flight than the endpoint or the global cap allows.
                let _permits = match limiter.acquire(&endpoint).await {
                    Ok(permits) => permits,
                    Err(err) => return (model_id, Err(err)),
                };
                let record = request::Record {
                    run_id,
                    phase: LlmPhase::Generation,
                    job: storage::Job::Round,
                    round,
                    model_id: &model_id,
                };
                let response = request::generate(
                    &pool,
                    &*provider,
                    &record,
                    request,
                    policy,
                    &*usage_estimator,
                )
                .await;
                (model_id, response)
            });
        }

        let mut candidates = Vec::new();
        let mut cancelled = Vec::new();
        while let Some(finished) = tasks.join_next().await {
            // Only a panicking provider task lands here; cancelled tasks are drained
            // below, once the round has its quorum.
            let (model_id, response) = match finished {
                Ok(completed) => completed,
                Err(err) => {
                    return Err(ConvergeError::Provider(ProviderError::Internal(format!(
                        "generation task failed: {err}"
                    ))));
                }
            };
            outstanding.remove(&model_id);
            match response {
                Ok(response) => candidates.push(self.candidate(&model_id, response)),
                // §3.5: a failed request only lowers the number of answers.
                Err(ConvergeError::Provider(err)) => {
                    tracing::debug!(%model_id, %err, "generation request failed");
                    let payload =
                        serde_json::json!({ "model": model_id, "error": err.to_string() });
                    emit_round_event(
                        pool,
                        sink,
                        self.run_id,
                        self.round,
                        "generation_failed",
                        payload,
                    )
                    .await?;
                }
                Err(ConvergeError::BudgetExhausted) => budget_blocked = true,
                // A record that cannot be written ends the round: the run must not
                // continue with a history it cannot reproduce (§11.3).
                Err(err) => return Err(err),
            }
            if !wait_for_all && candidates.len() >= self.min_successful_generations {
                // §3.5/§11.2: the requests still running are cancelled. A request
                // that answered before the abort was discarded, not cancelled.
                tasks.abort_all();
                while let Some(finished) = tasks.join_next().await {
                    if let Ok((model_id, _)) = finished {
                        outstanding.remove(&model_id);
                    }
                }
                cancelled = outstanding.into_iter().collect();
                if !cancelled.is_empty() {
                    self.cancel_requests(pool, &cancelled).await?;
                }
                break;
            }
        }
        // Completion order is not deterministic; the recorded order has to be, so
        // later rank tie-breaks (§4.2.7) do not depend on the scheduler.
        candidates.sort_by(|left, right| left.model_id.cmp(&right.model_id));

        if candidates.len() < self.min_successful_generations {
            if cache_only || budget_blocked {
                return Err(ConvergeError::BudgetExhausted);
            }
            if candidates.is_empty() && overflow_count > 0 && overflow_count == self.models.len() {
                if let Some((prompt, max_output)) = last_overflow {
                    storage::fail_run(pool, self.run_id).await?;
                    return Err(ConvergeError::Provider(ProviderError::ContextOverflow {
                        prompt,
                        max_output,
                    }));
                }
            }
            // §12.1: no answer at all plus a sick endpoint is a provider failure
            // (`run_failed`), not a phase decision (`InsufficientCandidates`).
            if candidates.is_empty() {
                if let Some(error) = provider_failure(&*provider).await {
                    storage::fail_run(pool, self.run_id).await?;
                    return Err(error);
                }
            }
            return Err(ConvergeError::InsufficientCandidates {
                need: self.min_successful_generations,
                got: candidates.len(),
            });
        }
        // §11.2: the round reached its quorum; the ids are the answers it kept.
        let reached: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.model_id.as_str())
            .collect();
        let payload = serde_json::json!({ "models": reached }).to_string();
        storage::append_event(
            pool,
            &storage::RunEvent {
                run_id: self.run_id,
                round: Some(self.round),
                kind: "quorum_reached",
                payload: &payload,
                created_at: Utc::now(),
            },
        )
        .await?;
        // §7.7: the candidates are recorded without the checkpoint; a round is finished
        // only when the decision is written, so `drive` is the checkpoint's one writer and
        // an interrupted round is resumed instead of skipped.
        if replace {
            storage::replace_round_candidates(pool, self.run_id, self.round, &candidates).await?;
        } else {
            storage::save_candidates(pool, &candidates).await?;
        }
        Ok(GeneratedRound {
            candidates,
            cancelled,
        })
    }

    /// §8.3: the requests the quorum made unnecessary are recorded as `cancelled`.
    async fn cancel_requests(
        &self,
        pool: &SqlitePool,
        cancelled: &[String],
    ) -> Result<(), ConvergeError> {
        for model_id in cancelled {
            let Some(model) = self.models.iter().find(|model| &model.id == model_id) else {
                continue;
            };
            request::cancel(
                pool,
                &request::Record {
                    run_id: self.run_id,
                    phase: LlmPhase::Generation,
                    job: storage::Job::Round,
                    round: self.round,
                    model_id: &model.id,
                },
            )
            .await?;
        }
        let payload = serde_json::json!({ "models": cancelled }).to_string();
        storage::append_event(
            pool,
            &storage::RunEvent {
                run_id: self.run_id,
                round: Some(self.round),
                kind: "quorum_cancelled",
                payload: &payload,
                created_at: Utc::now(),
            },
        )
        .await
    }

    /// The candidate a successful answer produces (§3.4, §7.4).
    fn candidate(&self, model_id: &str, response: GenerationResponse) -> Candidate {
        Candidate {
            id: candidate_id(self.run_id, self.round, &format!("initial:{model_id}")),
            run_id: self.run_id,
            round: self.round,
            model_id: model_id.to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            truncated: response.finish_reason == FinishReason::Length,
            content: response.content,
            finish_reason: response.finish_reason,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: response.input_tokens,
                output_tokens: response.output_tokens,
            },
            latency_ms: response.latency_ms,
            created_at: Utc::now(),
        }
    }

    /// The §4.9 `generation` user message for one request. The task text is a data block
    /// under a fresh nonce (§4.9 rules 2–3), so the prompt cannot forge the delimiter and
    /// the rejection of data instructions is visible to the model.
    fn user_prompt(&self) -> Result<String, ConvergeError> {
        let constraints = serde_json::to_string(&self.task.constraints)
            .map_err(|err| ConvergeError::Storage(err.to_string()))?;
        Ok(format!(
            "TASK_TYPE: {}\nCONSTRAINTS: {constraints}\nEXPECTED_OUTPUT: {}\n\n{}",
            text::name(&self.task.task_type)?,
            self.task.expected_output.as_deref().unwrap_or_default(),
            data::block(&data::nonce(), &self.task.prompt),
        ))
    }
}

/// Where a run continues from (§7.7, §9): its checkpoint, the candidates already
/// recorded and the round to generate next.
#[derive(Debug, PartialEq)]
pub struct ResumePoint {
    pub run: RunState,
    pub candidates: Vec<Candidate>,
    /// `None` when the run is complete: no round is left to run.
    pub next_round: Option<u8>,
}

/// The `runs resume` reading of a run (§7.7, §9). `runs.current_round` names the round
/// to run next, so completed rounds are not generated again (§14.1 test 22). A
/// cancelled run cannot be resumed, and a finished one has no next round.
pub async fn resume(pool: &SqlitePool, run_id: Uuid) -> Result<ResumePoint, ConvergeError> {
    let run = storage::load_run(pool, run_id)
        .await?
        .ok_or_else(|| ConvergeError::Storage(format!("run {run_id} not found")))?;
    if run.status == RunStatus::Cancelled {
        return Err(ConvergeError::Cancelled);
    }
    let next_round = (run.status != RunStatus::Completed).then_some(run.current_round);
    let candidates = storage::load_candidates(pool, run_id).await?;
    Ok(ResumePoint {
        run,
        candidates,
        next_round,
    })
}

async fn emit_round_event(
    pool: &SqlitePool,
    sink: Option<&tokio::sync::mpsc::UnboundedSender<crate::api::ProgressEvent>>,
    run_id: Uuid,
    round: u8,
    kind: &str,
    payload: serde_json::Value,
) -> Result<(), ConvergeError> {
    let timestamp = Utc::now();
    let payload_text = payload.to_string();
    storage::append_event(
        pool,
        &storage::RunEvent {
            run_id,
            round: Some(round),
            kind,
            payload: &payload_text,
            created_at: timestamp,
        },
    )
    .await?;
    if let Some(tx) = sink {
        let _ = tx.send(crate::api::ProgressEvent {
            run_id,
            round: Some(round),
            kind: kind.to_string(),
            payload,
            timestamp,
        });
    }
    Ok(())
}

/// The §12.1 reading of a round that produced no answer: an endpoint that reports
/// itself unhealthy (or does not answer the check) is down, so retrying is over and
/// the run has failed. A healthy endpoint means the models simply did not answer.
async fn provider_failure(provider: &dyn ModelProvider) -> Option<ConvergeError> {
    match provider.health_check().await {
        Ok(health) if health.healthy => None,
        Ok(health) => {
            let reason = health
                .message
                .unwrap_or_else(|| "endpoint reports itself unhealthy".to_string());
            tracing::warn!(latency_ms = health.latency_ms, %reason, "failing the run");
            Some(ConvergeError::Provider(ProviderError::Network(reason)))
        }
        Err(err) => Some(ConvergeError::Provider(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{ExitCode, ProviderHealth, ProviderType};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    /// `(upstream model name, latency, answer)`; `None` means the model fails.
    type Script = Vec<(&'static str, Duration, Option<FinishReason>)>;

    /// Answers from the script and records every call, so a test can tell a request
    /// from a repeat of it.
    struct ScriptedProvider {
        script: Script,
        /// Model → how many leading calls fail with a 5xx before the script answers.
        failures: Vec<(&'static str, usize)>,
        /// `Err` makes the health check itself fail, as an unreachable endpoint does.
        health: Result<ProviderHealth, &'static str>,
        calls: std::sync::Mutex<Vec<GenerationRequest>>,
    }

    impl ScriptedProvider {
        fn calls_for(&self, model_name: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.model == model_name)
                .count()
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for ScriptedProvider {
        async fn generate(
            &self,
            request: GenerationRequest,
        ) -> Result<GenerationResponse, ProviderError> {
            let attempt = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(request.clone());
                calls
                    .iter()
                    .filter(|sent| sent.model == request.model)
                    .count()
            };
            let (_, latency, answer) = *self
                .script
                .iter()
                .find(|(name, _, _)| *name == request.model)
                .expect("every model is scripted");
            tokio::time::sleep(latency).await;
            let failures = self
                .failures
                .iter()
                .find(|(name, _)| *name == request.model)
                .map_or(0, |(_, count)| *count);
            if attempt <= failures {
                return Err(ProviderError::Internal(format!(
                    "HTTP 503 on attempt {attempt}"
                )));
            }
            match answer {
                Some(finish_reason) => Ok(GenerationResponse {
                    content: format!("answer from {}", request.model),
                    finish_reason,
                    input_tokens: Some(10),
                    output_tokens: Some(4),
                    latency_ms: latency.as_millis() as u64,
                }),
                None => Err(ProviderError::Network("endpoint down".to_string())),
            }
        }

        async fn health_check(&self) -> Result<ProviderHealth, ProviderError> {
            self.health
                .clone()
                .map_err(|reason| ProviderError::Network(reason.to_string()))
        }
    }

    fn healthy() -> ProviderHealth {
        ProviderHealth {
            healthy: true,
            latency_ms: Some(0),
            message: None,
        }
    }

    fn provider(script: Script) -> (Arc<ScriptedProvider>, Arc<dyn ModelProvider>) {
        let provider = Arc::new(ScriptedProvider {
            script,
            failures: Vec::new(),
            health: Ok(healthy()),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        (provider, typed)
    }

    /// §14.1 test 2: three models answer concurrently and the round records them.
    #[tokio::test]
    async fn test2_three_models_generate_concurrently_and_are_recorded() {
        let latency = Duration::from_millis(120);
        let (_, typed) = provider(vec![
            ("Qwen2.5-3B", latency, Some(FinishReason::Stop)),
            ("Gemma-3-4B", latency, Some(FinishReason::Stop)),
            ("phi4-mini", latency, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        // The same three requests, one after another, as the baseline.
        let probe = |model: &ModelConfig| GenerationRequest {
            model: model.model_name.clone(),
            system_prompt: "probe".to_string(),
            user_prompt: "probe".to_string(),
            temperature: 0.2,
            max_output_tokens: 64,
            seed: Some(42),
            response_format: None,
            endpoint_id: Some(model.id.clone()),
        };
        let started = Instant::now();
        for model in &models {
            typed.generate(probe(model)).await.unwrap();
        }
        let sequential = started.elapsed();

        let started = Instant::now();
        let generated = round(run_id, &task, &models)
            .generate(&pool, Arc::clone(&typed))
            .await
            .unwrap();
        let concurrent = started.elapsed();

        assert!(
            sequential >= 3 * latency,
            "three sequential requests took {sequential:?}"
        );
        assert!(
            concurrent < sequential,
            "concurrent generation took {concurrent:?}, sequential {sequential:?}"
        );
        let candidates = generated.candidates;
        assert_eq!(candidates.len(), 3);
        let model_ids: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.model_id.as_str())
            .collect();
        assert_eq!(model_ids, ["gemma", "phi", "qwen"], "ordered by model id");
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.kind == CandidateKind::Initial
                    && candidate.round == 1
                    && !candidate.truncated)
        );
        assert!(generated.cancelled.is_empty(), "nothing to cancel at m=3");

        // The candidates are recorded, but the checkpoint stays on this round: it is not
        // finished until its review is decided, so a timeout here resumes it instead of
        // skipping it (§7.7, §11.4).
        assert_eq!(
            storage::load_candidates(&pool, run_id).await.unwrap(),
            candidates
        );
        let run = storage::load_run(&pool, run_id)
            .await
            .unwrap()
            .expect("run exists");
        assert_eq!((run.status, run.current_round), (RunStatus::Running, 1));

        close(pool, &path).await;
    }

    /// §14.1 test 3: two answers are below the quorum of three, and nothing is
    /// written for a round that cannot continue.
    #[tokio::test]
    async fn test3_two_answers_are_below_the_quorum_and_write_nothing() {
        let (_, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, None),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        let err = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::InsufficientCandidates);
        assert!(
            matches!(
                &err,
                ConvergeError::InsufficientCandidates { need: 3, got: 2 }
            ),
            "{err}"
        );
        assert!(
            storage::load_candidates(&pool, run_id)
                .await
                .unwrap()
                .is_empty()
        );
        let run = storage::load_run(&pool, run_id)
            .await
            .unwrap()
            .expect("run exists");
        assert_eq!(run.current_round, 1, "no checkpoint was written");

        close(pool, &path).await;
    }

    /// §14.1 test 4: a model that overruns its deadline leaves two answers, which is
    /// below the quorum of three. Retries belong to the provider (§8.3), so the engine
    /// does not repeat them.
    #[tokio::test]
    async fn test4_a_model_over_its_deadline_fails_the_round() {
        let (provider, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            (
                "phi4-mini",
                Duration::from_secs(5),
                Some(FinishReason::Stop),
            ),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();
        let round = GenerationRound {
            request_timeout: Duration::from_millis(50),
            max_retries: 1,
            ..round(run_id, &task, &models)
        };

        let err = round.generate(&pool, typed).await.unwrap_err();
        assert!(
            matches!(
                &err,
                ConvergeError::InsufficientCandidates { need: 3, got: 2 }
            ),
            "{err}"
        );
        assert_eq!(
            provider.calls_for("phi4-mini"),
            2,
            "the timeout is retried once (§8.3 / test 4)"
        );
        assert!(
            storage::load_candidates(&pool, run_id)
                .await
                .unwrap()
                .is_empty()
        );

        close(pool, &path).await;
    }

    /// §7.2: the round checks the ledger before it opens each request, so a round cannot
    /// charge more than `max_requests`. With room for three of four models the quorum is
    /// still met and the fourth model is not asked at all.
    #[tokio::test]
    async fn test_a_round_stops_opening_requests_at_max_requests() {
        let (provider, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
            ("Mistral-7B", Duration::ZERO, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let mut models = portfolio();
        models.push(model("mistral", "Mistral-7B", "mistral"));

        let generated = GenerationRound {
            max_requests: 3,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, Arc::clone(&typed))
        .await
        .unwrap();

        assert_eq!(generated.candidates.len(), 3, "the quorum is still met");
        assert!(
            generated.cancelled.is_empty(),
            "no request was opened and then aborted"
        );
        assert_eq!(
            provider.calls_for("Mistral-7B"),
            0,
            "no room in the budget, so the fourth request is not sent"
        );
        assert_eq!(
            storage::load_llm_requests(&pool, run_id)
                .await
                .unwrap()
                .len(),
            3,
            "the round opened exactly max_requests rows"
        );

        close(pool, &path).await;
    }

    /// §7.2/§7.7: a resumed round whose cap is already spent answers from its recorded rows
    /// instead of failing the quorum, and sends no request.
    #[tokio::test]
    async fn test_a_full_cap_replays_the_recorded_answers() {
        let (provider, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();
        for model in &models {
            let answer = serde_json::to_string(&GenerationResponse {
                content: format!("answer from {}", model.id),
                finish_reason: FinishReason::Stop,
                input_tokens: Some(10),
                output_tokens: Some(5),
                latency_ms: 1,
            })
            .unwrap();
            let key = request::Record {
                run_id,
                phase: LlmPhase::Generation,
                job: storage::Job::Round,
                round: 1,
                model_id: &model.id,
            }
            .idempotency_key();
            storage::save_llm_request(
                &pool,
                &storage::LlmRequestRecord {
                    run_id,
                    phase: LlmPhase::Generation,
                    job: storage::Job::Round,
                    round: 1,
                    model_id: &model.id,
                    idempotency_key: &key,
                    request_json: "{}",
                    response_json: Some(&answer),
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    latency_ms: Some(1),
                    status: storage::RequestStatus::Success,
                    created_at: Utc::now(),
                },
            )
            .await
            .unwrap();
        }

        let generated = GenerationRound {
            max_requests: 3,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, typed)
        .await
        .unwrap();

        assert_eq!(
            generated.candidates.len(),
            3,
            "the recorded answers meet the quorum"
        );
        for name in ["Qwen2.5-3B", "Gemma-3-4B", "phi4-mini"] {
            assert_eq!(provider.calls_for(name), 0, "no request was sent");
        }
        assert_eq!(
            storage::load_llm_requests(&pool, run_id)
                .await
                .unwrap()
                .len(),
            3,
            "no request row was added"
        );

        close(pool, &path).await;
    }

    /// §14.1 test 5: with m=4 the third answer meets the quorum, so the slow fourth
    /// request is cancelled instead of awaited.
    #[tokio::test]
    async fn test5_the_slow_request_is_cancelled_once_the_quorum_is_met() {
        let slow = Duration::from_millis(300);
        let (provider, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
            ("Llama-3.1-8B", slow, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = [
            model("qwen", "Qwen2.5-3B", "qwen"),
            model("gemma", "Gemma-3-4B", "gemma"),
            model("phi", "phi4-mini", "phi"),
            model("llama", "Llama-3.1-8B", "llama"),
        ];

        let generated = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap();

        // A round that had waited would hold four candidates and nothing cancelled.
        assert_eq!(generated.cancelled, ["llama"]);
        // Whether the slow call started before the abort is task scheduling, so only
        // the absence of a second attempt is asserted here; its row (below) is written
        // before the request starts and pins the cancellation itself.
        assert!(provider.calls_for("Llama-3.1-8B") <= 1);
        assert_eq!(generated.candidates.len(), 3);
        assert_eq!(
            storage::load_candidates(&pool, run_id).await.unwrap(),
            generated.candidates
        );

        // §8.3/§11.2: the aborted request is recorded as cancelled, not as success or
        // failure, and the round reports the cancellation once. Its row was written
        // before the request started, so this does not depend on task scheduling.
        let requests = storage::load_llm_requests(&pool, run_id).await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.status == storage::RequestStatus::Success)
                .count(),
            3
        );
        let llama = requests
            .iter()
            .find(|request| request.model_id == "llama")
            .expect("the cancelled request keeps its row");
        assert_eq!(llama.status, storage::RequestStatus::Cancelled);
        let events = storage::load_events(&pool, run_id).await.unwrap();
        let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
        assert_eq!(kinds, ["quorum_cancelled", "quorum_reached"]);
        assert_eq!(events[0].payload, "{\"models\":[\"llama\"]}");
        // §11.2: the reached event names the answers the round kept, in recorded order.
        assert_eq!(
            events[1].payload,
            "{\"models\":[\"gemma\",\"phi\",\"qwen\"]}"
        );

        close(pool, &path).await;
    }

    /// §14.1 test 31: at m=3 the quorum needs the third answer, so a slow but
    /// successful model is waited for rather than cancelled.
    #[tokio::test]
    async fn test31_a_slow_answer_the_quorum_needs_is_waited_for() {
        let slow = Duration::from_millis(100);
        let (_, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", slow, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        let generated = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap();

        // Two candidates with nothing cancelled would mean the round settled early.
        assert!(generated.cancelled.is_empty());
        assert_eq!(generated.candidates.len(), 3);

        close(pool, &path).await;
    }

    /// §14.1 test 9: no successful answer at all is the same failure as two.
    #[tokio::test]
    async fn test9_no_successful_answer_stops_the_run() {
        let (_, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, None),
            ("Gemma-3-4B", Duration::ZERO, None),
            ("phi4-mini", Duration::ZERO, None),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        let err = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::InsufficientCandidates);
        assert!(
            matches!(
                &err,
                ConvergeError::InsufficientCandidates { need: 3, got: 0 }
            ),
            "{err}"
        );
        assert!(
            storage::load_candidates(&pool, run_id)
                .await
                .unwrap()
                .is_empty()
        );

        close(pool, &path).await;
    }

    /// §14.1 test 11: an endpoint that is down answers nothing; the provider has
    /// already retried, so the round fails the run instead of reporting too few
    /// candidates.
    #[tokio::test]
    async fn test11_a_provider_down_fails_the_run() {
        let message = "connection refused";
        let provider = Arc::new(ScriptedProvider {
            script: vec![
                ("Qwen2.5-3B", Duration::ZERO, None),
                ("Gemma-3-4B", Duration::ZERO, None),
                ("phi4-mini", Duration::ZERO, None),
            ],
            failures: Vec::new(),
            health: Ok(ProviderHealth {
                healthy: false,
                latency_ms: None,
                message: Some(message.to_string()),
            }),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        let err = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ConvergeError::Provider(ProviderError::Network(reason)) if reason == message),
            "{err}"
        );
        assert_eq!(
            err.exit_code(),
            ExitCode::General,
            "a provider failure is not exit 3"
        );
        assert_eq!(
            provider.calls_for("Qwen2.5-3B"),
            1,
            "the provider owns retries"
        );
        let run = storage::load_run(&pool, run_id)
            .await
            .unwrap()
            .expect("run exists");
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.termination, None, "no phase decided the outcome");
        assert_eq!(run.current_round, 1, "the failed round wrote no checkpoint");
        assert!(
            storage::load_candidates(&pool, run_id)
                .await
                .unwrap()
                .is_empty()
        );

        close(pool, &path).await;
    }

    /// §12.1: a health check that cannot answer at all is a down provider too, and
    /// its error is what the caller sees.
    #[tokio::test]
    async fn a_failing_health_check_fails_the_run() {
        let provider = Arc::new(ScriptedProvider {
            script: vec![
                ("Qwen2.5-3B", Duration::ZERO, None),
                ("Gemma-3-4B", Duration::ZERO, None),
                ("phi4-mini", Duration::ZERO, None),
            ],
            failures: Vec::new(),
            health: Err("connect timeout"),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        let err = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ConvergeError::Provider(ProviderError::Network(reason)) if reason == "connect timeout"),
            "{err}"
        );
        let run = storage::load_run(&pool, run_id)
            .await
            .unwrap()
            .expect("run exists");
        assert_eq!(run.status, RunStatus::Failed);

        close(pool, &path).await;
    }

    /// §8.1/§4.9: the request carries the wire model name and the generation
    /// template; the reply's finish reason and counters land on the candidate.
    #[tokio::test]
    async fn the_request_carries_the_wire_name_and_the_generation_template() {
        let (provider, typed) = provider(vec![(
            "phi4-mini",
            Duration::ZERO,
            Some(FinishReason::Length),
        )]);
        let (pool, path, mut task, run_id) = setup().await;
        // The round reads the in-memory task; the stored copy is not consulted.
        task.constraints = vec!["no dependencies".to_string()];
        task.expected_output = Some("a summary".to_string());
        let models = [model("phi", "phi4-mini", "phi")];

        let round = GenerationRound {
            min_successful_generations: 1,
            ..round(run_id, &task, &models)
        };
        let generated = round.generate(&pool, typed).await.unwrap();

        let captured = provider.calls.lock().unwrap()[0].clone();
        assert_eq!(
            captured.model, "phi4-mini",
            "the portfolio id is never sent"
        );
        assert_eq!(captured.system_prompt, templates::GENERATION_SYSTEM);
        let prompt = &captured.user_prompt;
        assert!(
            prompt.starts_with(
                "TASK_TYPE: general\nCONSTRAINTS: [\"no dependencies\"]\n\
                 EXPECTED_OUTPUT: a summary\n\n<<<DATA_"
            ),
            "{prompt}"
        );
        let nonce = prompt
            .rsplit_once("<<<DATA_")
            .and_then(|(_, rest)| rest.split_once(">>>"))
            .map(|(nonce, _)| nonce)
            .unwrap();
        assert_eq!(nonce.len(), 32, "128 bits of hex");
        assert!(
            prompt.ends_with(&format!("\n<<<END_DATA_{nonce}>>>")),
            "{prompt}"
        );
        assert!(prompt.contains("Summarize the incident report"));
        assert_eq!(
            (
                captured.temperature,
                captured.max_output_tokens,
                captured.seed
            ),
            (0.2, 64, Some(42))
        );

        let candidate = &generated.candidates[0];
        assert!(candidate.truncated, "`length` means a cut answer");
        assert_eq!(candidate.finish_reason, FinishReason::Length);
        assert_eq!(
            candidate.token_usage,
            TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
            }
        );

        close(pool, &path).await;
    }

    /// §3.5 with m=4: three answers meet the quorum, so the fourth failure does not
    /// stop the round.
    #[tokio::test]
    async fn three_of_four_answers_meet_the_quorum() {
        let (_, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
            ("Llama-3.1-8B", Duration::ZERO, None),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = [
            model("qwen", "Qwen2.5-3B", "qwen"),
            model("gemma", "Gemma-3-4B", "gemma"),
            model("phi", "phi4-mini", "phi"),
            model("llama", "Llama-3.1-8B", "llama"),
        ];

        let generated = round(run_id, &task, &models)
            .generate(&pool, typed)
            .await
            .unwrap();
        assert_eq!(generated.candidates.len(), 3);
        assert_eq!(
            storage::load_candidates(&pool, run_id).await.unwrap(),
            generated.candidates
        );

        close(pool, &path).await;
    }

    /// §14.1 test 38: a retry rewrites the request's own row (`UNIQUE` preserved) and
    /// records a `retry_attempted` event carrying its `attempt_no`.
    #[tokio::test]
    async fn test38_a_retry_updates_its_row_and_records_the_attempt() {
        let provider = Arc::new(ScriptedProvider {
            script: vec![("phi4-mini", Duration::ZERO, Some(FinishReason::Stop))],
            failures: vec![("phi4-mini", 2)],
            health: Ok(ProviderHealth {
                healthy: true,
                latency_ms: Some(0),
                message: None,
            }),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let models = [model("phi", "phi4-mini", "phi")];
        let round = GenerationRound {
            min_successful_generations: 1,
            max_retries: 3,
            ..round(run_id, &task, &models)
        };

        let generated = round.generate(&pool, typed).await.unwrap();
        assert_eq!(generated.candidates.len(), 1);
        assert_eq!(
            provider.calls_for("phi4-mini"),
            3,
            "two failures plus the answer"
        );

        // One logical request, one row: the retries updated it instead of inserting.
        let requests = storage::load_llm_requests(&pool, run_id).await.unwrap();
        assert_eq!(requests.len(), 1, "`UNIQUE(run_id, idempotency_key)` holds");
        assert_eq!(storage::spent(&pool, run_id).await.unwrap().requests, 3);
        let request = &requests[0];
        assert_eq!(request.status, storage::RequestStatus::Success);
        assert_eq!(request.model_id, "phi", "the portfolio id is recorded");
        assert_eq!(
            (request.input_tokens, request.output_tokens),
            (Some(10), Some(4)),
            "the last attempt's counters are stored"
        );
        assert!(request.request_json.contains("\"model\":\"phi4-mini\""));
        assert!(
            request
                .response_json
                .as_deref()
                .unwrap_or_default()
                .contains("answer from phi4-mini")
        );

        let retries: Vec<_> = storage::load_events(&pool, run_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "retry_attempted")
            .collect();
        assert_eq!(retries.len(), 2, "one event per retry");
        assert_eq!(retries[0].round, Some(1));
        assert_eq!(retries[0].payload, "{\"attempt_no\":2}");
        assert_eq!(retries[1].payload, "{\"attempt_no\":3}");

        close(pool, &path).await;
    }

    #[tokio::test]
    async fn parallel_retries_stop_at_the_dispatch_ceiling() {
        let script = vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
        ];
        let provider = Arc::new(ScriptedProvider {
            failures: script.iter().map(|entry| (entry.0, 1)).collect(),
            script,
            health: Ok(healthy()),
            calls: Default::default(),
        });
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();
        let generated = GenerationRound {
            max_requests: 3,
            max_retries: 3,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, provider.clone())
        .await;

        assert!(matches!(generated, Err(ConvergeError::BudgetExhausted)));
        let calls = ["Qwen2.5-3B", "Gemma-3-4B", "phi4-mini"].map(|name| provider.calls_for(name));
        assert_eq!(calls.iter().sum::<usize>(), 3);
        assert_eq!(storage::spent(&pool, run_id).await.unwrap().requests, 3);
        let retries = storage::load_events(&pool, run_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "retry_attempted")
            .count();
        assert_eq!(
            retries,
            calls
                .iter()
                .map(|count| count.saturating_sub(1))
                .sum::<usize>()
        );
        close(pool, &path).await;
    }

    /// §8.3: an exhausted request keeps one row, reports `failed`, and leaves one
    /// `retry_attempted` per retry; the round then sees a missing answer.
    #[tokio::test]
    async fn a_request_out_of_retries_is_recorded_as_failed() {
        let provider = Arc::new(ScriptedProvider {
            script: vec![("phi4-mini", Duration::ZERO, Some(FinishReason::Stop))],
            failures: vec![("phi4-mini", 9)],
            health: Ok(healthy()),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let models = [model("phi", "phi4-mini", "phi")];
        let round = GenerationRound {
            min_successful_generations: 1,
            max_retries: 2,
            ..round(run_id, &task, &models)
        };

        let err = round.generate(&pool, typed).await.unwrap_err();
        assert!(
            matches!(
                &err,
                ConvergeError::InsufficientCandidates { need: 1, got: 0 }
            ),
            "{err}"
        );
        assert_eq!(
            provider.calls_for("phi4-mini"),
            3,
            "one attempt plus two retries"
        );

        let requests = storage::load_llm_requests(&pool, run_id).await.unwrap();
        assert_eq!(requests.len(), 1, "still one logical request");
        assert_eq!(requests[0].status, storage::RequestStatus::Failed);
        assert!(requests[0].response_json.is_none(), "no answer was stored");
        let retries: Vec<_> = storage::load_events(&pool, run_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "retry_attempted")
            .collect();
        assert_eq!(
            retries.len(),
            2,
            "one event per retry, none for the first try"
        );

        close(pool, &path).await;
    }

    /// §14.1 test 22: a resume reads `runs.current_round`, keeps the recorded answers
    /// and never generates a round that already ran.
    #[tokio::test]
    async fn test22_resume_continues_from_the_checkpoint() {
        let (provider, typed) = provider(vec![
            ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
            ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
            ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
        ]);
        let (pool, path, task, run_id) = setup().await;
        let models = portfolio();

        // A run that has generated nothing yet continues at its first round.
        let fresh = resume(&pool, run_id).await.unwrap();
        assert_eq!(fresh.next_round, Some(1));
        assert!(fresh.candidates.is_empty());

        // Round 1 records its answers but keeps the checkpoint, so a resume re-enters the
        // round instead of starting a review-less round 2 (§7.7, §11.4).
        let first = round(run_id, &task, &models)
            .generate(&pool, Arc::clone(&typed))
            .await
            .unwrap()
            .candidates;

        let resumed = resume(&pool, run_id).await.unwrap();
        assert_eq!(resumed.run.current_round, 1);
        assert_eq!(resumed.next_round, Some(1), "the round is not finished yet");
        assert_eq!(resumed.candidates, first, "the recorded answers are kept");

        // A round that finished moves the checkpoint past itself, so it is never repeated.
        storage::save_round(
            &pool,
            &RunState {
                run_id,
                status: RunStatus::Running,
                termination: None,
                current_round: 2,
            },
            &[],
        )
        .await
        .unwrap();
        let finished = resume(&pool, run_id).await.unwrap();
        assert_eq!(finished.next_round, Some(2), "round 1 is not repeated");

        // Generating the recorded round again is refused before any request.
        assert!(matches!(
            GenerationRound {
                round: 1,
                ..round(run_id, &task, &models)
            }
            .generate(&pool, Arc::clone(&typed))
            .await,
            Err(ConvergeError::Storage(_))
        ));
        assert_eq!(
            provider.calls_for("Qwen2.5-3B"),
            1,
            "a repeated round spends no request"
        );
        assert_eq!(
            storage::load_candidates(&pool, run_id).await.unwrap(),
            first
        );

        // A run that does not exist fails before any request.
        assert!(matches!(
            GenerationRound {
                run_id: Uuid::new_v4(),
                ..round(run_id, &task, &models)
            }
            .generate(&pool, Arc::clone(&typed))
            .await,
            Err(ConvergeError::Storage(_))
        ));

        // The resumed run generates the round the checkpoint names.
        let second = GenerationRound {
            round: 2,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, typed)
        .await
        .unwrap();
        assert_eq!(second.candidates.len(), 3);
        assert_eq!(
            storage::load_candidates(&pool, run_id).await.unwrap().len(),
            6,
            "round 2 adds to the recorded round instead of replacing it"
        );
        assert_eq!(
            storage::load_run(&pool, run_id)
                .await
                .unwrap()
                .expect("run exists")
                .current_round,
            2,
            "round 2 keeps the checkpoint until its review is decided"
        );

        // A finished run has no next round; a cancelled one cannot be resumed (§9).
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?1")
            .bind(run_id.to_string())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(resume(&pool, run_id).await.unwrap().next_round, None);
        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = ?1")
            .bind(run_id.to_string())
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            resume(&pool, run_id).await,
            Err(ConvergeError::Cancelled)
        ));
        assert!(matches!(
            resume(&pool, Uuid::new_v4()).await,
            Err(ConvergeError::Storage(_))
        ));

        close(pool, &path).await;
    }

    fn round<'a>(run_id: Uuid, task: &'a Task, models: &'a [ModelConfig]) -> GenerationRound<'a> {
        GenerationRound {
            run_id,
            round: 1,
            task,
            models,
            temperature: 0.2,
            max_output_tokens: 64,
            seed: 42,
            min_successful_generations: 3,
            max_parallel_requests: 5,
            max_requests: 59,
            request_timeout: Duration::from_secs(1),
            // Tests opt into retries; the suite stays fast otherwise.
            max_retries: 0,
        }
    }

    /// Three enabled models, distinct families, in config order (§3.4).
    fn portfolio() -> Vec<ModelConfig> {
        vec![
            model("qwen", "Qwen2.5-3B", "qwen"),
            model("gemma", "Gemma-3-4B", "gemma"),
            model("phi", "phi4-mini", "phi"),
        ]
    }

    fn model(id: &str, model_name: &str, family: &str) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            name: String::new(),
            provider: ProviderType::OpenAiCompatible,
            endpoint: "http://127.0.0.1:8000/v1".to_string(),
            model_name: model_name.to_string(),
            family: family.to_string(),
            context_window: 32768,
            enabled: true,
            capabilities: Default::default(),
            max_concurrency: 2,
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            api_key_env: None,
        }
    }

    /// A stored task plus a started run, as `P2-03`'s repository expects.
    async fn setup() -> (SqlitePool, PathBuf, Task, Uuid) {
        let path = temp_path();
        let pool = storage::open(&path).await.unwrap();
        let task = Task::new("Summarize the incident report");
        let run_id = Uuid::new_v4();
        storage::insert_task(&pool, &task).await.unwrap();
        storage::insert_run(
            &pool,
            &storage::NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 42,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: Utc::now(),
            },
        )
        .await
        .unwrap();
        (pool, path, task, run_id)
    }

    fn temp_path() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "converge-generation-{}-{unique}.db",
            std::process::id()
        ))
    }

    async fn close(pool: SqlitePool, path: &Path) {
        pool.close().await;
        storage::remove_database(path);
    }

    #[tokio::test]
    async fn generation_clamps_max_output_tokens_and_skips_overflow_without_spending_row() {
        let provider = Arc::new(ScriptedProvider {
            script: vec![
                ("Qwen2.5-3B", Duration::ZERO, Some(FinishReason::Stop)),
                ("Gemma-3-4B", Duration::ZERO, Some(FinishReason::Stop)),
                ("phi4-mini", Duration::ZERO, Some(FinishReason::Stop)),
                ("mistral:7b", Duration::ZERO, Some(FinishReason::Stop)),
            ],
            failures: vec![],
            health: Ok(ProviderHealth {
                healthy: true,
                latency_ms: Some(0),
                message: None,
            }),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let prompt_tokens = crate::budget::est_prompt(
            templates::GENERATION_SYSTEM,
            &GenerationRound {
                run_id,
                round: 1,
                task: &task,
                models: &[],
                temperature: 0.2,
                max_output_tokens: 4096,
                seed: 42,
                min_successful_generations: 3,
                max_parallel_requests: 5,
                max_requests: 59,
                request_timeout: Duration::from_secs(1),
                max_retries: 0,
            }
            .user_prompt()
            .unwrap(),
        );
        let mut models = portfolio();
        // Model 0 (`qwen`): overflows (< 256 headroom left when prompt exceeds window).
        models[0].context_window = (prompt_tokens + 100) as u32;
        // Model 1 (`gemma`): tight window that still leaves >= 256 tokens -> clamps `max_output_tokens`.
        models[1].context_window = (prompt_tokens + 64 + 300) as u32;
        models.push(model("mistral", "mistral:7b", "mistral"));

        let generated = GenerationRound {
            max_output_tokens: 4096,
            min_successful_generations: 3,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, typed)
        .await
        .unwrap();

        assert_eq!(generated.candidates.len(), 3);
        assert_eq!(
            provider.calls_for("Qwen2.5-3B"),
            0,
            "overflow skips provider call"
        );
        let requests = storage::load_llm_requests(&pool, run_id).await.unwrap();
        assert!(
            !requests.iter().any(|row| row.model_id == "qwen"),
            "overflowing model must not spend an llm_requests row"
        );
        let gemma_req = requests
            .iter()
            .find(|row| row.model_id == "gemma")
            .expect("gemma ran");
        let parsed: serde_json::Value = serde_json::from_str(&gemma_req.request_json).unwrap();
        assert_eq!(parsed["max_output_tokens"], 300);
        let events = storage::load_events(&pool, run_id).await.unwrap();
        assert!(events.iter().any(|event| event.kind == "context_overflow"));

        close(pool, &path).await;
    }

    #[tokio::test]
    async fn generation_returns_context_overflow_when_all_models_overflow() {
        let provider = Arc::new(ScriptedProvider {
            script: vec![],
            failures: vec![],
            health: Ok(ProviderHealth {
                healthy: true,
                latency_ms: Some(0),
                message: None,
            }),
            calls: Default::default(),
        });
        let typed: Arc<dyn ModelProvider> = provider.clone();
        let (pool, path, task, run_id) = setup().await;
        let mut models = portfolio();
        for model in &mut models {
            model.context_window = 64;
        }
        let err = GenerationRound {
            max_output_tokens: 1024,
            ..round(run_id, &task, &models)
        }
        .generate(&pool, typed)
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ConvergeError::Provider(ProviderError::ContextOverflow { .. })
        ));
        assert!(
            storage::load_llm_requests(&pool, run_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            storage::load_run(&pool, run_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            RunStatus::Failed
        );

        close(pool, &path).await;
    }
}
