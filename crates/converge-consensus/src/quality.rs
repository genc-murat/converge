//! Absolute quality score, its truncation ceiling and the quality gate (DESIGN §4.2.5,
//! §4.2.6, §4.4).
//!
//! `quality_score_i` is the weighted trimmed mean of the candidate's reviewer `S_i`
//! values, under the same reviewer-count rule as `r̄_i` (§4.2.4). It stays on the absolute
//! 0–10 scale, so the gate compares it with `minimum_quality_score` and no rank can carry
//! a candidate through. Truncation is a ceiling, not an elimination: a cut answer keeps
//! its place in the ranking and the gate, and is capped at 5.0 (§4.4).

use converge_models::{ConfidenceBand, FinalSource, Flag, TerminationReason};

use crate::weights;

/// §4.4: the profile-independent ceiling a truncated answer's `quality_score` takes.
pub const TRUNCATION_QUALITY_CAP: f64 = 5.0;

/// §4.2.5: `quality_score_i` from the candidate's `(S_i, W_j)` pairs, or `None` when no
/// reviewer with a weight scored it. The §4.4 ceiling is profile-independent, so no task
/// type enters here.
#[must_use]
pub fn quality_score(scores: &[(f64, f64)], truncated: bool) -> Option<f64> {
    let (score, _) = weights::trimmed(scores)?;
    Some(if truncated {
        score.min(TRUNCATION_QUALITY_CAP)
    } else {
        score
    })
}

/// §4.2.6: the quality gate; `None` when the final candidate's `quality_score` reaches
/// `minimum_quality_score`, `Some` with what a failure does to the result.
#[must_use]
pub fn gate(quality_score_final: f64, minimum_quality_score: f64) -> Option<Veto> {
    if quality_score_final >= minimum_quality_score {
        return None;
    }
    Some(Veto {
        final_source: FinalSource::BestCandidate,
        confidence_band: ConfidenceBand::Low,
        flag: Flag::QualityGateFailed,
        termination: TerminationReason::QualityGateFailed,
    })
}

/// §4.2.6: the result side of a failed gate. The run stays `Completed` rather than
/// `Failed` and exits 4 (§9); which candidate remains final is §4.2.7's and §4.7.2's
/// choice, so this type carries only the four consequences of the veto.
#[derive(Debug, Clone, Copy)]
pub struct Veto {
    /// `final_source = BestCandidate`.
    pub final_source: FinalSource,
    /// `confidence_band = Low`.
    pub confidence_band: ConfidenceBand,
    /// The flag the failure adds.
    pub flag: Flag,
    /// `termination = QualityGateFailed`.
    pub termination: TerminationReason,
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{ExitCode, RunStatus};

    /// §14.1 test 8: every answer is low quality, so the gate vetoes and the best
    /// candidate returns as the final one.
    #[test]
    fn test8_every_low_quality_answer_fails_the_gate() {
        let candidates = [
            [(6.8, 0.6), (6.2, 0.4)],
            [(5.9, 0.5), (6.1, 0.5)],
            [(6.0, 0.5), (6.4, 0.5)],
        ];
        let minimum = 7.0;

        let scores: Vec<f64> = candidates
            .iter()
            .map(|pairs| quality_score(pairs, false).unwrap())
            .collect();
        assert!(scores.iter().all(|score| gate(*score, minimum).is_some()));

        let best = scores.iter().copied().reduce(f64::max).unwrap();
        let veto = gate(best, minimum).unwrap();
        assert_eq!(veto.final_source, FinalSource::BestCandidate);
        assert_eq!(veto.confidence_band, ConfidenceBand::Low);
        assert_eq!(veto.flag, Flag::QualityGateFailed);
        assert_eq!(veto.termination, TerminationReason::QualityGateFailed);
        assert_eq!(veto.termination.run_status(), RunStatus::Completed);
        assert_eq!(veto.termination.exit_code(), ExitCode::LowConfidence);
    }

    /// §14.1 test 33: three truncated candidates are not eliminated; the ceiling turns the
    /// gate into a veto and the best candidate returns.
    #[test]
    fn test33_truncated_candidates_are_capped_and_still_final() {
        let candidates = [[(8.6, 1.0)], [(9.2, 1.0)], [(8.0, 1.0)]];
        let minimum = 7.0;

        let scores: Vec<f64> = candidates
            .iter()
            .map(|pairs| quality_score(pairs, true).unwrap())
            .collect();
        assert_eq!(
            scores,
            [5.0, 5.0, 5.0],
            "the ceiling is profile independent"
        );

        // The same answers would pass uncapped, which is the §4.4 (a) case: only a
        // threshold at or below 5.0 lets a truncated answer through on its own.
        assert!(gate(quality_score(&candidates[1], false).unwrap(), minimum).is_none());

        let best = scores.iter().copied().reduce(f64::max).unwrap();
        let veto = gate(best, minimum).unwrap();
        assert_eq!(veto.final_source, FinalSource::BestCandidate);
        assert_eq!(veto.confidence_band, ConfidenceBand::Low);
        assert_eq!(veto.flag, Flag::QualityGateFailed);
        assert_eq!(veto.termination, TerminationReason::QualityGateFailed);
    }

    /// §4.2.5: the score follows the §4.2.4 rule, so two reviewers average, three take the
    /// weighted median and four trim the extremes before averaging.
    #[test]
    fn the_quality_score_follows_the_reviewer_count_rule() {
        assert!((quality_score(&[(8.0, 0.5)], false).unwrap() - 8.0).abs() < 1e-12);
        assert!((quality_score(&[(6.0, 0.75), (8.0, 0.25)], false).unwrap() - 6.5).abs() < 1e-12);
        assert_eq!(
            quality_score(&[(6.0, 0.9), (8.0, 0.05), (9.0, 0.05)], false),
            Some(6.0),
            "the heaviest reviewer decides the median"
        );
        let four = [(2.0, 0.25), (6.0, 0.25), (8.0, 0.25), (10.0, 0.25)];
        assert!((quality_score(&four, false).unwrap() - 7.0).abs() < 1e-12);
        assert!(quality_score(&[], false).is_none());
    }

    /// §4.2.6: the gate is inclusive and absolute — the threshold itself passes, and a
    /// truncated answer passes only when the threshold is at or below the ceiling.
    #[test]
    fn the_gate_admits_the_threshold_and_a_capped_answer_under_a_low_one() {
        assert!(gate(7.0, 7.0).is_none());
        assert!(gate(6.999, 7.0).is_some());
        assert!(gate(quality_score(&[(9.0, 1.0)], true).unwrap(), 4.0).is_none());
    }
}
