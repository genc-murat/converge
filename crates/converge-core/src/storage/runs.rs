//! Task, run, round-checkpoint, event and final consensus result persistence.

use chrono::{DateTime, Utc};
use converge_models::{
    Candidate, ConsensusResult, ConvergeError, RunState, RunStatus, Task, TerminationReason,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use super::candidates::insert_candidate;
use super::{
    from_json, integer, json, optional_integer, optional_json, optional_text, parse_id, parse_time,
    storage_error, text,
};
use crate::text::{from_name, name};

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
    update_checkpoint(&mut transaction, state).await?;
    transaction.commit().await.map_err(storage_error)
}

async fn update_checkpoint(
    connection: &mut sqlx::SqliteConnection,
    state: &RunState,
) -> Result<bool, ConvergeError> {
    let update = sqlx::query(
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
    .execute(connection)
    .await
    .map_err(storage_error)?;
    Ok(update.rows_affected() == 1)
}

/// Replace the derived rows only after generation has rebuilt its quorum. The request
/// ledger survives the swap, and a failed swap leaves the old candidates in place.
pub(crate) async fn replace_round_candidates(
    pool: &SqlitePool,
    run_id: Uuid,
    round: u8,
    candidates: &[Candidate],
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    let active =
        sqlx::query("UPDATE runs SET status = status WHERE id = ?1 AND status <> 'cancelled'")
            .bind(run_id.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
    if active.rows_affected() == 0 {
        return Err(ConvergeError::Cancelled);
    }
    clear_round(&mut transaction, run_id, round).await?;
    for candidate in candidates {
        insert_candidate(&mut transaction, candidate).await?;
    }
    transaction.commit().await.map_err(storage_error)
}

pub async fn discard_round(
    pool: &SqlitePool,
    run_id: Uuid,
    round: u8,
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    clear_round(&mut transaction, run_id, round).await?;
    sqlx::query(
        "DELETE FROM run_events WHERE run_id = ?1 AND round = ?2 AND kind = 'context_overflow'",
    )
    .bind(run_id.to_string())
    .bind(i64::from(round))
    .execute(&mut *transaction)
    .await
    .map_err(storage_error)?;
    transaction.commit().await.map_err(storage_error)
}

pub(crate) async fn stop_run(
    pool: &SqlitePool,
    run_id: Uuid,
    round: u8,
    reason: TerminationReason,
) -> Result<bool, ConvergeError> {
    let mut connection = pool.acquire().await.map_err(storage_error)?;
    update_checkpoint(
        &mut connection,
        &RunState {
            run_id,
            status: reason.run_status(),
            termination: Some(reason),
            current_round: round,
        },
    )
    .await
}

async fn clear_round(
    connection: &mut sqlx::SqliteConnection,
    run_id: Uuid,
    round: u8,
) -> Result<(), ConvergeError> {
    for table in ["evaluations", "review_sessions", "candidates"] {
        sqlx::query(&format!(
            "DELETE FROM {table} WHERE run_id = ?1 AND round = ?2"
        ))
        .bind(run_id.to_string())
        .bind(i64::from(round))
        .execute(&mut *connection)
        .await
        .map_err(storage_error)?;
    }
    Ok(())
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
    #[must_use]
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

/// A stored `run_events` row with its primary key and timestamp, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLogRow {
    pub id: i64,
    pub round: Option<u8>,
    pub kind: String,
    pub payload: String,
    pub created_at: DateTime<Utc>,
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
                round: optional_integer(row, "round")?
                    .map(|round| u8::try_from(round).map_err(storage_error))
                    .transpose()?,
                kind: text(row, "kind")?,
                payload: text(row, "payload")?,
            })
        })
        .collect()
}

/// Loads all recorded lifecycle events for `run_id` with IDs and timestamps in chronological order.
pub async fn load_event_log(
    pool: &SqlitePool,
    run_id: Uuid,
) -> Result<Vec<EventLogRow>, ConvergeError> {
    let rows = sqlx::query(
        "SELECT id, round, kind, payload, created_at FROM run_events WHERE run_id = ?1 ORDER BY id",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    rows.iter()
        .map(|row| {
            Ok(EventLogRow {
                id: integer(row, "id")?,
                round: optional_integer(row, "round")?
                    .map(|round| u8::try_from(round).map_err(storage_error))
                    .transpose()?,
                kind: text(row, "kind")?,
                payload: text(row, "payload")?,
                created_at: parse_time(&text(row, "created_at")?)?,
            })
        })
        .collect()
}

/// Returns whether any event with `kind` has been recorded for `run_id`.
pub async fn has_event(pool: &SqlitePool, run_id: Uuid, kind: &str) -> Result<bool, ConvergeError> {
    let row = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM run_events WHERE run_id = ?1 AND kind = ?2) AS found",
    )
    .bind(run_id.to_string())
    .bind(kind)
    .fetch_one(pool)
    .await
    .map_err(storage_error)?;
    Ok(integer(&row, "found")? != 0)
}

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

/// Marks a run `failed` for an infrastructure reason (§12.1).
pub async fn fail_run(pool: &SqlitePool, run_id: Uuid) -> Result<(), ConvergeError> {
    let affected = sqlx::query(
        "UPDATE runs SET status = ?1, termination = NULL WHERE id = ?2 AND status <> ?3",
    )
    .bind(name(&RunStatus::Failed)?)
    .bind(run_id.to_string())
    .bind(name(&RunStatus::Cancelled)?)
    .execute(pool)
    .await
    .map_err(storage_error)?
    .rows_affected();
    if affected == 0 && load_run(pool, run_id).await?.is_none() {
        return Err(storage_error(format!("run {run_id} not found")));
    }
    Ok(())
}

/// Writes the run's `results` row (§11.1) from the consensus result. `run_id` is the
/// primary key, so a second write of the same run replaces the result fields instead
/// of failing; `created_at` keeps the first write's time.
pub async fn save_result(pool: &SqlitePool, result: &ConsensusResult) -> Result<(), ConvergeError> {
    let mut connection = pool.acquire().await.map_err(storage_error)?;
    write_result(&mut connection, result).await
}

/// Commit the result and terminal checkpoint together. A concurrent cancel that won the
/// status update prevents the result from being written.
pub(crate) async fn finish_run(
    pool: &SqlitePool,
    result: &ConsensusResult,
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    let state = RunState {
        run_id: result.run_id,
        status: result.termination.run_status(),
        termination: Some(result.termination),
        current_round: result.rounds.saturating_add(1),
    };
    if !update_checkpoint(&mut transaction, &state).await? {
        return Err(ConvergeError::Cancelled);
    }
    write_result(&mut transaction, result).await?;
    transaction.commit().await.map_err(storage_error)
}

async fn write_result(
    connection: &mut sqlx::SqliteConnection,
    result: &ConsensusResult,
) -> Result<(), ConvergeError> {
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
    .execute(connection)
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
        current_round: u8::try_from(integer(row, "current_round")?).map_err(storage_error)?,
    })
}

fn summary_from_row(row: &SqliteRow) -> Result<RunSummary, ConvergeError> {
    Ok(RunSummary {
        id: parse_id(&text(row, "id")?)?,
        task_id: parse_id(&text(row, "task_id")?)?,
        status: from_name(&text(row, "status")?)?,
        current_round: u8::try_from(integer(row, "current_round")?).map_err(storage_error)?,
        termination: optional_text(row, "termination")?
            .map(|reason| from_name(&reason))
            .transpose()?,
        prompt: text(row, "prompt")?,
        started_at: parse_time(&text(row, "started_at")?)?,
    })
}
