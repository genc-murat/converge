//! §4.5 revision: when it runs and how it changes the active set.
//!
//! Revision is the critical-disagreement path only: `rater_agreement` below
//! `critical_disagreement_below` **and** no reviewer left to add (§3.4 rule 6). Adding a
//! reviewer is the cheaper first answer, so revision is the fallback; a round that does
//! not trigger it ends after review, with no re-eval. [`stop`] is the §5 stance once that
//! last answer is gone too: the run ends with `CriticalDisagreement` and the best candidate
//! keeps the `Low` band.
//!
//! [`apply`] is the set change: a revision replaces its own original in place — same
//! position, same set size — so the re-eval that follows ranks the active set only and
//! never an original beside its revision. What it returns makes the re-eval conditional: a
//! revision the set cannot place leaves its original in place and reports no change, so
//! with nothing replaced there is nothing new to judge.

use converge_models::{Candidate, ConfidenceBand, Flag, TerminationReason};

/// §4.5 trigger: critical disagreement with no reviewer left to add instead.
#[must_use]
pub fn required(
    rater_agreement: f64,
    critical_disagreement_below: f64,
    reviewer_available: bool,
) -> bool {
    rater_agreement < critical_disagreement_below && !reviewer_available
}

/// §5: the result side of a critical-disagreement stop — `CriticalDisagreement`, the `Low`
/// band and the `critical_disagreement` flag (run `Completed`, exit 4). Carried together so
/// the engine cannot record the termination without its band and flag, the same way
/// [`quality::Veto`](crate::quality::Veto) carries the gate's consequences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped {
    pub termination: TerminationReason,
    pub confidence_band: ConfidenceBand,
    pub flag: Flag,
}

/// §5: `Some` when the critical-disagreement path ends the run — [`required`] holds and no
/// revision request can be spent any more (the caller's §7.2 request budget), so neither
/// answer is left.
#[must_use]
pub fn stop(
    rater_agreement: f64,
    critical_disagreement_below: f64,
    reviewer_available: bool,
    can_revise: bool,
) -> Option<Stopped> {
    (required(
        rater_agreement,
        critical_disagreement_below,
        reviewer_available,
    ) && !can_revise)
        .then_some(Stopped {
            termination: TerminationReason::CriticalDisagreement,
            confidence_band: ConfidenceBand::Low,
            flag: Flag::CriticalDisagreement,
        })
}

/// §4.5: applies this round's revisions to `active`, each taking its own original's
/// (`parent_id`) place — `parent_id` picks the slot and `model_id` proves the same model
/// wrote both, so a model never revises another's answer. Returns whether the set changed;
/// `false` means there is nothing to re-evaluate. A revision the set cannot place (foreign
/// owner, unknown parent, no parent at all) counts as no change, like a failed request.
pub fn apply(active: &mut [Candidate], revisions: &[Candidate]) -> bool {
    let mut replaced = false;
    for revision in revisions {
        let Some(parent) = revision.parent_id else {
            continue;
        };
        let Some(slot) = active
            .iter_mut()
            .find(|candidate| candidate.id == parent && candidate.model_id == revision.model_id)
        else {
            continue;
        };
        *slot = revision.clone();
        replaced = true;
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use converge_models::{CandidateKind, FinishReason, TokenUsage};
    use uuid::Uuid;

    fn candidate(run_id: Uuid, model_id: &str, content: &str, parent: Option<Uuid>) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id,
            round: 1,
            model_id: model_id.to_string(),
            parent_id: parent,
            kind: match parent {
                Some(_) => CandidateKind::Revision,
                None => CandidateKind::Initial,
            },
            content: content.to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
            },
            latency_ms: 120,
            created_at: Utc::now(),
        }
    }

    /// §4.5: a critical disagreement alone is not enough — a reviewer the pool can still
    /// add is the first answer, and the threshold is strict.
    #[test]
    fn revision_needs_critical_disagreement_and_no_reviewer_left() {
        assert!(required(0.2, 0.3, false));
        assert!(!required(0.2, 0.3, true), "a new reviewer comes first");
        assert!(!required(0.3, 0.3, false), "below the threshold, not at it");
    }

    /// §4.5: the revision takes its original's place, so the active set keeps its size and
    /// order and the original survives only as the revision's `parent_id`.
    #[test]
    fn a_revision_replaces_its_own_original_in_place() {
        let run_id = Uuid::new_v4();
        let qwen = candidate(run_id, "qwen", "first draft", None);
        let gemma = candidate(run_id, "gemma", "other draft", None);
        let revised = candidate(run_id, "qwen", "better draft", Some(qwen.id));
        let mut active = vec![qwen.clone(), gemma.clone()];

        assert!(
            apply(&mut active, std::slice::from_ref(&revised)),
            "re-eval runs"
        );

        assert_eq!(active.len(), 2);
        assert_eq!(active[0].id, revised.id);
        assert_eq!(active[0].parent_id, Some(qwen.id));
        assert_eq!(active[1], gemma, "another candidate is untouched");
    }

    /// §4.5: a model revises only its own candidate, and a parent that is not active
    /// changes nothing — either way there is nothing to re-evaluate.
    #[test]
    fn a_foreign_or_unknown_revision_changes_nothing() {
        let run_id = Uuid::new_v4();
        let qwen = candidate(run_id, "qwen", "first draft", None);
        let gemma = candidate(run_id, "gemma", "other draft", None);
        let mut active = vec![qwen.clone(), gemma.clone()];

        let foreign = candidate(run_id, "gemma", "gemma rewriting qwen", Some(qwen.id));
        assert!(!apply(&mut active, &[foreign]), "no re-eval");
        assert_eq!(active, vec![qwen.clone(), gemma.clone()]);

        let orphan = candidate(run_id, "qwen", "revision of nothing", Some(Uuid::new_v4()));
        assert!(!apply(&mut active, &[orphan]));
        assert_eq!(active, vec![qwen, gemma]);
    }

    /// §14.1 test 21: pool and revision both spent, so the run stops on the critical
    /// disagreement and the best candidate stays final with the `Low` band.
    #[test]
    fn test21_an_unanswerable_critical_disagreement_stops_the_run() {
        let stopped = stop(0.2, 0.4, false, false).unwrap();
        assert_eq!(stopped.termination, TerminationReason::CriticalDisagreement);
        assert_eq!(stopped.confidence_band, ConfidenceBand::Low);
        assert_eq!(stopped.flag, Flag::CriticalDisagreement);
        assert_eq!(
            stopped.termination.exit_code(),
            converge_models::ExitCode::LowConfidence
        );
        assert_eq!(
            stopped.termination.run_status(),
            converge_models::RunStatus::Completed
        );

        assert_eq!(
            stop(0.2, 0.4, false, true),
            None,
            "the revision still answers"
        );
        assert_eq!(
            stop(0.2, 0.4, true, false),
            None,
            "a reviewer can still join"
        );
        assert_eq!(
            stop(0.4, 0.4, false, false),
            None,
            "the threshold itself is not critical"
        );
    }
}
