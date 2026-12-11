//! LLM request ledger and spending persistence (§8.3, §11.1, §11.5).

use chrono::{DateTime, Utc};
use converge_models::ConvergeError;
use serde::{Deserialize, Serialize};
use sqlx::{Executor, Sqlite, SqlitePool};
use uuid::Uuid;

use super::{integer, optional_integer, optional_text, storage_error, text};
use crate::budget::{ConservativeByteEstimator, Spending, TokenEstimator};
use crate::text::{from_name, name};

/// §11.1 `llm_requests.phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmPhase {
    Generation,
    Review,
    Revision,
    Synthesis,
    FormatRepair,
}

/// §8.3: which logical job a request belongs to. A round's reviewer and one of that round's
/// synthesis judges can be the same model, so `(phase, round, model_id)` alone cannot name a
/// `format_repair` row: the judge's repair would overwrite the reviewer's. The key names the
/// job as well, and the row stores it so replay can read the right one back (§11.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// A round's traffic: generation, revision, the synthesizer's own request, a reviewer
    /// and that reviewer's repair.
    Round,
    /// §4.5 post-revision re-evaluation: kept separate from `Job::Round` so re-eval
    /// does not overwrite the round's initial review row in `llm_requests` (§8.3).
    Reeval,
    /// A synthesis judge and its repair (§4.7.1, §8.4).
    Judge,
}

impl Job {
    /// The stored and keyed name of the job; `job_from_name` is its only inverse.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Job::Round => "round",
            Job::Reeval => "reeval",
            Job::Judge => "judge",
        }
    }

    /// §11.1: the phase a job's own answer is recorded in — a round reviewer's or re-eval's
    /// in `review`, a synthesis judge's in `synthesis`; both repairs answer in
    /// `format_repair` (§8.4). The mapping lives here so no call site can pair a job with
    /// the other phase.
    #[must_use]
    pub fn phase(self) -> LlmPhase {
        match self {
            Job::Round | Job::Reeval => LlmPhase::Review,
            Job::Judge => LlmPhase::Synthesis,
        }
    }
}

fn job_from_name(value: &str) -> Result<Job, ConvergeError> {
    match value {
        "round" => Ok(Job::Round),
        "reeval" => Ok(Job::Reeval),
        "judge" => Ok(Job::Judge),
        other => Err(ConvergeError::Storage(format!(
            "unknown llm_requests.job `{other}`"
        ))),
    }
}

/// §11.1 `llm_requests.status`. A request is `pending` while it is in flight, so a
/// crash or a quorum abort leaves it visible instead of missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    Pending,
    Success,
    Failed,
    Cancelled,
}

/// The row a logical request owns (§11.1). A retry rewrites it through
/// `UNIQUE(run_id, idempotency_key)`, so one request never becomes two rows (§8.3).
pub struct LlmRequestRecord<'a> {
    pub run_id: Uuid,
    pub phase: LlmPhase,
    pub job: Job,
    pub round: u8,
    pub model_id: &'a str,
    pub idempotency_key: &'a str,
    pub request_json: &'a str,
    pub response_json: Option<&'a str>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub latency_ms: Option<u64>,
    pub status: RequestStatus,
    pub created_at: DateTime<Utc>,
}

/// The row's first write inserts it, a retry updates it in place: the id and
/// `created_at` of the first attempt survive, and the last attempt's outcome is what
/// the row reports (§8.3).
pub async fn save_llm_request(
    pool: &SqlitePool,
    request: &LlmRequestRecord<'_>,
) -> Result<(), ConvergeError> {
    write_row(pool, request, false, (None, None))
        .await
        .map(|_| ())
}

/// §7.7/§8.3: opens the row of a request that is about to start. An existing row keeps its
/// state, so a recorded answer or a cancellation from an earlier attempt survives. A new
/// row is pending with zero dispatches; opening one does not charge the run.
pub async fn open_llm_request(
    pool: &SqlitePool,
    request: &LlmRequestRecord<'_>,
) -> Result<bool, ConvergeError> {
    write_row(pool, request, true, (None, None)).await
}

pub(crate) async fn save_llm_response(
    pool: &SqlitePool,
    request: &LlmRequestRecord<'_>,
    estimated: (Option<u64>, Option<u64>),
) -> Result<(), ConvergeError> {
    write_row(pool, request, false, estimated).await.map(|_| ())
}

/// Claim one dispatch with the SQLite writer lock held across the read and increment.
/// The lock is released before the network call. A committed claim survives interruption.
pub(crate) async fn begin_attempt(
    pool: &SqlitePool,
    request: &LlmRequestRecord<'_>,
    limits: (u32, u64),
    estimator: &dyn TokenEstimator,
) -> Result<u32, ConvergeError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(storage_error)?;
    let current = read_usage(&mut *tx, request.run_id, estimator).await?.spent;
    if current.requests >= limits.0 || current.tokens >= limits.1 {
        return Err(ConvergeError::BudgetExhausted);
    }
    write_row(&mut *tx, request, true, (None, None)).await?;
    let attempt: i64 = sqlx::query_scalar(
        "UPDATE llm_requests SET attempts = COALESCE(attempts, 1) + 1, status = 'pending', \
         request_json = ?3, response_json = NULL, input_tokens = NULL, output_tokens = NULL, \
         estimated_input_tokens = NULL, estimated_output_tokens = NULL \
         WHERE run_id = ?1 AND idempotency_key = ?2 AND status <> 'cancelled' RETURNING attempts",
    )
    .bind(request.run_id.to_string())
    .bind(request.idempotency_key)
    .bind(request.request_json)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage_error)?
    .ok_or(converge_models::ProviderError::Cancelled)?;
    tx.commit().await.map_err(storage_error)?;
    u32::try_from(attempt).map_err(storage_error)
}

/// Returns `true` when the statement wrote its row.
async fn write_row<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
    request: &LlmRequestRecord<'_>,
    keep_first: bool,
    estimated: (Option<u64>, Option<u64>),
) -> Result<bool, ConvergeError> {
    let conflict = if keep_first {
        "DO NOTHING"
    } else {
        "DO UPDATE SET response_json = excluded.response_json, \
         input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens, \
         latency_ms = excluded.latency_ms, status = excluded.status, \
         estimated_input_tokens = excluded.estimated_input_tokens, \
         estimated_output_tokens = excluded.estimated_output_tokens"
    };
    let written = sqlx::query(&format!(
        "INSERT INTO llm_requests (id, run_id, phase, round, model_id, candidate_id, reviewer_id, \
         idempotency_key, request_json, response_json, input_tokens, output_tokens, latency_ms, \
         status, created_at, job, attempts, estimated_input_tokens, estimated_output_tokens) \
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) \
         ON CONFLICT(run_id, idempotency_key) {conflict}"
    ))
    .bind(Uuid::new_v4().to_string())
    .bind(request.run_id.to_string())
    .bind(name(&request.phase)?)
    .bind(i64::from(request.round))
    .bind(request.model_id)
    .bind(request.idempotency_key)
    .bind(request.request_json)
    .bind(request.response_json)
    .bind(request.input_tokens.map(|tokens| tokens as i64))
    .bind(request.output_tokens.map(|tokens| tokens as i64))
    .bind(request.latency_ms.map(|latency| latency as i64))
    .bind(name(&request.status)?)
    .bind(request.created_at.to_rfc3339())
    .bind(request.job.name())
    .bind(keep_first.then_some(0i64))
    .bind(estimated.0.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX)))
    .bind(estimated.1.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX)))
    .execute(executor)
    .await
    .map_err(storage_error)?;
    Ok(written.rows_affected() == 1)
}

/// §7.7: what an earlier attempt of this logical request left behind.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRequest {
    pub status: RequestStatus,
    pub response_json: Option<String>,
}

/// §7.7: the row a resumed round reads before it decides to send. A `success` row supplies the
/// answer; a `cancelled` row is not sent again (its abort was already paid for and the round
/// reached its quorum without it).
pub async fn recorded_request(
    pool: &SqlitePool,
    run_id: Uuid,
    idempotency_key: &str,
) -> Result<Option<RecordedRequest>, ConvergeError> {
    let row = sqlx::query(
        "SELECT status, response_json FROM llm_requests \
         WHERE run_id = ?1 AND idempotency_key = ?2",
    )
    .bind(run_id.to_string())
    .bind(idempotency_key)
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(RecordedRequest {
        status: from_name(&text(&row, "status")?)?,
        response_json: optional_text(&row, "response_json")?,
    }))
}

/// §8.3: a request the quorum made unnecessary is recorded as `cancelled`.
pub async fn cancel_llm_request(
    pool: &SqlitePool,
    run_id: Uuid,
    idempotency_key: &str,
) -> Result<(), ConvergeError> {
    sqlx::query("UPDATE llm_requests SET status = ?1 WHERE run_id = ?2 AND idempotency_key = ?3")
        .bind(name(&RequestStatus::Cancelled)?)
        .bind(run_id.to_string())
        .bind(idempotency_key)
        .execute(pool)
        .await
        .map_err(storage_error)?;
    Ok(())
}

/// §11.5: one recorded reply, with the phase and round that tell a `review` answer from
/// the `format_repair` that followed it.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedReply {
    pub model_id: String,
    pub phase: LlmPhase,
    pub job: Job,
    pub round: u8,
    pub response_json: Option<String>,
}

/// §11.5: every reply the run recorded, in the order it wrote them; replay re-reads the
/// answer from here instead of the derived tables.
pub async fn load_replies(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Vec<RecordedReply>, ConvergeError> {
    let rows = sqlx::query(
        "SELECT model_id, phase, job, round, response_json FROM llm_requests WHERE run_id = ?1 \
         ORDER BY rowid",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    rows.iter()
        .map(|row| {
            Ok(RecordedReply {
                model_id: text(row, "model_id")?,
                phase: from_name(&text(row, "phase")?)?,
                job: job_from_name(&text(row, "job")?)?,
                round: u8::try_from(integer(row, "round")?).map_err(storage_error)?,
                response_json: optional_text(row, "response_json")?,
            })
        })
        .collect()
}

/// A stored `llm_requests` row, in the order the rows were written.
#[derive(Debug, PartialEq)]
pub struct LlmRequestRow {
    pub model_id: String,
    pub idempotency_key: String,
    pub status: RequestStatus,
    pub request_json: String,
    pub response_json: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub latency_ms: Option<u64>,
}

pub async fn load_llm_requests(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Vec<LlmRequestRow>, ConvergeError> {
    let rows = sqlx::query(
        "SELECT model_id, idempotency_key, status, request_json, response_json, input_tokens, \
         output_tokens, latency_ms FROM llm_requests WHERE run_id = ?1 ORDER BY rowid",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    rows.iter()
        .map(|row| {
            Ok(LlmRequestRow {
                model_id: text(row, "model_id")?,
                idempotency_key: text(row, "idempotency_key")?,
                status: from_name(&text(row, "status")?)?,
                request_json: text(row, "request_json")?,
                response_json: optional_text(row, "response_json")?,
                input_tokens: optional_integer(row, "input_tokens")?.map(|tokens| tokens as u64),
                output_tokens: optional_integer(row, "output_tokens")?.map(|tokens| tokens as u64),
                latency_ms: optional_integer(row, "latency_ms")?.map(|latency| latency as u64),
            })
        })
        .collect()
}

/// §7.2: recorded dispatches and token spending with the default legacy fallback estimator.
pub async fn spent(pool: &SqlitePool, run_id: Uuid) -> Result<Spending, ConvergeError> {
    spent_with_estimator(pool, run_id, &ConservativeByteEstimator).await
}

/// §7.2 / E4: estimates for new replies are frozen when written. The estimator here is only
/// needed for historical rows that predate dispatch and usage accounting.
pub async fn spent_with_estimator(
    pool: &SqlitePool,
    run_id: Uuid,
    estimator: &dyn TokenEstimator,
) -> Result<Spending, ConvergeError> {
    Ok(read_usage(pool, run_id, estimator).await?.spent)
}

pub(crate) async fn token_usage(
    pool: &SqlitePool,
    run_id: Uuid,
    estimator: &dyn TokenEstimator,
) -> Result<Option<(u64, u64)>, ConvergeError> {
    let usage = read_usage(pool, run_id, estimator).await?;
    Ok(usage.counted.then_some((usage.input, usage.output)))
}

#[derive(Default)]
struct Usage {
    spent: Spending,
    input: u64,
    output: u64,
    counted: bool,
}

async fn read_usage<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
    run_id: Uuid,
    estimator: &dyn TokenEstimator,
) -> Result<Usage, ConvergeError> {
    let rows = sqlx::query(
        "SELECT COALESCE(attempts, 1) AS dispatches, \
         COALESCE(input_tokens, estimated_input_tokens) AS input, \
         COALESCE(output_tokens, estimated_output_tokens) AS output, \
         estimated_input_tokens IS NOT NULL OR estimated_output_tokens IS NOT NULL AS estimated, \
         CASE WHEN attempts IS NULL AND status = ?2 AND input_tokens IS NULL AND output_tokens IS NULL \
              THEN COALESCE(response_json, '') END AS legacy_response \
         FROM llm_requests WHERE run_id = ?1",
    )
    .bind(run_id.to_string())
    .bind(name(&RequestStatus::Success)?)
    .fetch_all(executor)
    .await
    .map_err(storage_error)?;
    let mut usage = Usage::default();
    for row in &rows {
        let dispatches = u32::try_from(integer(row, "dispatches")?).map_err(storage_error)?;
        usage.spent.requests = usage.spent.requests.saturating_add(dispatches);
        let input = super::token(row, "input")?;
        let legacy = optional_text(row, "legacy_response")?;
        let output = super::token(row, "output")?.or_else(|| {
            legacy
                .as_deref()
                .map(|response| estimator.estimate(response))
        });
        if legacy.is_some() || integer(row, "estimated")? != 0 {
            usage.spent.unreported = usage.spent.unreported.saturating_add(1);
        }
        usage.counted |= input.is_some() || output.is_some();
        usage.input = usage.input.saturating_add(input.unwrap_or(0));
        usage.output = usage.output.saturating_add(output.unwrap_or(0));
    }
    usage.spent.tokens = usage.input.saturating_add(usage.output);
    Ok(usage)
}
