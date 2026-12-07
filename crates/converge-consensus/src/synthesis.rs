//! §4.7.1/§4.7.2 synthesis: pairwise win rates, the acceptance verdict and the fallback
//! chain.
//!
//! `S` is judged against the best two candidates separately, never in one combined set:
//! each reviewer ranks only its visible set, so a ranking without a candidate casts no vote
//! on that candidate's pair. [`Tally`] collects those votes and [`verdict`] applies the
//! §4.7.1 thresholds under the task's [`ConsensusMode`]; once synthesis is rejected
//! (`synthesis_rejected`) or never attempted (`RankOnly`), [`fallback`] walks §4.7.2.

use std::cmp::Ordering;

use converge_models::{Candidate, ConsensusMode, FinalSource, Flag, RankGroup, ValidationState};
use uuid::Uuid;

use crate::quality;

/// §4.7.1: one pair's votes — `S` against `C1` or against `C2`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    pub wins: u32,
    pub losses: u32,
    pub ties: u32,
}

impl Pair {
    /// `v`: the pair's observations (§4.7.1).
    fn votes(&self) -> u32 {
        self.wins + self.losses + self.ties
    }

    /// `win_rate = (wins + 0.5·ties) / v`; `None` while the pair has no vote.
    fn win_rate(&self) -> Option<f64> {
        (self.votes() > 0)
            .then(|| (f64::from(self.wins) + 0.5 * f64::from(self.ties)) / f64::from(self.votes()))
    }

    /// §4.7.1 acceptance bar: 0.5, raised to 1.0 while the pair has a single vote.
    fn bar(&self) -> f64 {
        if self.votes() < 2 { 1.0 } else { 0.5 }
    }
}

/// §4.7.1: the two pairs `S` is judged on.
#[derive(Debug, Default)]
pub struct Tally {
    pub c1: Pair,
    pub c2: Pair,
}

impl Tally {
    /// §4.7.1: one reviewer's vote. The lower `RankGroup` rank wins and an equal rank is a
    /// tie; a candidate missing from the ranking (the reviewer's own) leaves its pair
    /// untouched.
    pub fn observe(&mut self, ranking: &[RankGroup], s: Uuid, c1: Uuid, c2: Uuid) {
        let Some(s_rank) = rank(ranking, s) else {
            return;
        };
        for (pair, candidate) in [(&mut self.c1, c1), (&mut self.c2, c2)] {
            let Some(other) = rank(ranking, candidate) else {
                continue;
            };
            match s_rank.cmp(&other) {
                Ordering::Less => pair.wins += 1,
                Ordering::Greater => pair.losses += 1,
                Ordering::Equal => pair.ties += 1,
            }
        }
    }

    /// §4.7.1: `win_rate >= bar` against both — a 0.5 tie is enough on two or more votes
    /// and short of the bar on one (`synthesis_single_vote`); a pair without any vote
    /// rejects as `insufficient_synthesis_pairs`, a lost pair as `synthesis_rejected`.
    fn decide(&self) -> Verdict {
        let (Some(c1), Some(c2)) = (self.c1.win_rate(), self.c2.win_rate()) else {
            return Verdict {
                score: None,
                flags: vec![Flag::InsufficientSynthesisPairs],
            };
        };

        let (bar1, bar2) = (self.c1.bar(), self.c2.bar());
        let mut flags = Vec::new();
        if bar1 > 0.5 || bar2 > 0.5 {
            flags.push(Flag::SynthesisSingleVote);
        }
        if c1 < bar1 || c2 < bar2 {
            flags.push(Flag::SynthesisRejected);
            return Verdict { score: None, flags };
        }
        Verdict {
            score: Some(10.0 * (c1 + c2) / 2.0),
            flags,
        }
    }
}

/// §4.7.1: the synthesis decision. `score` is `consensus_score(S)` when `S` is accepted and
/// `None` when it is not.
#[derive(Debug)]
pub struct Verdict {
    pub score: Option<f64>,
    pub flags: Vec<Flag>,
}

/// §3.7/§4.7.1: the synthesis verdict for `mode`. `RankOnly` makes no synthesis call at
/// all, so it has no verdict, no `synthesis_*` flag and no `consensus_score(S)`; the
/// fallback chain runs instead.
#[must_use]
pub fn verdict(mode: ConsensusMode, tally: &Tally) -> Option<Verdict> {
    (mode == ConsensusMode::Hybrid).then(|| tally.decide())
}

/// §4.7.2 steps 2–4: the final answer once synthesis is unavailable — rejected or
/// `RankOnly`. `ordered` is the §4.2.7 order with each candidate's `quality_score`; the
/// first candidate whose validator did not fail and whose score reaches
/// `minimum_quality_score` is the `Fallback`, and if none does, the highest score is the
/// `BestCandidate` (whose `Low` band and `quality_gate_failed` come from
/// [`quality::gate`]). Ties keep the earlier candidate. Step 5, no candidates at all, is
/// the caller's `InsufficientCandidates`.
#[must_use]
pub fn fallback(
    ordered: &[(Candidate, f64)],
    minimum_quality_score: f64,
) -> Option<(&Candidate, FinalSource)> {
    let mut best: Option<(&Candidate, f64)> = None;
    for (candidate, score) in ordered {
        let validation_failed = candidate
            .validation
            .as_ref()
            .is_some_and(|validation| validation.status == ValidationState::Failed);
        if !validation_failed && quality::gate(*score, minimum_quality_score).is_none() {
            return Some((candidate, FinalSource::Fallback));
        }
        if best.is_none_or(|(_, best_score)| *score > best_score) {
            best = Some((candidate, *score));
        }
    }
    best.map(|(candidate, _)| (candidate, FinalSource::BestCandidate))
}

fn rank(ranking: &[RankGroup], candidate: Uuid) -> Option<u8> {
    ranking
        .iter()
        .find(|group| group.candidate_ids.contains(&candidate))
        .map(|group| group.rank)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use converge_models::{CandidateKind, FinishReason, TokenUsage, ValidationStatus};

    fn ids() -> (Uuid, Uuid, Uuid) {
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4())
    }

    /// One single-candidate group per entry, in the given rank order.
    fn ranking(entries: &[(Uuid, u8)]) -> Vec<RankGroup> {
        entries
            .iter()
            .map(|(candidate, rank)| RankGroup {
                rank: *rank,
                candidate_ids: vec![*candidate],
            })
            .collect()
    }

    fn candidate(id: Uuid, validation: Option<ValidationStatus>) -> Candidate {
        Candidate {
            id,
            run_id: Uuid::new_v4(),
            round: 1,
            model_id: "qwen".to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: "answer".to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation,
            token_usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
            },
            latency_ms: 120,
            created_at: Utc::now(),
        }
    }

    fn validation(status: ValidationState) -> Option<ValidationStatus> {
        Some(ValidationStatus {
            status,
            checks: vec![],
        })
    }

    /// §14.1 test 13: both reviewers prefer `C1`, so `(S, C1)` is lost and the synthesis is
    /// rejected; the chain then takes the first candidate that passes the gate and the
    /// validator.
    #[test]
    fn a_lost_pair_rejects_the_synthesis_and_the_fallback_walk_takes_over() {
        let (s, c1, c2) = ids();
        let mut tally = Tally::default();
        for _ in 0..2 {
            tally.observe(&ranking(&[(c1, 0), (s, 1)]), s, c1, c2);
            tally.observe(&ranking(&[(s, 0), (c2, 1)]), s, c1, c2);
        }

        let decision = verdict(ConsensusMode::Hybrid, &tally).unwrap();
        assert_eq!(decision.score, None);
        assert_eq!(decision.flags, [Flag::SynthesisRejected]);

        let failed = candidate(c1, validation(ValidationState::Failed));
        let passed = candidate(c2, validation(ValidationState::Passed));
        let ordered = [(failed, 9.0), (passed, 8.0)];
        let picked = fallback(&ordered, 7.0).unwrap();
        assert_eq!(
            picked.0.id, c2,
            "C1's validator failed, so the walk moves on"
        );
        assert_eq!(picked.1, FinalSource::Fallback);
    }

    /// §4.7.2 step 4: nothing passes, so the best `quality_score` becomes final and the
    /// earlier candidate keeps the tie.
    #[test]
    fn without_a_passing_candidate_the_best_quality_score_wins() {
        let (first, second, third) = ids();
        let ordered = [
            (candidate(first, None), 6.8),
            (candidate(second, validation(ValidationState::Passed)), 6.8),
            (candidate(third, None), 6.1),
        ];

        let picked = fallback(&ordered, 7.0).unwrap();
        assert_eq!(picked.0.id, first);
        assert_eq!(picked.1, FinalSource::BestCandidate);
        assert_eq!(fallback(&[], 7.0).map(|(_, source)| source), None);
    }

    /// §14.1 test 27: at `a = 3` each pair carries a single vote, which is flagged and
    /// raises that pair's bar to `win_rate = 1.0` — a tie is no longer enough.
    #[test]
    fn one_vote_per_pair_is_flagged_and_needs_a_full_win() {
        let (s, c1, c2) = ids();
        let mut tally = Tally::default();
        tally.observe(&ranking(&[(s, 0), (c2, 1)]), s, c1, c2);
        tally.observe(&ranking(&[(s, 0), (c1, 1)]), s, c1, c2);

        let decision = verdict(ConsensusMode::Hybrid, &tally).unwrap();
        assert_eq!(decision.flags, [Flag::SynthesisSingleVote]);
        assert_eq!(decision.score, Some(10.0), "both pairs won outright");

        let (s, c1, c2) = ids();
        let mut tally = Tally::default();
        tally.observe(&ranking(&[(s, 0), (c1, 0)]), s, c1, c2);
        tally.observe(&ranking(&[(s, 0), (c2, 1)]), s, c1, c2);

        let decision = verdict(ConsensusMode::Hybrid, &tally).unwrap();
        assert_eq!(
            decision.flags,
            [Flag::SynthesisSingleVote, Flag::SynthesisRejected],
            "0.5 is short of the single-vote bar"
        );
        assert_eq!(decision.score, None);
    }

    /// §4.7.1: a pair nobody voted on cannot be judged, and `RankOnly` never synthesises at
    /// all — no verdict, no `synthesis_*` flag (§14.1 test 36).
    #[test]
    fn a_pair_without_a_vote_is_insufficient_and_rank_only_never_synthesises() {
        let (s, c1, c2) = ids();
        let mut tally = Tally::default();
        tally.observe(&ranking(&[(s, 0), (c1, 1)]), s, c1, c2);

        let decision = verdict(ConsensusMode::Hybrid, &tally).unwrap();
        assert_eq!(decision.flags, [Flag::InsufficientSynthesisPairs]);
        assert_eq!(decision.score, None);

        let full = Tally {
            c1: Pair {
                wins: 2,
                ..Pair::default()
            },
            c2: Pair {
                wins: 2,
                ..Pair::default()
            },
        };
        assert!(verdict(ConsensusMode::Hybrid, &full).is_some());
        assert!(verdict(ConsensusMode::RankOnly, &full).is_none());
    }
}
