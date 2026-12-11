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

mod candidates;
mod requests;
mod runs;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use converge_models::ConvergeError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::Row;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteRow,
    SqliteSynchronous,
};
use uuid::Uuid;

pub use candidates::{
    load_candidates, load_review_sessions, save_candidates, save_review_sessions, save_validations,
};
pub use requests::{
    Job, LlmPhase, LlmRequestRecord, LlmRequestRow, RecordedReply, RecordedRequest, RequestStatus,
    cancel_llm_request, load_llm_requests, load_replies, open_llm_request, recorded_request,
    save_llm_request, spent, spent_with_estimator,
};
pub(crate) use requests::{begin_attempt, save_llm_response, token_usage};
pub use runs::{
    EventLogRow, EventRow, NewRun, ReplayInputs, RunEvent, RunSummary, append_event, cancel_run,
    discard_round, fail_run, has_event, insert_run, insert_task, load_event_log, load_events,
    load_replay_inputs, load_result, load_run, load_summary, load_task, recent_runs, save_result,
    save_round,
};
pub(crate) use runs::{finish_run, replace_round_candidates, stop_run};

/// The DDL in `migrations/`, checked and embedded at build time (§11.3).
static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Shared pool setup and migration runner used by both [`open`] and [`open_memory`].
async fn connect_and_migrate(
    options: SqliteConnectOptions,
    max_connections: Option<u32>,
) -> Result<SqlitePool, ConvergeError> {
    let builder = SqlitePoolOptions::new();
    let builder = match max_connections {
        Some(limit) => builder.max_connections(limit),
        None => builder,
    };
    let pool = builder.connect_with(options).await.map_err(storage_error)?;
    MIGRATOR.run(&pool).await.map_err(storage_error)?;
    Ok(pool)
}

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
    connect_and_migrate(options, None).await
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
    connect_and_migrate(options, Some(1)).await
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

pub(super) fn storage_error(error: impl std::fmt::Display) -> ConvergeError {
    ConvergeError::Storage(error.to_string())
}

pub(super) fn json(value: &impl Serialize) -> Result<String, ConvergeError> {
    serde_json::to_string(value).map_err(storage_error)
}

pub(super) fn from_json<T: DeserializeOwned>(text: &str) -> Result<T, ConvergeError> {
    serde_json::from_str(text).map_err(storage_error)
}

pub(super) fn optional_json<T: DeserializeOwned>(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<T>, ConvergeError> {
    row.try_get::<Option<String>, _>(column)
        .map_err(storage_error)?
        .map(|text| from_json(&text))
        .transpose()
}

pub(super) fn text(row: &SqliteRow, column: &str) -> Result<String, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

pub(super) fn integer(row: &SqliteRow, column: &str) -> Result<i64, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

pub(super) fn optional_text(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<String>, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

pub(super) fn optional_integer(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<i64>, ConvergeError> {
    row.try_get(column).map_err(storage_error)
}

pub(super) fn token(row: &SqliteRow, column: &str) -> Result<Option<u64>, ConvergeError> {
    Ok(row
        .try_get::<Option<i64>, _>(column)
        .map_err(storage_error)?
        .map(|tokens| tokens as u64))
}

pub(super) fn parse_id(text: &str) -> Result<Uuid, ConvergeError> {
    Uuid::parse_str(text).map_err(storage_error)
}

pub(super) fn parse_time(text: &str) -> Result<DateTime<Utc>, ConvergeError> {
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
