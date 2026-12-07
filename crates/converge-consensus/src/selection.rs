//! §4.2.7 final selection: validation-first when there is evidence, rank-first otherwise.
//!
//! Reviewer consensus carries less independent signal than it looks (§4.2.7's
//! `n_eff = 2.18`), while execution-based validation is independent of model judgement, so
//! a run with validation evidence lets the validators pick and demotes rank to a tie-break.
//! The mode is derived from the candidates, never stored: replay over the same rows reaches
//! the same order.
//!
//! This chooses *which* candidate is final. Whether it is reported as `Fallback`,
//! `BestCandidate` or a gate failure is §4.2.6/§4.7.2 and stays with the caller.

use std::cmp::Ordering;

use converge_models::{Candidate, ValidationState};

/// §4.2.7: the hand-off in §4.2.7 is a full order, not a single key, so the chain is spelled
/// out once in [`compare`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Validators produced evidence: gate → state → `V` → `quality_score` → rank → id.
    ValidationFirst,
    /// No usable evidence: rank → `quality_score` → id (§4.2.5).
    RankFirst,
}

/// §4.2.7: the signals one candidate brings to the final selection. `rank` is `r̄`
/// (low is good), `v` is the §4.6 validation score.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub candidate: &'a Candidate,
    pub rank: f64,
    pub quality_score: f64,
    pub v: f64,
}

/// §4.2.7: the mode for the run — `ValidationFirst` needs a configured validator *and* at
/// least one candidate the validator actually decided; `Skipped`/`None`/`NotConfigured` are
/// no evidence, so such a run keeps `RankFirst` and behaves exactly as before.
#[must_use]
pub fn mode(validators_enabled: bool, entries: &[Entry]) -> Mode {
    let evidence = entries.iter().any(|entry| {
        entry
            .candidate
            .validation
            .as_ref()
            .is_some_and(|validation| {
                matches!(
                    validation.status,
                    ValidationState::Passed | ValidationState::Failed
                )
            })
    });
    if validators_enabled && evidence {
        Mode::ValidationFirst
    } else {
        Mode::RankFirst
    }
}

/// §4.2.7: the top candidate under `mode`, or `None` for an empty run (the caller raises
/// `InsufficientCandidates`, §4.7.2 step 5).
#[must_use]
pub fn best<'a, 'b>(
    entries: &'a [Entry<'b>],
    mode: Mode,
    minimum_quality_score: f64,
) -> Option<&'a Entry<'b>> {
    entries
        .iter()
        .min_by(|left, right| compare(left, right, mode, minimum_quality_score))
}

/// The key chain, first difference wins. The two modes differ only in where `quality_score`
/// and `r̄` sit: in `ValidationFirst` quality leads and rank breaks the tie, in `RankFirst`
/// the rank leads (§4.2.7).
fn compare(left: &Entry, right: &Entry, mode: Mode, gate: f64) -> Ordering {
    match mode {
        Mode::ValidationFirst => validation_first(left, right, gate),
        Mode::RankFirst => rank_first(left, right),
    }
}

/// §4.2.7 keys 1–6, in order.
fn validation_first(left: &Entry, right: &Entry, gate: f64) -> Ordering {
    passes(right, gate)
        .cmp(&passes(left, gate))
        .then_with(|| state_rank(right.candidate).cmp(&state_rank(left.candidate)))
        .then_with(|| right.v.total_cmp(&left.v))
        .then_with(|| right.quality_score.total_cmp(&left.quality_score))
        .then_with(|| left.rank.total_cmp(&right.rank))
        .then_with(|| left.candidate.id.cmp(&right.candidate.id))
}

/// §4.2.5: rank, then `quality_score`, then the id.
fn rank_first(left: &Entry, right: &Entry) -> Ordering {
    left.rank
        .total_cmp(&right.rank)
        .then_with(|| right.quality_score.total_cmp(&left.quality_score))
        .then_with(|| left.candidate.id.cmp(&right.candidate.id))
}

/// §4.2.6: the quality gate is a key of its own in `ValidationFirst`, so a candidate that
/// clears it leads one that does not, whatever the validators said.
fn passes(entry: &Entry, gate: f64) -> bool {
    entry.quality_score >= gate
}

/// §4.2.7 key 2: `Passed` > `Skipped` > `Failed`. `NotConfigured` and a missing status are
/// no evidence either, so they sit with `Skipped` — and a run holding only those is
/// `RankFirst` anyway.
fn state_rank(candidate: &Candidate) -> u8 {
    match candidate
        .validation
        .as_ref()
        .map(|validation| validation.status)
    {
        Some(ValidationState::Passed) => 2,
        Some(ValidationState::Failed) => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use converge_models::{CandidateKind, FinishReason, TokenUsage, ValidationStatus};
    use uuid::Uuid;

    fn candidate(validation: Option<ValidationState>) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            round: 1,
            model_id: "qwen".to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: "answer".to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: validation.map(|status| ValidationStatus {
                status,
                checks: vec![],
            }),
            token_usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
            },
            latency_ms: 120,
            created_at: Utc::now(),
        }
    }

    fn entry(candidate: &Candidate, rank: f64, quality_score: f64, v: f64) -> Entry<'_> {
        Entry {
            candidate,
            rank,
            quality_score,
            v,
        }
    }

    /// §14.1 test 46: a validator-passing candidate with a worse consensus beats a
    /// higher-consensus candidate the validator failed — validation is the independent
    /// signal, rank only breaks ties.
    #[test]
    fn test46_a_validated_candidate_beats_a_better_ranked_failed_one() {
        let failed = candidate(Some(ValidationState::Failed));
        let passed = candidate(Some(ValidationState::Passed));
        let entries = [
            entry(&failed, 0.0, 8.6, 1.0 / 3.0),
            entry(&passed, 0.66, 7.1, 1.0),
        ];

        assert_eq!(mode(true, &entries), Mode::ValidationFirst);
        let winner = best(&entries, Mode::ValidationFirst, 7.0).unwrap();
        assert_eq!(winner.candidate.id, passed.id);

        let rank_first = best(&entries, Mode::RankFirst, 7.0).unwrap();
        assert_eq!(
            rank_first.candidate.id, failed.id,
            "without evidence the old order stands"
        );
    }

    /// §14.1 test 47: `Skipped` is not evidence, and neither is a missing validator, so the
    /// run falls back to `RankFirst` and behaves as it did before v1.3.11.
    #[test]
    fn test47_without_evidence_the_rank_decides() {
        let first = candidate(Some(ValidationState::Skipped));
        let second = candidate(Some(ValidationState::Passed));
        let skipped = [entry(&first, 0.0, 6.0, 0.5), entry(&second, 0.5, 9.0, 1.0)];
        assert_eq!(mode(true, &skipped), Mode::ValidationFirst);

        let other = candidate(Some(ValidationState::Skipped));
        let all_skipped = [entry(&first, 0.0, 6.0, 0.5), entry(&other, 0.5, 9.0, 0.5)];
        assert_eq!(mode(true, &all_skipped), Mode::RankFirst);
        assert_eq!(mode(false, &skipped), Mode::RankFirst);
        assert_eq!(
            best(&all_skipped, Mode::RankFirst, 5.0)
                .unwrap()
                .candidate
                .id,
            first.id
        );
    }

    /// §4.2.7 keys 1 and 3: the gate leads the whole chain, and between two passing
    /// candidates the validation score decides before quality and rank do.
    #[test]
    fn the_gate_and_the_validation_score_lead_the_chain() {
        let passed = candidate(Some(ValidationState::Passed));
        let skipped = candidate(Some(ValidationState::Skipped));
        let gated = [
            entry(&passed, 0.0, 6.5, 1.0),
            entry(&skipped, 0.9, 7.5, 0.5),
        ];
        assert_eq!(
            best(&gated, Mode::ValidationFirst, 7.0)
                .unwrap()
                .candidate
                .id,
            skipped.id,
            "a candidate below the gate cannot lead on validation"
        );

        let partial = candidate(Some(ValidationState::Passed));
        let clean = candidate(Some(ValidationState::Passed));
        let scored = [
            entry(&partial, 0.0, 7.2, 2.0 / 3.0),
            entry(&clean, 0.9, 7.2, 1.0),
        ];
        assert_eq!(
            best(&scored, Mode::ValidationFirst, 7.0)
                .unwrap()
                .candidate
                .id,
            clean.id,
            "the higher V wins before quality and rank"
        );
    }

    /// §14.1 test 48: equal `V` falls through to `quality_score`, then to `r̄`, then to
    /// `candidate_id` — the chain is total and deterministic.
    #[test]
    fn test48_equal_scores_fall_through_the_chain_in_order() {
        let (cheap, dear) = (
            candidate(Some(ValidationState::Passed)),
            candidate(Some(ValidationState::Passed)),
        );
        let by_quality = [entry(&dear, 0.0, 7.2, 1.0), entry(&cheap, 0.9, 7.9, 1.0)];
        assert_eq!(
            best(&by_quality, Mode::ValidationFirst, 7.0)
                .unwrap()
                .candidate
                .id,
            cheap.id,
            "quality_score outranks r̄"
        );

        let by_rank = [entry(&dear, 0.9, 7.2, 1.0), entry(&cheap, 0.0, 7.2, 1.0)];
        assert_eq!(
            best(&by_rank, Mode::ValidationFirst, 7.0)
                .unwrap()
                .candidate
                .id,
            cheap.id
        );

        let tied = [entry(&dear, 0.0, 7.2, 1.0), entry(&cheap, 0.0, 7.2, 1.0)];
        let expected = if dear.id < cheap.id {
            dear.id
        } else {
            cheap.id
        };
        assert_eq!(
            best(&tied, Mode::ValidationFirst, 7.0)
                .unwrap()
                .candidate
                .id,
            expected
        );
        assert!(best(&[], Mode::ValidationFirst, 7.0).is_none());
    }
}
