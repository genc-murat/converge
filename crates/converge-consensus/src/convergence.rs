//! §5 convergence: whether the round just finished ends the run.
//!
//! The decision follows the §5 table's order — convergence first, then the round cap, then
//! the budget — so a round that both converges and exhausts the budget still ends as
//! `Converged`. "Same ranking" is the exact equality of the aggregated producer
//! [`RankGroup`]s (rank numbers and group order included); reviewer-level rankings are never
//! compared across rounds, because the visible sets differ at `m_eff ≥ 5` (§3.4).
//!
//! Compact mode asks for two more conditions on top of the same ranking: the best
//! candidate's producer kept its `quality_score` within `min_score_gap`, and
//! `rater_agreement` reached `reviewer_add_below`. The first round has no previous ranking —
//! and compact mode no Δ — so it never converges and the round and budget arms decide.

use converge_models::TerminationReason;

use crate::ranking::{Mode, ProducerGroup};

/// §5: what the finished round leaves behind for the decision.
#[derive(Debug)]
pub struct AfterRound<'a> {
    /// The round just finished, starting at 1.
    pub round: u8,
    /// Successful candidates this round: the §3.4 mode follows from it.
    pub candidates: usize,
    /// The previous round's aggregated producer ranking; `None` on the first round.
    pub previous: Option<&'a [ProducerGroup]>,
    /// This round's aggregated producer ranking.
    pub current: &'a [ProducerGroup],
    /// Compact mode's Δ: `quality_score_t − quality_score_{t−1}` for the best candidate's
    /// producer; `None` when that producer had no candidate last round.
    pub quality_gap: Option<f64>,
    /// This round's `r̄`.
    pub rater_agreement: f64,
}

/// §5/§10: the limits the decision reads.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_rounds: u8,
    pub min_score_gap: f64,
    pub reviewer_add_below: f64,
}

/// §5: why the run stops after this round — `Converged`, `MaxRoundsReached` or
/// `BudgetExhausted` — or `None` when it continues. `budget_exhausted` is
/// `ExecutionBudget::exhausted` over the run's spend. The other §5 outcomes
/// (`CriticalDisagreement`, `Timeout`, `QualityGateFailed`) come from their own rules.
#[must_use]
pub fn stop(
    after: &AfterRound<'_>,
    limits: &Limits,
    budget_exhausted: bool,
) -> Option<TerminationReason> {
    let same = after
        .previous
        .is_some_and(|previous| previous == after.current);
    let settled = same
        && (Mode::of(after.candidates) == Mode::Full
            || (after
                .quality_gap
                .is_some_and(|gap| gap < limits.min_score_gap)
                && after.rater_agreement >= limits.reviewer_add_below));
    if settled {
        return Some(TerminationReason::Converged);
    }
    if after.round >= limits.max_rounds {
        return Some(TerminationReason::MaxRoundsReached);
    }
    budget_exhausted.then_some(TerminationReason::BudgetExhausted)
}

/// Optional Round-1 unanimous/high-agreement early stop: returns `true` when
/// Round 1 already achieves `rater_agreement >= threshold`, the top candidate passes
/// `min_quality`, and its consensus lead over #2 is at least `min_score_gap`.
#[must_use]
pub fn early_stop_round1(
    round: u8,
    rater_agreement: f64,
    top_quality: f64,
    min_quality: f64,
    consensus_gap: f64,
    min_score_gap: f64,
    threshold: Option<f64>,
) -> bool {
    round == 1
        && threshold.is_some_and(|bar| rater_agreement >= bar)
        && top_quality >= min_quality
        && consensus_gap >= min_score_gap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(rank: u8, model: &str) -> ProducerGroup {
        ProducerGroup {
            rank,
            model_ids: vec![model.to_string()],
        }
    }

    fn limits() -> Limits {
        Limits {
            max_rounds: 3,
            min_score_gap: 0.5,
            reviewer_add_below: 0.75,
        }
    }

    /// §14.1 test 30: at three candidates the ranking is compact, so the same order plus a
    /// `quality_score` Δ under 0.5 converges — the coarse `consensus_score` is not consulted.
    #[test]
    fn test30_compact_converges_on_the_same_ranking_and_a_small_quality_gap() {
        let previous = [group(0, "qwen"), group(1, "gemma"), group(1, "phi")];
        let after = AfterRound {
            round: 2,
            candidates: 3,
            previous: Some(&previous),
            current: &previous,
            quality_gap: Some(0.2),
            rater_agreement: 0.9,
        };

        assert_eq!(
            stop(&after, &limits(), false),
            Some(TerminationReason::Converged)
        );
        assert_eq!(
            stop(&after, &limits(), true),
            Some(TerminationReason::Converged),
            "convergence is decided before the budget arm"
        );

        let wide = AfterRound {
            quality_gap: Some(0.6),
            ..after
        };
        assert_eq!(
            stop(&wide, &limits(), false),
            None,
            "Δ is not under the gap"
        );

        let uneasy = AfterRound {
            rater_agreement: 0.7,
            ..after
        };
        assert_eq!(
            stop(&uneasy, &limits(), false),
            None,
            "r̄ is below the add bar"
        );

        let moved = [group(0, "gemma"), group(1, "qwen"), group(1, "phi")];
        let different = AfterRound {
            current: &moved,
            ..after
        };
        assert_eq!(stop(&different, &limits(), false), None);
    }

    /// §5: full mode asks only for the same ranking; the round cap and the budget then end a
    /// run that never settles, and the first round can never converge.
    #[test]
    fn full_mode_ignores_the_gap_and_the_round_cap_ends_an_unsettled_run() {
        let previous = [group(0, "qwen"), group(1, "gemma")];
        let after = AfterRound {
            round: 2,
            candidates: 4,
            previous: Some(&previous),
            current: &previous,
            quality_gap: None,
            rater_agreement: 0.1,
        };
        assert_eq!(
            stop(&after, &limits(), false),
            Some(TerminationReason::Converged)
        );

        let moved = [group(0, "gemma"), group(1, "qwen")];
        let unsettled = AfterRound {
            current: &moved,
            ..after
        };
        assert_eq!(stop(&unsettled, &limits(), false), None);
        assert_eq!(
            stop(
                &AfterRound {
                    round: 3,
                    ..unsettled
                },
                &limits(),
                false
            ),
            Some(TerminationReason::MaxRoundsReached)
        );
        assert_eq!(
            stop(&unsettled, &limits(), true),
            Some(TerminationReason::BudgetExhausted)
        );
        assert_eq!(
            stop(
                &AfterRound {
                    round: 1,
                    previous: None,
                    ..unsettled
                },
                &limits(),
                false
            ),
            None,
            "the first round has nothing to compare"
        );
    }

    #[test]
    fn early_stop_round1_triggers_only_when_all_bars_meet() {
        assert!(!early_stop_round1(1, 0.9, 8.5, 7.0, 2.0, 0.5, None));
        assert!(early_stop_round1(1, 0.9, 8.5, 7.0, 2.0, 0.5, Some(0.85)));
        assert!(!early_stop_round1(2, 0.9, 8.5, 7.0, 2.0, 0.5, Some(0.85)));
        assert!(!early_stop_round1(1, 0.8, 8.5, 7.0, 2.0, 0.5, Some(0.85)));
        assert!(!early_stop_round1(1, 0.9, 6.5, 7.0, 2.0, 0.5, Some(0.85)));
        assert!(!early_stop_round1(1, 0.9, 8.5, 7.0, 0.3, 0.5, Some(0.85)));
    }
}
