use super::*;
use crate::budget::est_tokens;
use crate::text::name;
use chrono::Utc;
use converge_models::{
    BudgetOverrides, Candidate, CandidateKind, ConfidenceBand, ConsensusMode, ConsensusResult,
    Evaluation, FinalSource, FinishReason, Flag, RankGroup, ReviewSession, RunState, RunStatus,
    Strategy, Task, TaskType, TerminationReason, TokenUsage, ValidationState, ValidationStatus,
};
use sqlx::Row;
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
             created_at attempts estimated_input_tokens estimated_output_tokens",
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

/// §11.4/§7.7: the round a resume re-runs starts clean — its candidates and review sessions
/// go, the other rounds and every recorded request stay.
#[tokio::test]
async fn discarding_a_round_keeps_the_other_rounds_and_the_requests() {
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

    for (round, key) in [(1u8, "first"), (2, "second")] {
        save_llm_request(
            &pool,
            &LlmRequestRecord {
                run_id,
                phase: LlmPhase::Generation,
                job: Job::Round,
                round,
                model_id: "qwen",
                idempotency_key: key,
                request_json: "{}",
                response_json: Some("{}"),
                input_tokens: Some(1),
                output_tokens: Some(2),
                latency_ms: Some(3),
                status: RequestStatus::Success,
                created_at: Utc::now(),
            },
        )
        .await
        .unwrap();
    }

    discard_round(&pool, run_id, 2).await.unwrap();

    assert_eq!(
        load_llm_requests(&pool, run_id).await.unwrap().len(),
        2,
        "the resumed round reuses recorded answers instead of sending again"
    );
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

#[tokio::test]
async fn discard_round_clears_context_overflow_for_target_round_only() {
    let path = temp_path();
    let pool = open(&path).await.unwrap();
    let run_id = seed_run(&pool).await;
    let now = Utc::now();
    for (round, kind, payload) in [
        (
            1,
            "context_overflow",
            r#"{"model":"phi","phase":"generation"}"#,
        ),
        (2, "context_overflow", r#"{"model":"phi","phase":"review"}"#),
        (2, "generation_completed", r#"{"candidates":3}"#),
    ] {
        append_event(
            &pool,
            &RunEvent {
                run_id,
                round: Some(round),
                kind,
                payload,
                created_at: now,
            },
        )
        .await
        .unwrap();
    }

    discard_round(&pool, run_id, 2).await.unwrap();

    let events = load_events(&pool, run_id).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.round == Some(1) && event.kind == "context_overflow"),
        "round 1 context_overflow must stay intact: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| event.round == Some(2) && event.kind == "context_overflow"),
        "round 2 context_overflow must be cleared: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.round == Some(2) && event.kind == "generation_completed"),
        "non-overflow events on round 2 must stay intact: {events:?}"
    );
    assert!(has_event(&pool, run_id, "context_overflow").await.unwrap());

    // Discarding round 1 clears the remaining context_overflow event too.
    discard_round(&pool, run_id, 1).await.unwrap();
    assert!(!has_event(&pool, run_id, "context_overflow").await.unwrap());

    close(pool, &path).await;
}

#[tokio::test]
async fn load_event_log_returns_ordered_rows_with_timestamps() {
    let path = temp_path();
    let pool = open(&path).await.unwrap();
    let run_id = seed_run(&pool).await;
    let t1 = Utc::now();
    let t2 = t1 + chrono::Duration::seconds(1);
    for (round, kind, payload, created_at) in [
        (None, "run_started", r#"{"models":3}"#, t1),
        (Some(1), "generation_completed", r#"{"candidates":3}"#, t2),
    ] {
        append_event(
            &pool,
            &RunEvent {
                run_id,
                round,
                kind,
                payload,
                created_at,
            },
        )
        .await
        .unwrap();
    }

    let log = load_event_log(&pool, run_id).await.unwrap();
    assert_eq!(log.len(), 2);
    assert!(log[0].id < log[1].id);
    assert_eq!(log[0].round, None);
    assert_eq!(log[0].kind, "run_started");
    assert_eq!(log[0].created_at, t1);
    assert_eq!(log[1].round, Some(1));
    assert_eq!(log[1].kind, "generation_completed");
    assert_eq!(log[1].created_at, t2);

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
    assert_eq!(
        spent.requests, 3,
        "the cancelled request was opened, so it counts against the cap"
    );
    assert_eq!(spent.unreported, 1);
    assert_eq!(spent.tokens, 30 + est_tokens(answer.len() as u64) + 14);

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

#[tokio::test]
async fn schema_contract_exercises_every_table_and_query() {
    let pool = open_memory().await.unwrap();
    let task = Task::new("Verify schema columns across all queries");
    insert_task(&pool, &task).await.unwrap();
    assert_eq!(
        load_task(&pool, task.id).await.unwrap().unwrap().id,
        task.id
    );

    let run_id = Uuid::new_v4();
    insert_run(
        &pool,
        &NewRun {
            run_id,
            task: &task,
            profile_snapshot: "{}",
            config_snapshot: "cfg",
            prompt_template_version: "1",
            prompt_template_snapshot: "prompt",
            rubric_snapshot: "rubric",
            seed: 7,
            temperature: 0.2,
            config_hash: "sha256:abc",
            started_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    assert!(load_run(&pool, run_id).await.unwrap().is_some());
    assert!(load_summary(&pool, run_id).await.unwrap().is_some());
    assert_eq!(recent_runs(&pool, 10).await.unwrap().len(), 1);
    assert!(load_replay_inputs(&pool, run_id).await.unwrap().is_some());

    let candidate_id = Uuid::new_v4();
    let mut candidate = Candidate {
        id: candidate_id,
        run_id,
        round: 1,
        model_id: "qwen".to_string(),
        parent_id: None,
        kind: CandidateKind::Initial,
        content: "answer".to_string(),
        truncated: false,
        finish_reason: FinishReason::Stop,
        validation: None,
        token_usage: TokenUsage {
            input_tokens: Some(5),
            output_tokens: Some(3),
        },
        latency_ms: 10,
        created_at: Utc::now(),
    };
    save_round(
        &pool,
        &RunState {
            run_id,
            status: RunStatus::Running,
            termination: None,
            current_round: 2,
        },
        std::slice::from_ref(&candidate),
    )
    .await
    .unwrap();
    candidate.validation = Some(ValidationStatus {
        status: ValidationState::Passed,
        checks: Vec::new(),
    });
    save_validations(&pool, std::slice::from_ref(&candidate))
        .await
        .unwrap();
    assert_eq!(load_candidates(&pool, run_id).await.unwrap().len(), 1);

    let session = ReviewSession {
        id: Uuid::new_v4(),
        run_id,
        round: 1,
        reviewer_id: "gemma".to_string(),
        visible_candidates: vec![candidate_id],
        ranking: vec![RankGroup {
            rank: 0,
            candidate_ids: vec![candidate_id],
        }],
        evaluations: vec![Evaluation {
            id: Uuid::new_v4(),
            run_id,
            round: 1,
            candidate_id,
            reviewer_id: "gemma".to_string(),
            correctness: 9,
            completeness: 9,
            reasoning: 9,
            practicality: 9,
            weighted_score: 9.0,
            confidence: 0.9,
        }],
        confidence: 0.9,
        created_at: Utc::now(),
    };
    save_review_sessions(&pool, &[session]).await.unwrap();
    assert_eq!(load_review_sessions(&pool, run_id).await.unwrap().len(), 1);

    save_llm_request(
        &pool,
        &LlmRequestRecord {
            run_id,
            phase: LlmPhase::Generation,
            job: Job::Round,
            round: 1,
            model_id: "qwen",
            idempotency_key: "k1",
            request_json: "{}",
            response_json: Some("{\"content\":\"ok\"}"),
            input_tokens: Some(5),
            output_tokens: Some(3),
            latency_ms: Some(1),
            status: RequestStatus::Success,
            created_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    assert_eq!(load_replies(&pool, run_id).await.unwrap().len(), 1);
    assert_eq!(load_llm_requests(&pool, run_id).await.unwrap().len(), 1);
    assert_eq!(spent(&pool, run_id).await.unwrap().requests, 1);

    append_event(
        &pool,
        &RunEvent {
            run_id,
            round: Some(1),
            kind: "test_event",
            payload: "{}",
            created_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    assert_eq!(load_events(&pool, run_id).await.unwrap().len(), 1);

    let result = ConsensusResult {
        run_id,
        answer: "answer".to_string(),
        final_candidate_id: candidate_id,
        final_source: FinalSource::BestCandidate,
        confidence_band: ConfidenceBand::High,
        confidence_signal: 0.9,
        consensus_score: 10.0,
        quality_score: 9.0,
        rater_agreement: 1.0,
        answer_agreement: 1.0,
        rounds: 1,
        selected_candidates: vec![candidate_id],
        unresolved_issues: Vec::new(),
        flags: Vec::new(),
        termination: TerminationReason::Converged,
        validation: ValidationStatus {
            status: ValidationState::Passed,
            checks: Vec::new(),
        },
    };
    save_result(&pool, &result).await.unwrap();
    assert_eq!(load_result(&pool, run_id).await.unwrap(), Some(result));
    pool.close().await;
}
