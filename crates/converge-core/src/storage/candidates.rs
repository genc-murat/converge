//! Candidate, validation and review-session persistence.

use std::collections::BTreeMap;

use converge_models::{Candidate, ConvergeError, Evaluation, ReviewSession, TokenUsage};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{
    from_json, integer, json, optional_json, parse_id, parse_time, storage_error, text, token,
};
use crate::text::{from_name, name};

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

/// §7.8/§11.1: each candidate's `ValidationStatus`, written once the checks have run. Replay
/// reads `V` and the Code `answer_agreement` clustering back from this record.
pub async fn save_validations(
    pool: &SqlitePool,
    candidates: &[Candidate],
) -> Result<(), ConvergeError> {
    let mut transaction = pool.begin().await.map_err(storage_error)?;
    for candidate in candidates {
        let validation = candidate.validation.as_ref().map(json).transpose()?;
        sqlx::query("UPDATE candidates SET validation = ?1 WHERE id = ?2")
            .bind(validation)
            .bind(candidate.id.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
    }
    transaction.commit().await.map_err(storage_error)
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

pub(super) async fn insert_candidate(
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
        round: u8::try_from(integer(row, "round")?).map_err(storage_error)?,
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
        round: u8::try_from(integer(row, "round")?).map_err(storage_error)?,
        candidate_id: parse_id(&text(row, "candidate_id")?)?,
        reviewer_id: text(row, "reviewer_id")?,
        correctness: u8::try_from(integer(row, "correctness")?).map_err(storage_error)?,
        completeness: u8::try_from(integer(row, "completeness")?).map_err(storage_error)?,
        reasoning: u8::try_from(integer(row, "reasoning")?).map_err(storage_error)?,
        practicality: u8::try_from(integer(row, "practicality")?).map_err(storage_error)?,
        weighted_score: row.try_get("weighted_score").map_err(storage_error)?,
        confidence: row.try_get("confidence").map_err(storage_error)?,
    })
}

fn candidate_from_row(row: &SqliteRow) -> Result<Candidate, ConvergeError> {
    Ok(Candidate {
        id: parse_id(&text(row, "id")?)?,
        run_id: parse_id(&text(row, "run_id")?)?,
        round: u8::try_from(integer(row, "round")?).map_err(storage_error)?,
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
