//! One logical LLM request: its retries and its record (DESIGN §8.3, §11.1, §11.2;
//! §14.1 test 38).
//!
//! The engine owns retry because the record lives here: a retry must not open a second
//! `llm_requests` row, so every attempt rewrites the row its idempotency key names, and
//! every retry appends a `retry_attempted` event with its `attempt_no` (§8.3). The
//! provider performs one request and reports the error; it never retries itself, so an
//! attempt is never multiplied by two layers.
//!
//! `request_timeout` bounds **each** attempt; `max_retries` counts the attempts after
//! the first, and the wait between them follows §8.3 (exponential from
//! [`BACKOFF_BASE`], capped at [`MAX_BACKOFF`], or the 429's own `Retry-After`).

use std::time::{Duration, Instant};

use chrono::Utc;
use converge_models::{ConvergeError, ProviderError};
use converge_providers::{GenerationRequest, GenerationResponse, ModelProvider};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::budget::TokenEstimator;
use crate::storage::{self, Job, LlmPhase, LlmRequestRecord, RequestStatus, RunEvent};

/// §8.3: the first pause is the base, each retry doubles it.
const BACKOFF_BASE: Duration = Duration::from_millis(100);
/// §8.3 bounds every wait: a 429 naming hours must not stall a measurement run.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The §8.3 limits of one logical request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    pub cache_only: bool,
    pub max_requests: u32,
    pub max_total_tokens: u64,
    /// `request_timeout_seconds`, applied to each attempt.
    pub request_timeout: Duration,
    /// `[network].max_retries`: attempts after the first.
    pub max_retries: u32,
}

/// Which request a row belongs to; the idempotency key is derived from it (§8.3).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Record<'a> {
    pub run_id: Uuid,
    pub phase: LlmPhase,
    /// §8.3: the logical job the request serves. A reviewer and a synthesis judge of the
    /// same round can be the same model, so the job is part of what names the row.
    pub job: Job,
    pub round: u8,
    /// The upstream model name, the same value the wire request carries (§8.1).
    pub model_id: &'a str,
}

impl Record<'_> {
    pub(crate) fn idempotency_key(&self) -> String {
        idempotency_key(self.run_id, self.phase, self.job, self.round, self.model_id)
    }
}

/// §8.3: `hex(SHA-256(canonical JSON of [run_id, phase, job, round, model_id]))`. The
/// array has a fixed order and holds no objects, so compact JSON is its canonical form
/// (§6.4). `job` separates a reviewer's repair from a synthesis judge's in the same round;
/// it enters as the name the row stores, so key and column cannot disagree.
fn idempotency_key(run_id: Uuid, phase: LlmPhase, job: Job, round: u8, model_id: &str) -> String {
    let canonical =
        serde_json::to_string(&(run_id.to_string(), phase, job.name(), round, model_id))
            .expect("five scalars serialize");
    Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// §8.3 exponential backoff; a 429 carries its own wait (§8.5). The result is clamped
/// to [`MAX_BACKOFF`], so an outsized `Retry-After` costs one capped pause per retry
/// instead of hours.
fn backoff(attempt: u32, err: &ProviderError) -> Duration {
    let wait = match err {
        ProviderError::RateLimited { retry_after_ms } => Duration::from_millis(*retry_after_ms),
        // `attempt` is the retry being scheduled (1-based), so the first pause is the base.
        _ => BACKOFF_BASE.saturating_mul(1u32 << attempt.saturating_sub(1).min(10)),
    };
    wait.min(MAX_BACKOFF)
}

/// §3.6 pre-request context-window check: fits or shrinks `request.max_output_tokens`, or
/// returns [`ProviderError::ContextOverflow`] before any row is written or request sent.
pub(crate) fn apply_context_window(
    request: &mut GenerationRequest,
    context_window: u32,
    estimator: &dyn TokenEstimator,
) -> Result<(), ProviderError> {
    let adjusted = crate::budget::fit_request_context(
        estimator,
        &request.system_prompt,
        &request.user_prompt,
        request.max_output_tokens,
        context_window,
    )?;
    if adjusted < request.max_output_tokens {
        tracing::debug!(
            model = %request.model,
            requested = request.max_output_tokens,
            adjusted,
            context_window,
            "clamping max_output_tokens to fit context_window"
        );
        request.max_output_tokens = adjusted;
    }
    Ok(())
}

/// §8.3: the row is written before the request starts, so a crash or a quorum abort
/// leaves the request visible as `pending` instead of missing. The round opens every
/// request it is about to send, which is also what lets it mark the aborted ones
/// `cancelled` whatever the scheduler does. §7.7: the write carries no answer, so it leaves
/// a recorded one in place for the resumed round. Returns `true` when the row is new, so the
/// round counts only the request it just charged (§7.2).
pub(crate) async fn prepare(
    pool: &SqlitePool,
    record: &Record<'_>,
    request: &GenerationRequest,
) -> Result<bool, ConvergeError> {
    let request_json = serde_json::to_string(request)
        .map_err(|err| ConvergeError::Storage(format!("cannot record the request: {err}")))?;
    storage::open_llm_request(
        pool,
        &pending(record, &record.idempotency_key(), &request_json),
    )
    .await
}

fn pending<'a>(record: &Record<'a>, key: &'a str, request_json: &'a str) -> LlmRequestRecord<'a> {
    LlmRequestRecord {
        run_id: record.run_id,
        phase: record.phase,
        job: record.job,
        round: record.round,
        model_id: record.model_id,
        idempotency_key: key,
        request_json,
        response_json: None,
        input_tokens: None,
        output_tokens: None,
        latency_ms: None,
        status: RequestStatus::Pending,
        created_at: Utc::now(),
    }
}

/// Runs one logical request whose row [`prepare`] already wrote: the attempts and the
/// retry events (§8.3).
///
/// A provider failure comes back as [`ConvergeError::Provider`]; a storage failure is
/// [`ConvergeError::Storage`], so the round can tell "this model did not answer" from
/// "the record could not be written".
pub(crate) async fn generate(
    pool: &SqlitePool,
    provider: &dyn ModelProvider,
    record: &Record<'_>,
    request: GenerationRequest,
    policy: Policy,
    estimator: &dyn TokenEstimator,
) -> Result<GenerationResponse, ConvergeError> {
    let key = record.idempotency_key();
    let request_json = serde_json::to_string(&request)
        .map_err(|err| ConvergeError::Storage(format!("cannot record the request: {err}")))?;

    // §7.7: a resumed round reuses what the earlier attempt recorded, so the request count
    // does not grow. A request the quorum cancelled is not sent again: its abort is already
    // counted, and the round reached its quorum without it.
    if let Some(recorded) = storage::recorded_request(pool, record.run_id, &key).await? {
        match recorded.status {
            RequestStatus::Cancelled => {
                return Err(ConvergeError::Provider(ProviderError::Cancelled));
            }
            RequestStatus::Success => {
                if let Some(response) = recorded_answer(&recorded, record.model_id) {
                    return Ok(response);
                }
            }
            RequestStatus::Pending | RequestStatus::Failed => {}
        }
    }

    if policy.cache_only {
        return Err(ConvergeError::BudgetExhausted);
    }

    let row = pending(record, &key, &request_json);
    let mut attempt = 1;
    loop {
        let dispatch = storage::begin_attempt(
            pool,
            &row,
            (policy.max_requests, policy.max_total_tokens),
            estimator,
        )
        .await?;
        if dispatch > 1 {
            let payload = serde_json::json!({ "attempt_no": dispatch }).to_string();
            storage::append_event(
                pool,
                &RunEvent {
                    run_id: record.run_id,
                    round: Some(record.round),
                    kind: "retry_attempted",
                    payload: &payload,
                    created_at: Utc::now(),
                },
            )
            .await?;
        }
        let started = Instant::now();
        let outcome =
            match tokio::time::timeout(policy.request_timeout, provider.generate(request.clone()))
                .await
            {
                Ok(result) => result,
                Err(_) => Err(ProviderError::Timeout),
            };
        let latency_ms = started.elapsed().as_millis() as u64;

        match outcome {
            Ok(response) => {
                let estimated = (
                    response.input_tokens.is_none().then(|| {
                        crate::budget::est_prompt_with(
                            estimator,
                            &request.system_prompt,
                            &request.user_prompt,
                        )
                    }),
                    response
                        .output_tokens
                        .is_none()
                        .then(|| estimator.estimate(&response.content)),
                );
                let response_json = serde_json::to_string(&response).map_err(|err| {
                    ConvergeError::Storage(format!("cannot record the response: {err}"))
                })?;
                storage::save_llm_response(
                    pool,
                    &LlmRequestRecord {
                        response_json: Some(&response_json),
                        input_tokens: response.input_tokens,
                        output_tokens: response.output_tokens,
                        latency_ms: Some(latency_ms),
                        status: RequestStatus::Success,
                        ..row
                    },
                    estimated,
                )
                .await?;
                return Ok(response);
            }
            Err(err) => {
                storage::save_llm_request(
                    pool,
                    &LlmRequestRecord {
                        status: RequestStatus::Failed,
                        latency_ms: Some(latency_ms),
                        ..row
                    },
                )
                .await?;
                if attempt > policy.max_retries || !err.is_retryable() {
                    return Err(ConvergeError::Provider(err));
                }
                tokio::time::sleep(backoff(attempt, &err)).await;
                attempt += 1;
            }
        }
    }
}

/// §7.7: the answer a `success` row carries, or `None` when it is missing or unreadable,
/// so the request is sent again.
fn recorded_answer(
    recorded: &storage::RecordedRequest,
    model_id: &str,
) -> Option<GenerationResponse> {
    let answer = recorded
        .response_json
        .as_deref()
        .filter(|it| !it.is_empty())?;
    match serde_json::from_str(answer) {
        Ok(response) => Some(response),
        Err(err) => {
            tracing::warn!(
                model = %model_id,
                %err,
                "recorded answer is unreadable; sending the request again"
            );
            None
        }
    }
}

/// §8.3: the quorum made this request unnecessary; its row keeps the request it sent
/// and reports `cancelled`.
pub(crate) async fn cancel(pool: &SqlitePool, record: &Record<'_>) -> Result<(), ConvergeError> {
    storage::cancel_llm_request(pool, record.run_id, &record.idempotency_key()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §8.3: the key is stable for one logical request and separates rounds, models and
    /// jobs — a reviewer's repair and a synthesis judge's must not share a row.
    #[test]
    fn the_idempotency_key_depends_on_the_request_it_names() {
        let run_id = Uuid::nil();
        let key = idempotency_key(run_id, LlmPhase::Generation, Job::Round, 1, "phi4-mini");
        assert_eq!(key.len(), 64, "hex of a SHA-256 digest");
        assert_eq!(
            key,
            idempotency_key(run_id, LlmPhase::Generation, Job::Round, 1, "phi4-mini"),
            "a retry derives the same key, so it updates its own row"
        );
        assert_ne!(
            key,
            idempotency_key(run_id, LlmPhase::Generation, Job::Round, 2, "phi4-mini")
        );
        assert_ne!(
            key,
            idempotency_key(run_id, LlmPhase::Review, Job::Round, 1, "phi4-mini")
        );
        assert_ne!(
            key,
            idempotency_key(run_id, LlmPhase::Generation, Job::Round, 1, "gemma-3-4b")
        );
        assert_ne!(
            key,
            idempotency_key(run_id, LlmPhase::FormatRepair, Job::Judge, 1, "gemma-3-4b"),
            "the same model's judge repair is a different request from its review repair"
        );
    }

    /// §8.3: the pause doubles from the base, obeys a 429's `Retry-After`, and is
    /// capped, so an outsized value cannot stall a run.
    #[test]
    fn the_backoff_doubles_and_is_capped() {
        let network = ProviderError::Network("reset".to_string());
        assert_eq!(backoff(1, &network), BACKOFF_BASE);
        assert_eq!(backoff(2, &network), BACKOFF_BASE * 2);
        assert_eq!(backoff(3, &network), BACKOFF_BASE * 4);
        assert_eq!(backoff(20, &network), MAX_BACKOFF);

        let rate_limited = ProviderError::RateLimited {
            retry_after_ms: 1_000,
        };
        assert_eq!(backoff(2, &rate_limited), Duration::from_secs(1));

        let hours = ProviderError::RateLimited {
            retry_after_ms: 3 * 60 * 60 * 1_000,
        };
        assert_eq!(backoff(1, &hours), MAX_BACKOFF);
    }
}
