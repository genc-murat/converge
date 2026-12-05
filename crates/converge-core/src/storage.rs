//! SQLite persistence: connection setup, migrations and the task/run/candidate
//! repository (DESIGN §11.1, §11.3, §11.4).
//!
//! The schema lives in `migrations/` at the repository root (§6.1) and is embedded
//! into the binary by `sqlx::migrate!` (§11.3); [`open`] applies the §11.4 pragmas
//! and runs every pending migration. Writes follow the §11.3 transaction boundary:
//! one round is written in a single transaction ([`save_round`]), so a crash leaves
//! either the whole round or none of it.
//!
//! The engine's snapshots are stored as the JSON text it hands over (§11.1);
//! `runs.code_version` is this binary's version (§11.5).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use converge_models::{
    Candidate, ConsensusResult, ConvergeError, Evaluation, ReviewSession, RunState, RunStatus,
    Task, TerminationReason, TokenUsage,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
};
use sqlx::{Row, SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::budget::{Spending, est_tokens};
use crate::text::{from_name, name};

/// The DDL in `migrations/`, checked and embedded at build time (§11.3).
static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Opens `path` (creating the file when it is missing), applies the §11.4 pragmas
/// and runs every pending migration.
pub async fn open(path: impl AsRef<Path>) -> Result<SqlitePool, ConvergeError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_millis(5_000))
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .map_err(storage_error)?;
    MIGRATOR.run(&pool).await.map_err(storage_error)?;
    Ok(pool)
}

/// §10 rule 20: with persistence off a run still writes its §11.3 audit trail, so it gets
/// an in-memory database on a single connection — every query sees the same one and nothing
/// is left on disk.
pub async fn open_memory() -> Result<SqlitePool, ConvergeError> {
    let options = SqliteConnectOptions::new()
        .in_memory(true)
        .journal_mode(SqliteJournalMode::Memory)
        .synchronous(SqliteSynchronous::Off)
        .busy_timeout(Duration::from_millis(5_000))
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(storage_error)?;
    MIGRATOR.run(&pool).await.map_err(storage_error)?;
    Ok(pool)
}

/// §12.4: the graceful-shutdown WAL checkpoint — folds the write-ahead log into the database
/// file, so an interrupted run leaves one consistent file for the next reader.
pub async fn checkpoint(pool: &SqlitePool) -> Result<(), ConvergeError> {
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await
        .map_err(storage_error)?;
    Ok(())
}

/// A run about to start: the `runs` row minus what the schema defaults (§11.1).
#[derive(Debug, Clone)]
pub struct NewRun<'a> {
    pub run_id: Uuid,
    pub task: &'a Task,
    pub profile_snapshot: &'a str,
    pub config_snapshot: &'a str,
    pub prompt_template_version: &'a str,
    pub prompt_template_snapshot: &'a str,
    pub rubric_snapshot: &'a str,
    pub seed: u64,
    pub temperature: f32,
    pub config_hash: &'a str,
    pub started_at: DateTime<Utc>,
}

pub async fn insert_task(pool: &SqlitePool, task: &Task) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO tasks (id, prompt, task_type, strategy, consensus_mode, budget, constraints, \
         expected_output, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )
    .bind(task.id.to_string())
    .bind(&task.prompt)
    .bind(name(&task.task_type)?)
    .bind(name(&task.strategy)?)
    .bind(name(&task.consensus_mode)?)
    .bind(task.budget.as_ref().map(json).transpose()?)
    .bind(json(&task.constraints)?)
    .bind(&task.expected_output)
    .bind(task.created_at.to_rfc3339())
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(())
}

pub async fn load_task(pool: &SqlitePool, id: Uuid) -> Result<Option<Task>, ConvergeError> {
    let row = sqlx::query(
        "SELECT id, prompt, task_type, strategy, consensus_mode, budget, constraints, \
         expected_output, created_at FROM tasks WHERE id = ?1",
    )
    .bind(id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?;
    row.map(|row| task_from_row(&row)).transpose()
}

/// Inserts the run with `status = running` and `current_round = 1` (§11.1).
pub async fn insert_run(pool: &SqlitePool, run: &NewRun<'_>) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO runs (id, task_id, status, current_round, strategy, consensus_mode, \
         profile_snapshot, config_snapshot, prompt_template_version, prompt_template_snapshot, \
         rubric_snapshot, seed, temperature, config_hash, code_version, started_at) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )
    .bind(run.run_id.to_string())
    .bind(run.task.id.to_string())
    .bind(name(&RunStatus::Running)?)
    .bind(name(&run.task.strategy)?)
    .bind(name(&run.task.consensus_mode)?)
    .bind(run.profile_snapshot)
    .bind(run.config_snapshot)
    .bind(run.prompt_template_version)
    .bind(run.prompt_template_snapshot)
    .bind(run.rubric_snapshot)
    .bind(run.seed as i64)
    .bind(f64::from(run.temperature))
    .bind(run.config_hash)
    .bind(crate::CODE_VERSION)
    .bind(run.started_at.to_rfc3339())
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(())
}

pub async fn load_run(pool: &SqlitePool, id: Uuid) -> Result<Option<RunState>, ConvergeError> {
    let row = sqlx::query("SELECT id, status, termination, current_round FROM runs WHERE id = ?1")
        .bind(id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(storage_error)?;
    row.map(|row| run_from_row(&row)).transpose()
}

/// §11.1: one row of the run history — the `runs` row plus its task's prompt, the record a
/// reader needs before asking for the run's result.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub id: Uuid,
    pub task_id: Uuid,
    pub status: RunStatus,
    pub current_round: u8,
    pub termination: Option<TerminationReason>,
    pub prompt: String,
    pub started_at: DateTime<Utc>,
}

const SUMMARY_COLUMNS: &str = "SELECT r.id, r.task_id, r.status, r.current_round, r.termination, \
     t.prompt, r.started_at FROM runs r JOIN tasks t ON t.id = r.task_id";

/// §11.1: the recorded runs, newest first — the history `converge runs list` prints.
pub async fn recent_runs(pool: &SqlitePool, limit: i64) -> Result<Vec<RunSummary>, ConvergeError> {
    let rows = sqlx::query(&format!(
        "{SUMMARY_COLUMNS} ORDER BY r.started_at DESC LIMIT ?1"
    ))
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    rows.iter().map(summary_from_row).collect()
}

/// §11.1: one run's history row, or `None` when the database has no such run.
pub async fn load_summary(
    pool: &SqlitePool,
    id: Uuid,
) -> Result<Option<RunSummary>, ConvergeError> {
    let row = sqlx::query(&format!("{SUMMARY_COLUMNS} WHERE r.id = ?1"))
        .bind(id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(storage_error)?;
    row.as_ref().map(summary_from_row).transpose()
}

/// End-of-round write (§11.1): the round's candidates and the `runs` checkpoint in
/// one transaction, so a crash never persists half a round (§11.3). A run that
/// `runs cancel` marked `cancelled` keeps that status: the checkpoint writes the
/// candidates but leaves the row's `status`, `current_round` and `termination`
/// alone, so it can never move a cancelled run back to `running` (§9).
pub async fn save_round(
    pool: &SqlitePool,
    state: &RunState,
    candidates: &[Candidate],
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    for candidate in candidates {
        insert_candidate(&mut transaction, candidate).await?;
    }
    // §9: a cancelled run stays cancelled — the checkpoint is not the writer that owns the
    // status once `runs cancel` flipped it, so it never moves the row back to `running`.
    sqlx::query(
        "UPDATE runs SET status = ?1, current_round = ?2, termination = ?3 \
         WHERE id = ?4 AND status <> ?5",
    )
    .bind(name(&state.status)?)
    .bind(i64::from(state.current_round))
    .bind(match state.termination {
        Some(reason) => Some(name(&reason)?),
        None => None,
    })
    .bind(state.run_id.to_string())
    .bind(name(&RunStatus::Cancelled)?)
    .execute(&mut *transaction)
    .await
    .map_err(storage_error)?;
    transaction.commit().await.map_err(storage_error)
}

/// §7.7/§11.4: a resumed run re-runs the round its checkpoint names. A timeout or a crash can
/// leave that round half-written, so its rows go before the round is regenerated: otherwise
/// the new answers sit beside the old ones and replay reads the old sessions against the new
/// replies. `llm_requests` stays — its recorded answers keep the re-run from spending again.
pub async fn discard_round(
    pool: &SqlitePool,
    run_id: Uuid,
    round: u8,
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    for table in ["evaluations", "review_sessions", "candidates"] {
        sqlx::query(&format!(
            "DELETE FROM {table} WHERE run_id = ?1 AND round = ?2"
        ))
        .bind(run_id.to_string())
        .bind(i64::from(round))
        .execute(&mut *transaction)
        .await
        .map_err(storage_error)?;
    }
    transaction.commit().await.map_err(storage_error)
}

/// §7.4/§11.3: the candidates a round produces after its generation — a revision and a
/// synthesis — land on their own; the round's checkpoint already holds its generated set.
pub async fn save_candidates(
    pool: &SqlitePool,
    candidates: &[Candidate],
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    for candidate in candidates {
        insert_candidate(&mut transaction, candidate).await?;
    }
    transaction.commit().await.map_err(storage_error)
}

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
    /// A synthesis judge and its repair (§4.7.1, §8.4).
    Judge,
}

impl Job {
    /// The stored and keyed name of the job; `job_from_name` is its only inverse.
    pub fn name(self) -> &'static str {
        match self {
            Job::Round => "round",
            Job::Judge => "judge",
        }
    }

    /// §11.1: the phase a job's own answer is recorded in — a round reviewer's in `review`, a
    /// synthesis judge's in `synthesis`; both repairs answer in `format_repair` (§8.4). The
    /// mapping lives here so no call site can pair a job with the other phase.
    pub fn phase(self) -> LlmPhase {
        match self {
            Job::Round => LlmPhase::Review,
            Job::Judge => LlmPhase::Synthesis,
        }
    }
}

fn job_from_name(value: &str) -> Result<Job, ConvergeError> {
    match value {
        "round" => Ok(Job::Round),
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
    sqlx::query(
        "INSERT INTO llm_requests (id, run_id, phase, round, model_id, candidate_id, reviewer_id, \
         idempotency_key, request_json, response_json, input_tokens, output_tokens, latency_ms, \
         status, created_at, job) \
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) \
         ON CONFLICT(run_id, idempotency_key) DO UPDATE SET \
         response_json = excluded.response_json, input_tokens = excluded.input_tokens, \
         output_tokens = excluded.output_tokens, latency_ms = excluded.latency_ms, \
         status = excluded.status",
    )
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
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(())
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
                round: integer(row, "round")? as u8,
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

/// One §11.2 `run_events` row; the table is append-only.
pub struct RunEvent<'a> {
    pub run_id: Uuid,
    pub round: Option<u8>,
    pub kind: &'a str,
    pub payload: &'a str,
    pub created_at: DateTime<Utc>,
}

pub async fn append_event(pool: &SqlitePool, event: &RunEvent<'_>) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO run_events (run_id, round, kind, payload, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(event.run_id.to_string())
    .bind(event.round.map(i64::from))
    .bind(event.kind)
    .bind(event.payload)
    .bind(event.created_at.to_rfc3339())
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(())
}

/// §11.5: the snapshot inputs replay checks before it reads anything else.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayInputs {
    pub task_id: Uuid,
    pub code_version: String,
    pub config_snapshot: String,
    pub rubric_snapshot: String,
    pub prompt_template_version: String,
    pub prompt_template_snapshot: String,
    pub profile_snapshot: String,
}

impl ReplayInputs {
    /// §11.5 rule 2: the first snapshot a replay cannot do without, by its stored name. The
    /// columns are `NOT NULL`, so an empty value is the only way one can be missing.
    pub fn missing(&self) -> Option<&'static str> {
        [
            ("config_snapshot", &self.config_snapshot),
            ("rubric_snapshot", &self.rubric_snapshot),
            ("prompt_template_version", &self.prompt_template_version),
            ("prompt_template_snapshot", &self.prompt_template_snapshot),
            ("profile_snapshot", &self.profile_snapshot),
            ("code_version", &self.code_version),
        ]
        .into_iter()
        .find(|(_, value)| value.is_empty())
        .map(|(name, _)| name)
    }
}

/// The snapshots and versions a run recorded (§11.5), or `None` when it does not exist.
pub async fn load_replay_inputs(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Option<ReplayInputs>, ConvergeError> {
    let row = sqlx::query(
        "SELECT task_id, code_version, config_snapshot, rubric_snapshot, \
         prompt_template_version, prompt_template_snapshot, profile_snapshot \
         FROM runs WHERE id = ?1",
    )
    .bind(run_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?;
    row.map(|row| {
        Ok(ReplayInputs {
            task_id: parse_id(&text(&row, "task_id")?)?,
            code_version: text(&row, "code_version")?,
            config_snapshot: text(&row, "config_snapshot")?,
            rubric_snapshot: text(&row, "rubric_snapshot")?,
            prompt_template_version: text(&row, "prompt_template_version")?,
            prompt_template_snapshot: text(&row, "prompt_template_snapshot")?,
            profile_snapshot: text(&row, "profile_snapshot")?,
        })
    })
    .transpose()
}

/// A stored `run_events` row, oldest first.
#[derive(Debug, PartialEq)]
pub struct EventRow {
    pub round: Option<u8>,
    pub kind: String,
    pub payload: String,
}

pub async fn load_events(pool: &SqlitePool, run_id: Uuid) -> Result<Vec<EventRow>, ConvergeError> {
    let rows =
        sqlx::query("SELECT round, kind, payload FROM run_events WHERE run_id = ?1 ORDER BY id")
            .bind(run_id.to_string())
            .fetch_all(pool)
            .await
            .map_err(storage_error)?;
    rows.iter()
        .map(|row| {
            Ok(EventRow {
                round: optional_integer(row, "round")?.map(|round| round as u8),
                kind: text(row, "kind")?,
                payload: text(row, "payload")?,
            })
        })
        .collect()
}

/// Marks a run `failed` for an infrastructure reason (§12.1). The termination stays
/// empty on purpose: no phase decided the outcome, so the cause is the `run_failed`
/// event and the returned error, not a `TerminationReason`. The round checkpoint is
/// left where the last completed round put it.
/// §9 `runs cancel`: the one column the command writes, with the run's data untouched. A
/// finished run keeps its status, so `false` says nothing was running to cancel.
pub async fn cancel_run(pool: &SqlitePool, run_id: Uuid) -> Result<bool, ConvergeError> {
    let affected = sqlx::query("UPDATE runs SET status = ?1 WHERE id = ?2 AND status IN (?3, ?4)")
        .bind(name(&RunStatus::Cancelled)?)
        .bind(run_id.to_string())
        .bind(name(&RunStatus::Pending)?)
        .bind(name(&RunStatus::Running)?)
        .execute(pool)
        .await
        .map_err(storage_error)?
        .rows_affected();
    Ok(affected > 0)
}

/// §7.2: what the run's recorded requests add up to. A request the quorum cancelled was
/// never charged (§3.6), so those rows are left out. One query reads the run's rows and the
/// sum is folded here: a reply that carried no usage is counted with `budget::est_tokens`
/// applied to its own bytes, so the estimate has a single copy and the token ceiling cannot
/// be slipped past by a provider that leaves the counters out.
pub async fn spent(pool: &SqlitePool, run_id: Uuid) -> Result<Spending, ConvergeError> {
    let rows = sqlx::query(
        "SELECT COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) AS tokens, \
         input_tokens IS NULL AND output_tokens IS NULL AS unreported, \
         LENGTH(CAST(COALESCE(response_json, '') AS BLOB)) AS bytes \
         FROM llm_requests WHERE run_id = ?1 AND status <> ?2",
    )
    .bind(run_id.to_string())
    .bind(name(&RequestStatus::Cancelled)?)
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    let mut spent = Spending::default();
    for row in &rows {
        spent.requests = spent.requests.saturating_add(1);
        let unreported = integer(row, "unreported")? != 0;
        let tokens = if unreported {
            spent.unreported = spent.unreported.saturating_add(1);
            est_tokens(u64::try_from(integer(row, "bytes")?).unwrap_or(u64::MAX))
        } else {
            u64::try_from(integer(row, "tokens")?).unwrap_or(u64::MAX)
        };
        spent.tokens = spent.tokens.saturating_add(tokens);
    }
    Ok(spent)
}

pub async fn fail_run(pool: &SqlitePool, run_id: Uuid) -> Result<(), ConvergeError> {
    let affected = sqlx::query("UPDATE runs SET status = ?1, termination = NULL WHERE id = ?2")
        .bind(name(&RunStatus::Failed)?)
        .bind(run_id.to_string())
        .execute(pool)
        .await
        .map_err(storage_error)?
        .rows_affected();
    if affected == 0 {
        return Err(storage_error(format!("run {run_id} not found")));
    }
    Ok(())
}

/// Writes the run's `results` row (§11.1) from the consensus result. `run_id` is the
/// primary key, so a second write of the same run replaces the result fields instead
/// of failing; `created_at` keeps the first write's time.
pub async fn save_result(pool: &SqlitePool, result: &ConsensusResult) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO results (run_id, answer, final_candidate_id, final_source, \
         confidence_band, confidence_signal, consensus_score, quality_score, rater_agreement, \
         answer_agreement, selected_candidates, unresolved_issues, rounds, termination, flags, \
         validation, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
         ?14, ?15, ?16, ?17) \
         ON CONFLICT(run_id) DO UPDATE SET answer = ?2, final_candidate_id = ?3, \
         final_source = ?4, confidence_band = ?5, confidence_signal = ?6, consensus_score = ?7, \
         quality_score = ?8, rater_agreement = ?9, answer_agreement = ?10, \
         selected_candidates = ?11, unresolved_issues = ?12, rounds = ?13, termination = ?14, \
         flags = ?15, validation = ?16",
    )
    .bind(result.run_id.to_string())
    .bind(&result.answer)
    .bind(result.final_candidate_id.to_string())
    .bind(name(&result.final_source)?)
    .bind(name(&result.confidence_band)?)
    .bind(result.confidence_signal)
    .bind(result.consensus_score)
    .bind(result.quality_score)
    .bind(result.rater_agreement)
    .bind(result.answer_agreement)
    .bind(json(&result.selected_candidates)?)
    .bind(json(&result.unresolved_issues)?)
    .bind(i64::from(result.rounds))
    .bind(name(&result.termination)?)
    .bind(json(&result.flags)?)
    .bind(json(&result.validation)?)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(())
}

/// The run's `results` row (§11.1), or `None` while the run has no final result.
pub async fn load_result(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Option<ConsensusResult>, ConvergeError> {
    let row = sqlx::query(
        "SELECT run_id, answer, final_candidate_id, final_source, confidence_band, \
         confidence_signal, consensus_score, quality_score, rater_agreement, answer_agreement, \
         selected_candidates, unresolved_issues, rounds, termination, flags, validation, \
         created_at FROM results WHERE run_id = ?1",
    )
    .bind(run_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?;
    row.map(|row| result_from_row(&row)).transpose()
}

fn result_from_row(row: &SqliteRow) -> Result<ConsensusResult, ConvergeError> {
    Ok(ConsensusResult {
        run_id: parse_id(&text(row, "run_id")?)?,
        answer: text(row, "answer")?,
        final_candidate_id: parse_id(&text(row, "final_candidate_id")?)?,
        final_source: from_name(&text(row, "final_source")?)?,
        confidence_band: from_name(&text(row, "confidence_band")?)?,
        confidence_signal: row.try_get("confidence_signal").map_err(storage_error)?,
        consensus_score: row.try_get("consensus_score").map_err(storage_error)?,
        quality_score: row.try_get("quality_score").map_err(storage_error)?,
        rater_agreement: row.try_get("rater_agreement").map_err(storage_error)?,
        answer_agreement: row.try_get("answer_agreement").map_err(storage_error)?,
        rounds: u8::try_from(integer(row, "rounds")?).map_err(storage_error)?,
        selected_candidates: from_json(&text(row, "selected_candidates")?)?,
        unresolved_issues: from_json(&text(row, "unresolved_issues")?)?,
        flags: from_json(&text(row, "flags")?)?,
        termination: from_name(&text(row, "termination")?)?,
        validation: from_json(&text(row, "validation")?)?,
    })
}

/// §7.8/§11.1: each candidate's `ValidationStatus`, written once the checks have run. Replay
/// reads `V` and the Code `answer_agreement` clustering back from this record.
pub async fn save_validations(
    pool: &SqlitePool,
    candidates: &[Candidate],
) -> Result<(), ConvergeError> {
    for candidate in candidates {
        let validation = candidate.validation.as_ref().map(json).transpose()?;
        sqlx::query("UPDATE candidates SET validation = ?1 WHERE id = ?2")
            .bind(validation)
            .bind(candidate.id.to_string())
            .execute(pool)
            .await
            .map_err(storage_error)?;
    }
    Ok(())
}

/// The run's candidates by round, then in the order they were written (`rowid`):
/// the engine writes each round deterministically, so replay sees the same
/// sequence (§11.1).
pub async fn load_candidates(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Vec<Candidate>, ConvergeError> {
    let rows = sqlx::query(
        "SELECT id, run_id, round, model_id, parent_id, kind, content, truncated, finish_reason, \
         validation, input_tokens, output_tokens, latency_ms, created_at FROM candidates \
         WHERE run_id = ?1 ORDER BY round, rowid",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    rows.iter().map(candidate_from_row).collect()
}

async fn insert_candidate(
    connection: &mut SqliteConnection,
    candidate: &Candidate,
) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO candidates (id, run_id, round, model_id, parent_id, kind, content, truncated, \
         finish_reason, validation, input_tokens, output_tokens, latency_ms, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )
    .bind(candidate.id.to_string())
    .bind(candidate.run_id.to_string())
    .bind(i64::from(candidate.round))
    .bind(&candidate.model_id)
    .bind(candidate.parent_id.map(|parent| parent.to_string()))
    .bind(name(&candidate.kind)?)
    .bind(&candidate.content)
    .bind(candidate.truncated)
    .bind(name(&candidate.finish_reason)?)
    .bind(candidate.validation.as_ref().map(json).transpose()?)
    .bind(
        candidate
            .token_usage
            .input_tokens
            .map(|tokens| tokens as i64),
    )
    .bind(
        candidate
            .token_usage
            .output_tokens
            .map(|tokens| tokens as i64),
    )
    .bind(candidate.latency_ms as i64)
    .bind(candidate.created_at.to_rfc3339())
    .execute(&mut *connection)
    .await
    .map_err(storage_error)?;
    Ok(())
}

/// §7.5/§11.3: each session row and the evaluations that belong to it land in one
/// transaction, so a stored session never carries half a score list. §11.1's
/// `UNIQUE(run_id, round, candidate_id, reviewer_id)` rejects a second score of the same
/// candidate by the same reviewer instead of overwriting the first.
pub async fn save_review_sessions(
    pool: &SqlitePool,
    sessions: &[ReviewSession],
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    for session in sessions {
        insert_session(&mut transaction, session).await?;
    }
    transaction.commit().await.map_err(storage_error)
}

/// One session row and the evaluations that belong to it. A score list has no write of
/// its own, so the caller's transaction always covers the whole unit.
async fn insert_session(
    connection: &mut SqliteConnection,
    session: &ReviewSession,
) -> Result<(), ConvergeError> {
    sqlx::query(
        "INSERT INTO review_sessions (id, run_id, round, reviewer_id, visible_candidates, \
         ranking, confidence, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(session.id.to_string())
    .bind(session.run_id.to_string())
    .bind(i64::from(session.round))
    .bind(&session.reviewer_id)
    .bind(json(&session.visible_candidates)?)
    .bind(json(&session.ranking)?)
    .bind(session.confidence)
    .bind(session.created_at.to_rfc3339())
    .execute(&mut *connection)
    .await
    .map_err(storage_error)?;
    for evaluation in &session.evaluations {
        sqlx::query(
            "INSERT INTO evaluations (id, run_id, round, candidate_id, reviewer_id, correctness, \
             completeness, reasoning, practicality, weighted_score, confidence) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(evaluation.id.to_string())
        .bind(evaluation.run_id.to_string())
        .bind(i64::from(evaluation.round))
        .bind(evaluation.candidate_id.to_string())
        .bind(&evaluation.reviewer_id)
        .bind(i64::from(evaluation.correctness))
        .bind(i64::from(evaluation.completeness))
        .bind(i64::from(evaluation.reasoning))
        .bind(i64::from(evaluation.practicality))
        .bind(evaluation.weighted_score)
        .bind(evaluation.confidence)
        .execute(&mut *connection)
        .await
        .map_err(storage_error)?;
    }
    Ok(())
}

/// The run's review sessions by round and write order, each with its evaluations in the
/// order they were written. §11.1 links a score to its session through
/// `(run_id, round, reviewer_id)`, so both sides are read in one query each and paired
/// here instead of once per session.
pub async fn load_review_sessions(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Vec<ReviewSession>, ConvergeError> {
    let sessions = sqlx::query(
        "SELECT id, run_id, round, reviewer_id, visible_candidates, ranking, confidence, \
         created_at FROM review_sessions WHERE run_id = ?1 ORDER BY round, rowid",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    let evaluations = sqlx::query(
        "SELECT id, run_id, round, candidate_id, reviewer_id, correctness, completeness, \
         reasoning, practicality, weighted_score, confidence FROM evaluations \
         WHERE run_id = ?1 ORDER BY rowid",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;

    let mut by_session: BTreeMap<(u8, String), Vec<Evaluation>> = BTreeMap::new();
    for row in &evaluations {
        let evaluation = evaluation_from_row(row)?;
        by_session
            .entry((evaluation.round, evaluation.reviewer_id.clone()))
            .or_default()
            .push(evaluation);
    }
    sessions
        .iter()
        .map(|row| {
            let session = session_from_row(row)?;
            // §4.5: a round can hold two sessions for one reviewer (the pass and its
            // re-eval). A score belongs to the session that actually showed the candidate,
            // so the left-over rows go to the later session instead of all to the first.
            let pending = by_session
                .entry((session.round, session.reviewer_id.clone()))
                .or_default();
            let (mine, rest): (Vec<Evaluation>, Vec<Evaluation>) =
                std::mem::take(pending).into_iter().partition(|evaluation| {
                    session
                        .visible_candidates
                        .contains(&evaluation.candidate_id)
                });
            *pending = rest;
            Ok(ReviewSession {
                evaluations: mine,
                ..session
            })
        })
        .collect()
}

fn session_from_row(row: &SqliteRow) -> Result<ReviewSession, ConvergeError> {
    Ok(ReviewSession {
        id: parse_id(&text(row, "id")?)?,
        run_id: parse_id(&text(row, "run_id")?)?,
        round: integer(row, "round")? as u8,
        reviewer_id: text(row, "reviewer_id")?,
        visible_candidates: from_json(&text(row, "visible_candidates")?)?,
        ranking: from_json(&text(row, "ranking")?)?,
        evaluations: Vec::new(),
        confidence: row.try_get("confidence").map_err(storage_error)?,
        created_at: parse_time(&text(row, "created_at")?)?,
    })
}

fn evaluation_from_row(row: &SqliteRow) -> Result<Evaluation, ConvergeError> {
    Ok(Evaluation {
        id: parse_id(&text(row, "id")?)?,
        run_id: parse_id(&text(row, "run_id")?)?,
        round: integer(row, "round")? as u8,
        candidate_id: parse_id(&text(row, "candidate_id")?)?,
        reviewer_id: text(row, "reviewer_id")?,
        correctness: integer(row, "correctness")? as u8,
        completeness: integer(row, "completeness")? as u8,
        reasoning: integer(row, "reasoning")? as u8,
        practicality: integer(row, "practicality")? as u8,
        weighted_score: row.try_get("weighted_score").map_err(storage_error)?,
        confidence: row.try_get("confidence").map_err(storage_error)?,
    })
}

fn task_from_row(row: &SqliteRow) -> Result<Task, ConvergeError> {
    Ok(Task {
        id: parse_id(&text(row, "id")?)?,
        prompt: text(row, "prompt")?,
        task_type: from_name(&text(row, "task_type")?)?,
        strategy: from_name(&text(row, "strategy")?)?,
        consensus_mode: from_name(&text(row, "consensus_mode")?)?,
        budget: optional_json(row, "budget")?,
        constraints: from_json(&text(row, "constraints")?)?,
        expected_output: row.try_get("expected_output").map_err(storage_error)?,
        created_at: parse_time(&text(row, "created_at")?)?,
    })
}

fn run_from_row(row: &SqliteRow) -> Result<RunState, ConvergeError> {
    Ok(RunState {
        run_id: parse_id(&text(row, "id")?)?,
        status: from_name(&text(row, "status")?)?,
        termination: row
            .try_get::<Option<String>, _>("termination")
            .map_err(storage_error)?
            .map(|reason| from_name(&reason))
            .transpose()?,
        current_round: integer(row, "current_round")? as u8,
    })
}

fn summary_from_row(row: &SqliteRow) -> Result<RunSummary, ConvergeError> {
    Ok(RunSummary {
        id: parse_id(&text(row, "id")?)?,
        task_id: parse_id(&text(row, "task_id")?)?,
        status: from_name(&text(row, "status")?)?,
        current_round: integer(row, "current_round")? as u8,
        termination: optional_text(row, "termination")?
            .map(|reason| from_name(&reason))
            .transpose()?,
        prompt: text(row, "prompt")?,
        started_at: parse_time(&text(row, "started_at")?)?,
    })
}

fn candidate_from_row(row: &SqliteRow) -> Result<Candidate, ConvergeError> {
    Ok(Candidate {
        id: parse_id(&text(row, "id")?)?,
        run_id: parse_id(&text(row, "run_id")?)?,
        round: integer(row, "round")? as u8,
        model_id: text(row, "model_id")?,
        parent_id: row
            .try_get::<Option<String>, _>("parent_id")
            .map_err(storage_error)?
            .map(|parent| parse_id(&parent))
            .transpose()?,
        kind: from_name(&text(row, "kind")?)?,
        content: text(row, "content")?,
        truncated: row.try_get("truncated").map_err(storage_error)?,
        finish_reason: from_name(&text(row, "finish_reason")?)?,
        validation: optional_json(row, "validation")?,
        token_usage: TokenUsage {
            input_tokens: token(row, "input_tokens")?,
            output_tokens: token(row, "output_tokens")?,
        },
        latency_ms: integer(row, "latency_ms")? as u64,
        created_at: parse_time(&text(row, "created_at")?)?,
    })
}

fn storage_error(error: impl std::fmt::Display) -> ConvergeError {
    ConvergeError::Storage(error.to_string())
}

fn json(value: &impl Serialize) -> Result<String, ConvergeError> {
    serde_json::to_string(value).map_err(storage_error)
}

fn from_json<T: DeserializeOwned>(text: &str) -> Result<T, ConvergeError> {
    serde_json::from_str(text).map_err(storage_error)
}

fn optional_json<T: DeserializeOwned>(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<T>, ConvergeError> {
    row.try_get::<Option<String>, _>(column)
        .map_err(storage_error)?
        .map(|text| from_json(&text))
        .transpose()
}

fn text(row: &SqliteRow, column: &str) -> Result<String, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

fn integer(row: &SqliteRow, column: &str) -> Result<i64, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

fn optional_text(row: &SqliteRow, column: &str) -> Result<Option<String>, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

fn optional_integer(row: &SqliteRow, column: &str) -> Result<Option<i64>, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

fn token(row: &SqliteRow, column: &str) -> Result<Option<u64>, ConvergeError> {
    Ok(row
        .try_get::<Option<i64>, _>(column)
        .map_err(storage_error)?
        .map(|tokens| tokens as u64))
}

fn parse_id(text: &str) -> Result<Uuid, ConvergeError> {
    Uuid::parse_str(text).map_err(storage_error)
}

fn parse_time(text: &str) -> Result<DateTime<Utc>, ConvergeError> {
    DateTime::parse_from_rfc3339(text)
        .map(|time| time.with_timezone(&Utc))
        .map_err(storage_error)
}

/// Test support: removes a temporary database together with the `-wal`/`-shm` sidecars
/// SQLite keeps beside it, so a test leaves nothing in the temp directory.
#[cfg(test)]
pub(crate) fn remove_database(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{
        BudgetOverrides, CandidateKind, ConfidenceBand, ConsensusMode, FinalSource, FinishReason,
        Flag, RankGroup, Strategy, TaskType, TerminationReason, ValidationState, ValidationStatus,
    };
    use std::path::PathBuf;

    /// §12.4: the graceful-shutdown checkpoint leaves the file readable — the rows are still
    /// there after the WAL is folded into it.
    #[tokio::test]
    async fn the_checkpoint_keeps_every_row() {
        let path = std::env::temp_dir().join(format!(
            "converge-checkpoint-{}-{:?}.db",
            std::process::id(),
            std::thread::current().id()
        ));
        let pool = open(&path).await.unwrap();
        let task = Task::new("Summarize the incident report");
        let run_id = Uuid::new_v4();
        insert_task(&pool, &task).await.unwrap();
        insert_run(
            &pool,
            &NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 1,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();

        checkpoint(&pool).await.unwrap();
        assert!(load_run(&pool, run_id).await.unwrap().is_some());
        assert!(load_task(&pool, task.id).await.unwrap().is_some());

        pool.close().await;
        remove_database(&path);
    }

    /// §11.1/§11.4: every documented column exists and the pragmas hold.
    #[tokio::test]
    async fn migrations_create_the_documented_schema_with_the_documented_pragmas() {
        // Each table with its columns in declaration order (§11.1).
        const TABLES: [(&str, &str); 8] = [
            (
                "tasks",
                "id prompt task_type strategy consensus_mode budget constraints \
                 expected_output created_at",
            ),
            (
                "runs",
                "id task_id status current_round strategy consensus_mode profile_snapshot \
                 config_snapshot prompt_template_version prompt_template_snapshot \
                 rubric_snapshot seed temperature config_hash code_version started_at ended_at \
                 termination error",
            ),
            (
                "candidates",
                "id run_id round model_id parent_id kind content truncated finish_reason \
                 validation input_tokens output_tokens latency_ms created_at",
            ),
            (
                "review_sessions",
                "id run_id round reviewer_id visible_candidates ranking confidence created_at",
            ),
            (
                "evaluations",
                "id run_id round candidate_id reviewer_id correctness completeness reasoning \
                 practicality weighted_score confidence",
            ),
            ("run_events", "id run_id round kind payload created_at"),
            (
                "llm_requests",
                "id run_id phase job round model_id candidate_id reviewer_id idempotency_key \
                 request_json response_json input_tokens output_tokens latency_ms status \
                 created_at",
            ),
            (
                "results",
                "run_id answer final_candidate_id final_source confidence_band \
                 confidence_signal consensus_score quality_score rater_agreement \
                 answer_agreement selected_candidates unresolved_issues rounds termination \
                 flags validation created_at",
            ),
        ];

        let path = temp_path();
        let pool = open(&path).await.unwrap();

        for (table, columns) in TABLES {
            let found: Vec<String> =
                sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                    .bind(table)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(found.join(" "), columns, "columns of {table}");
        }

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(journal_mode, "wal");
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(synchronous, 1, "NORMAL");
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(busy_timeout, 5_000);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);

        close(pool, &path).await;
    }

    #[tokio::test]
    async fn a_task_round_trips_with_its_enums_budget_and_constraints() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();

        let mut original = Task::new("write a parser");
        original.task_type = TaskType::Code;
        original.strategy = Strategy::AllModels;
        original.consensus_mode = ConsensusMode::RankOnly;
        original.constraints = vec!["no dependencies".to_string()];
        original.expected_output = Some("a Rust module".to_string());
        original.budget = Some(BudgetOverrides {
            max_requests: Some(70),
            ..BudgetOverrides::default()
        });

        insert_task(&pool, &original).await.unwrap();
        assert_eq!(load_task(&pool, original.id).await.unwrap(), Some(original));
        assert_eq!(load_task(&pool, Uuid::new_v4()).await.unwrap(), None);

        close(pool, &path).await;
    }

    /// §11.3: one round's candidates and checkpoint land in the same transaction.
    #[tokio::test]
    async fn save_round_writes_candidates_and_the_checkpoint_together() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let task = Task::new("summarize the text");
        insert_task(&pool, &task).await.unwrap();
        let run_id = Uuid::new_v4();
        insert_run(
            &pool,
            &NewRun {
                run_id,
                task: &task,
                profile_snapshot: r#"{"profile":"generation"}"#,
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: r#"{"correctness":0.40}"#,
                seed: 42,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: Utc::now(),
            },
        )
        .await
        .unwrap();

        let started = load_run(&pool, run_id)
            .await
            .unwrap()
            .expect("run is stored");
        assert_eq!(started.status, RunStatus::Running);
        assert_eq!(started.current_round, 1);

        // §11.1/§11.5: the snapshots and settings replay reads are stored as given.
        let stored = sqlx::query(
            "SELECT task_id, strategy, consensus_mode, profile_snapshot, config_snapshot, \
             prompt_template_version, prompt_template_snapshot, rubric_snapshot, seed, \
             temperature, config_hash, code_version FROM runs WHERE id = ?1",
        )
        .bind(run_id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text(&stored, "task_id").unwrap(), task.id.to_string());
        assert_eq!(text(&stored, "strategy").unwrap(), "adaptive");
        assert_eq!(text(&stored, "consensus_mode").unwrap(), "hybrid");
        assert_eq!(
            text(&stored, "profile_snapshot").unwrap(),
            r#"{"profile":"generation"}"#
        );
        assert_eq!(text(&stored, "config_snapshot").unwrap(), "{}");
        assert_eq!(text(&stored, "prompt_template_version").unwrap(), "1");
        assert_eq!(text(&stored, "prompt_template_snapshot").unwrap(), "{}");
        assert_eq!(
            text(&stored, "rubric_snapshot").unwrap(),
            r#"{"correctness":0.40}"#
        );
        assert_eq!(integer(&stored, "seed").unwrap(), 42);
        assert_eq!(
            stored.try_get::<f64, _>("temperature").unwrap(),
            f64::from(0.2_f32)
        );
        assert_eq!(text(&stored, "config_hash").unwrap(), "sha256:0");
        assert_eq!(text(&stored, "code_version").unwrap(), crate::CODE_VERSION);
        // A task without a budget stores SQL NULL, not the JSON `null`.
        assert_eq!(load_task(&pool, task.id).await.unwrap(), Some(task.clone()));

        let first = candidate(run_id, 1, "qwen", None, 0);
        let second = candidate(run_id, 1, "gemma", Some(first.id), 1);
        let checkpoint = RunState {
            run_id,
            status: RunStatus::Completed,
            termination: Some(TerminationReason::Converged),
            current_round: 2,
        };
        save_round(&pool, &checkpoint, &[first.clone(), second.clone()])
            .await
            .unwrap();

        assert_eq!(load_run(&pool, run_id).await.unwrap(), Some(checkpoint));
        assert_eq!(
            load_candidates(&pool, run_id).await.unwrap(),
            vec![first, second]
        );

        // An unknown run violates `candidates.run_id` and writes nothing (§11.4).
        let orphan = RunState {
            run_id: Uuid::new_v4(),
            status: RunStatus::Running,
            termination: None,
            current_round: 2,
        };
        let orphan_candidate = candidate(orphan.run_id, 1, "phi", None, 0);
        assert!(
            save_round(&pool, &orphan, &[orphan_candidate])
                .await
                .is_err(),
            "the foreign key rejects a candidate without a run"
        );
        assert!(load_run(&pool, orphan.run_id).await.unwrap().is_none());

        close(pool, &path).await;
    }

    /// §7.5/§11.1: one session row, one row per evaluation. The ranking and the visible
    /// set travel as JSON text and the scores as their own rows, and the load pairs them
    /// back through `(round, reviewer_id)`.
    #[tokio::test]
    async fn a_review_session_round_trips_with_one_row_per_evaluation() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let run_id = seed_run(&pool).await;
        let first = candidate(run_id, 1, "qwen", None, 0);
        let second = candidate(run_id, 1, "gemma", None, 1);
        save_round(
            &pool,
            &RunState {
                run_id,
                status: RunStatus::Running,
                termination: None,
                current_round: 2,
            },
            &[first.clone(), second.clone()],
        )
        .await
        .unwrap();

        let session = session(run_id, 1, "phi", &[first.id, second.id]);
        save_review_sessions(&pool, std::slice::from_ref(&session))
            .await
            .unwrap();

        assert_eq!(
            load_review_sessions(&pool, run_id).await.unwrap(),
            vec![session.clone()]
        );
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        let evaluations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM evaluations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((sessions, evaluations), (1, 2));

        let row = sqlx::query("SELECT visible_candidates, ranking FROM review_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            text(&row, "visible_candidates").unwrap(),
            json(&session.visible_candidates).unwrap(),
            "the visible set keeps the order it was presented in"
        );
        assert_eq!(
            text(&row, "ranking").unwrap(),
            json(&session.ranking).unwrap()
        );

        close(pool, &path).await;
    }

    /// §4.5/§11.1: a round can hold two sessions for one reviewer, and a load gives each the
    /// scores of the candidates it actually showed — not all of them to the first.
    #[tokio::test]
    async fn a_re_evaluation_session_keeps_its_own_scores() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let run_id = seed_run(&pool).await;
        let first = candidate(run_id, 1, "qwen", None, 0);
        let second = candidate(run_id, 1, "gemma", None, 1);
        save_round(
            &pool,
            &RunState {
                run_id,
                status: RunStatus::Running,
                termination: None,
                current_round: 1,
            },
            &[first.clone(), second.clone()],
        )
        .await
        .unwrap();

        // The pass saw both candidates; the re-eval saw only the revision of the second.
        let revised = candidate(run_id, 1, "gemma", Some(second.id), 2);
        save_candidates(&pool, std::slice::from_ref(&revised))
            .await
            .unwrap();
        let pass = session(run_id, 1, "phi", &[first.id, second.id]);
        let re_eval = session(run_id, 1, "phi", &[revised.id]);
        save_review_sessions(&pool, &[pass.clone(), re_eval.clone()])
            .await
            .unwrap();

        let loaded = load_review_sessions(&pool, run_id).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].evaluations, pass.evaluations);
        assert_eq!(
            loaded[1].evaluations, re_eval.evaluations,
            "the second session keeps its own score instead of an empty list"
        );

        close(pool, &path).await;
    }

    /// §11.1: the unique key forbids a second score of the same candidate by the same
    /// reviewer, and the failed write leaves the first session alone.
    #[tokio::test]
    async fn a_second_score_of_the_same_candidate_is_rejected() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let run_id = seed_run(&pool).await;
        let first = candidate(run_id, 1, "qwen", None, 0);
        save_round(
            &pool,
            &RunState {
                run_id,
                status: RunStatus::Running,
                termination: None,
                current_round: 2,
            },
            std::slice::from_ref(&first),
        )
        .await
        .unwrap();

        let original = session(run_id, 1, "phi", &[first.id]);
        save_review_sessions(&pool, std::slice::from_ref(&original))
            .await
            .unwrap();

        // A re-evaluation of the same candidate by the same reviewer is a second score.
        let repeated = session(run_id, 1, "phi", &[first.id]);
        assert!(matches!(
            save_review_sessions(&pool, &[repeated]).await,
            Err(ConvergeError::Storage(_))
        ));
        assert_eq!(
            load_review_sessions(&pool, run_id).await.unwrap(),
            vec![original],
            "the rejected session wrote nothing"
        );

        close(pool, &path).await;
    }

    /// A task and a started run, for the tests that need a parent row.
    async fn seed_run(pool: &SqlitePool) -> Uuid {
        let task = Task::new("pick the best answer");
        insert_task(pool, &task).await.unwrap();
        let run_id = Uuid::new_v4();
        insert_run(
            pool,
            &NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 3,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: Utc::now(),
            },
        )
        .await
        .unwrap();
        run_id
    }

    /// One review session over `visible`, one evaluation per candidate.
    fn session(run_id: Uuid, round: u8, reviewer_id: &str, visible: &[Uuid]) -> ReviewSession {
        ReviewSession {
            id: Uuid::new_v4(),
            run_id,
            round,
            reviewer_id: reviewer_id.to_string(),
            visible_candidates: visible.to_vec(),
            ranking: visible
                .iter()
                .enumerate()
                .map(|(rank, id)| RankGroup {
                    rank: rank as u8,
                    candidate_ids: vec![*id],
                })
                .collect(),
            evaluations: visible
                .iter()
                .map(|candidate_id| Evaluation {
                    id: Uuid::new_v4(),
                    run_id,
                    round,
                    candidate_id: *candidate_id,
                    reviewer_id: reviewer_id.to_string(),
                    correctness: 9,
                    completeness: 0,
                    reasoning: 6,
                    practicality: 0,
                    weighted_score: 8.0,
                    confidence: 0.75,
                })
                .collect(),
            confidence: 0.75,
            created_at: DateTime::from_timestamp(1_700_000_500, 0).unwrap(),
        }
    }

    /// A `fail_run` for a run that does not exist is an error, not a silent no-op.
    #[tokio::test]
    async fn fail_run_rejects_an_unknown_run() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();

        assert!(matches!(
            fail_run(&pool, Uuid::new_v4()).await,
            Err(ConvergeError::Storage(_))
        ));

        close(pool, &path).await;
    }

    /// A TEXT column holds a `serde` name; any other JSON shape is a bug.
    #[test]
    fn a_non_string_enum_representation_is_rejected() {
        assert!(name(&1_u8).is_err());
    }

    /// The run's `results` row (§11.1) is written from the consensus result; writing
    /// the same run again replaces the row instead of duplicating it.
    #[tokio::test]
    async fn a_consensus_result_round_trips_through_the_results_table() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let task = Task::new("name the capital");
        insert_task(&pool, &task).await.unwrap();
        let run_id = Uuid::new_v4();
        insert_run(
            &pool,
            &NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 7,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: Utc::now(),
            },
        )
        .await
        .unwrap();
        let final_candidate = candidate(run_id, 1, "qwen", None, 0);
        save_round(
            &pool,
            &RunState {
                run_id,
                status: RunStatus::Running,
                termination: None,
                current_round: 2,
            },
            std::slice::from_ref(&final_candidate),
        )
        .await
        .unwrap();

        let result = ConsensusResult {
            run_id,
            answer: "Ankara".to_string(),
            final_candidate_id: final_candidate.id,
            final_source: FinalSource::BestCandidate,
            confidence_band: ConfidenceBand::High,
            confidence_signal: 0.9,
            consensus_score: 0.85,
            quality_score: 0.8,
            rater_agreement: 0.75,
            answer_agreement: 1.0,
            rounds: 2,
            selected_candidates: vec![final_candidate.id],
            unresolved_issues: vec!["no runtime check".to_string()],
            flags: vec![Flag::UncalibratedReviewers],
            termination: TerminationReason::Converged,
            validation: ValidationStatus {
                status: ValidationState::NotConfigured,
                checks: Vec::new(),
            },
        };
        save_result(&pool, &result).await.unwrap();
        assert_eq!(
            load_result(&pool, run_id).await.unwrap(),
            Some(result.clone())
        );

        let created_at: String = sqlx::query_scalar("SELECT created_at FROM results")
            .fetch_one(&pool)
            .await
            .unwrap();
        let revised = ConsensusResult {
            answer: "Ankara, Türkiye".to_string(),
            quality_score: 0.7,
            ..result
        };
        save_result(&pool, &revised).await.unwrap();
        assert_eq!(load_result(&pool, run_id).await.unwrap(), Some(revised));
        let unchanged: String = sqlx::query_scalar("SELECT created_at FROM results")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(unchanged, created_at, "the first write's time is kept");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM results")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "run_id is the primary key");

        assert!(load_result(&pool, Uuid::new_v4()).await.unwrap().is_none());

        close(pool, &path).await;
    }

    /// §11.4: the round a resume re-runs starts clean — its half-written rows go, the other
    /// rounds and the recorded replies stay.
    #[tokio::test]
    async fn discarding_a_round_keeps_the_others_and_the_replies() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let run_id = seed_run(&pool).await;
        let first = candidate(run_id, 1, "qwen", None, 0);
        let second = candidate(run_id, 2, "gemma", None, 1);
        for round in [1, 2] {
            save_round(
                &pool,
                &RunState {
                    run_id,
                    status: RunStatus::Running,
                    termination: None,
                    current_round: round,
                },
                &[if round == 1 {
                    first.clone()
                } else {
                    second.clone()
                }],
            )
            .await
            .unwrap();
        }
        save_review_sessions(
            &pool,
            &[
                session(run_id, 1, "qwen", &[first.id]),
                session(run_id, 2, "gemma", &[second.id]),
            ],
        )
        .await
        .unwrap();

        discard_round(&pool, run_id, 2).await.unwrap();

        let rounds: Vec<u8> = load_candidates(&pool, run_id)
            .await
            .unwrap()
            .iter()
            .map(|candidate| candidate.round)
            .collect();
        assert_eq!(rounds, [1]);
        let sessions = load_review_sessions(&pool, run_id).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].round, 1);

        close(pool, &path).await;
    }

    fn candidate(
        run_id: Uuid,
        round: u8,
        model_id: &str,
        parent_id: Option<Uuid>,
        seconds: i64,
    ) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id,
            round,
            model_id: model_id.to_string(),
            parent_id,
            kind: CandidateKind::Initial,
            content: format!("answer from {model_id}"),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: Some(ValidationStatus {
                status: ValidationState::Passed,
                checks: Vec::new(),
            }),
            token_usage: TokenUsage {
                input_tokens: Some(11),
                output_tokens: None,
            },
            latency_ms: 250,
            created_at: DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap(),
        }
    }

    /// §11.1/§14.2: the history reads the `runs` row with its task's prompt, newest first.
    #[tokio::test]
    async fn the_run_history_is_newest_first_with_its_prompt() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let older = Task::new("first task");
        let newer = Task::new("second task");
        insert_task(&pool, &older).await.unwrap();
        insert_task(&pool, &newer).await.unwrap();
        let older_run = Uuid::new_v4();
        let newer_run = Uuid::new_v4();
        for (run_id, task, started_at) in [
            (
                older_run,
                &older,
                Utc::now() - chrono::Duration::seconds(60),
            ),
            (newer_run, &newer, Utc::now()),
        ] {
            insert_run(
                &pool,
                &NewRun {
                    run_id,
                    task,
                    profile_snapshot: "{}",
                    config_snapshot: "{}",
                    prompt_template_version: "1",
                    prompt_template_snapshot: "{}",
                    rubric_snapshot: "{}",
                    seed: 1,
                    temperature: 0.2,
                    config_hash: "sha256:0",
                    started_at,
                },
            )
            .await
            .unwrap();
        }
        save_round(
            &pool,
            &RunState {
                run_id: older_run,
                status: RunStatus::Completed,
                termination: Some(TerminationReason::MaxRoundsReached),
                current_round: 2,
            },
            &[],
        )
        .await
        .unwrap();

        let runs = recent_runs(&pool, 10).await.unwrap();
        assert_eq!(
            runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![newer_run, older_run],
            "newest first"
        );
        assert_eq!(runs[0].prompt, "second task");
        assert_eq!(runs[0].status, RunStatus::Running);
        assert_eq!(runs[0].termination, None);
        assert_eq!(runs[1].status, RunStatus::Completed);
        assert_eq!(
            runs[1].termination,
            Some(TerminationReason::MaxRoundsReached)
        );
        assert_eq!(runs[1].current_round, 2);

        assert_eq!(
            load_summary(&pool, older_run).await.unwrap(),
            Some(runs[1].clone())
        );
        assert_eq!(load_summary(&pool, Uuid::new_v4()).await.unwrap(), None);
        assert_eq!(recent_runs(&pool, 1).await.unwrap().len(), 1);

        close(pool, &path).await;
    }

    /// A path no other test in this process uses, even when they run in parallel.
    /// §3.6/§7.2: a reply whose provider reported no usage is counted with the one
    /// estimate (`est_tokens`) and reported as unreported, while a cancelled request is left
    /// out of both totals.
    #[tokio::test]
    async fn spending_estimates_a_reply_the_provider_did_not_count() {
        let path = temp_path();
        let pool = open(&path).await.unwrap();
        let task = Task::new("Summarize the incident report");
        let run_id = Uuid::new_v4();
        insert_task(&pool, &task).await.unwrap();
        insert_run(
            &pool,
            &NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 1,
                temperature: 0.2,
                config_hash: "sha256:0",
                started_at: Utc::now(),
            },
        )
        .await
        .unwrap();

        let answer = "{\"content\":\"abcd\"}";
        for (key, usage, status) in [
            ("counted", Some((10, 20)), RequestStatus::Success),
            ("unreported", None, RequestStatus::Success),
            ("cancelled", Some((7, 7)), RequestStatus::Cancelled),
        ] {
            save_llm_request(
                &pool,
                &LlmRequestRecord {
                    run_id,
                    phase: LlmPhase::Generation,
                    job: Job::Round,
                    round: 1,
                    model_id: "qwen",
                    idempotency_key: key,
                    request_json: "{}",
                    response_json: Some(answer),
                    input_tokens: usage.map(|(input, _)| input),
                    output_tokens: usage.map(|(_, output)| output),
                    latency_ms: Some(5),
                    status,
                    created_at: Utc::now(),
                },
            )
            .await
            .unwrap();
        }

        let spent = spent(&pool, run_id).await.unwrap();
        assert_eq!(spent.requests, 2, "the cancelled request was never charged");
        assert_eq!(spent.unreported, 1);
        assert_eq!(spent.tokens, 30 + est_tokens(answer.len() as u64));

        close(pool, &path).await;
    }

    fn temp_path() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "converge-storage-{}-{unique}.db",
            std::process::id()
        ))
    }

    async fn close(pool: SqlitePool, path: &Path) {
        pool.close().await;
        remove_database(path);
    }
}
