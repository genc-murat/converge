//! Execution overrides and live progress streaming types (`Converge::execute_with_options`,
//! `Converge::execute_stream`, §13 v0.2).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use converge_models::{BudgetOverrides, ConsensusMode, ConsensusResult, ConvergeError, Strategy};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::storage;

/// Per-run execution overrides for [`super::Converge::execute_with_options`] and
/// [`super::Converge::execute_stream`] (DESIGN §13).
#[derive(Debug, Clone, Default)]
pub struct ExecuteOptions {
    pub strategy: Option<Strategy>,
    pub consensus_mode: Option<ConsensusMode>,
    pub budget: Option<BudgetOverrides>,
    pub seed: Option<u64>,
    pub temperature: Option<f32>,
}

/// Real-time run lifecycle event emitted by [`super::Converge::execute_stream`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub run_id: Uuid,
    pub round: Option<u8>,
    pub kind: String,
    pub payload: serde_json::Value,
    pub timestamp: DateTime<Utc>,
}

/// Async stream of [`ProgressEvent`]s paired with the final [`ConsensusResult`] handle.
pub struct RunStream {
    pub(super) run_id: Uuid,
    pub(super) events: mpsc::UnboundedReceiver<ProgressEvent>,
    pub(super) handle: JoinHandle<Result<ConsensusResult, ConvergeError>>,
}

impl RunStream {
    /// Returns the preallocated `run_id` for the streamed execution.
    #[must_use]
    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Receives the next progress event, or `None` once the execution completes.
    pub async fn next_event(&mut self) -> Option<ProgressEvent> {
        self.events.recv().await
    }

    /// Awaits completion of the spawned run task and returns its final result.
    pub async fn finish(self) -> Result<ConsensusResult, ConvergeError> {
        self.handle
            .await
            .map_err(|err| ConvergeError::Storage(format!("run task failed: {err}")))?
    }
}

pub(super) type EventSinks = Arc<RwLock<HashMap<Uuid, mpsc::UnboundedSender<ProgressEvent>>>>;

/// Unregisters the run's event sender on drop so the receiver terminates cleanly
/// regardless of whether the run succeeded, failed, errored, or panicked.
pub(super) struct SinkGuard {
    sinks: EventSinks,
    run_id: Uuid,
}

impl SinkGuard {
    pub(super) fn new(sinks: EventSinks, run_id: Uuid) -> Self {
        Self { sinks, run_id }
    }
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sinks.write() {
            guard.remove(&self.run_id);
        }
    }
}

pub(super) async fn emit_event(
    pool: &sqlx::SqlitePool,
    sinks: &EventSinks,
    run_id: Uuid,
    round: Option<u8>,
    kind: &str,
    payload: serde_json::Value,
) -> Result<(), ConvergeError> {
    let timestamp = Utc::now();
    let payload_text = payload.to_string();
    storage::append_event(
        pool,
        &storage::RunEvent {
            run_id,
            round,
            kind,
            payload: &payload_text,
            created_at: timestamp,
        },
    )
    .await?;
    if let Ok(guard) = sinks.read() {
        if let Some(tx) = guard.get(&run_id) {
            let _ = tx.send(ProgressEvent {
                run_id,
                round,
                kind: kind.to_string(),
                payload,
                timestamp,
            });
        }
    }
    Ok(())
}
