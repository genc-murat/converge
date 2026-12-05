//! The §3.4 visible set: which candidates a reviewer sees, and in which order.
//!
//! The reviewer's own candidate never enters the view; the ban is enforced here, not in
//! the prompt (§3.4). A view holds `n_j = min(3, actual_candidates − 1)` candidates —
//! 3 in full mode, 2 in compact mode — namely the first `n_j − 1` of the deterministic
//! order plus the rotation candidate that keeps the bottom of the order under review, so
//! no candidate is left with zero reviewers (§14.1 tests 6, 25, 39). The returned order
//! is the presentation order: the same set reaches the reviewer in a per-reviewer
//! permutation, so a fixed position cannot bias the ranking, and that order is exactly
//! what `review_sessions.visible_candidates` records (§3.4; the row itself is written by
//! `P3-09`).

use converge_models::Candidate;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// `n_j = min(3, actual_candidates − 1)` (§3.4).
const MAX_VISIBLE: usize = 3;

/// The identity one reviewer's view is derived from (§3.4, §6.4).
#[derive(Debug, Clone, Copy)]
pub struct ReviewerView<'a> {
    pub run_id: Uuid,
    pub round: u8,
    /// `general.seed` of the run; it seeds the reviewer's presentation order.
    pub seed: u64,
    /// `ModelConfig.id` of the reviewer. The candidate carrying this `model_id` is the
    /// reviewer's own and stays outside its view.
    pub reviewer_id: &'a str,
}

impl ReviewerView<'_> {
    /// The candidates this reviewer sees, in presentation order (§3.4).
    ///
    /// `score` is the key of the deterministic order: the previous round's
    /// `consensus_score` descending, ties by `candidate_id` ascending; on the first
    /// round the producer's selection utility `U` plays that role (§3.2).
    pub fn visible_set<'c>(
        &self,
        candidates: &'c [Candidate],
        score: impl Fn(&Candidate) -> f64,
    ) -> Vec<&'c Candidate> {
        // Each score is read once, so an expensive key costs no more than one pass.
        let mut keyed: Vec<(f64, &Candidate)> = candidates
            .iter()
            .map(|candidate| (score(candidate), candidate))
            .collect();
        keyed.sort_by(|left, right| {
            right
                .0
                .total_cmp(&left.0)
                .then_with(|| left.1.id.cmp(&right.1.id))
        });
        let ordered: Vec<&Candidate> = keyed.into_iter().map(|(_, candidate)| candidate).collect();

        let visible = ordered.len().saturating_sub(1).min(MAX_VISIBLE);
        let own = ordered
            .iter()
            .position(|candidate| candidate.model_id == self.reviewer_id);
        // §3.4: the external pool is every candidate but the reviewer's own.
        let external: Vec<&Candidate> = ordered
            .iter()
            .enumerate()
            .filter(|(position, _)| Some(*position) != own)
            .map(|(_, candidate)| *candidate)
            .collect();

        let mut view: Vec<&Candidate> = match own {
            // A reviewer whose generation failed has no candidate and no rotation slot:
            // its view is the first `n_j` candidates (§3.4).
            None => external.iter().take(visible).copied().collect(),
            Some(position) => {
                // The own candidate is out of `external`, so the prefix fits by
                // construction: `n_j − 1 ≤ actual_candidates − 2`.
                let (fixed, rest) = external.split_at(visible.saturating_sub(1));
                let mut view = fixed.to_vec();
                if !rest.is_empty() {
                    // §3.4: the `k mod (actual_candidates − n_j)` candidate of what the
                    // fixed prefix leaves, where `k` is the reviewer's own position.
                    view.push(rest[position % rest.len()]);
                }
                view
            }
        };
        view.shuffle(&mut self.rng());
        view
    }

    /// §6.4: `seed ^ SHA-256(run_id, round, reviewer_id)` focuses the run seed on one
    /// reviewer, so its presentation order is reproducible and independent of the rest.
    fn rng(&self) -> StdRng {
        let mut digest = Sha256::new();
        digest.update(self.run_id.as_bytes());
        digest.update([self.round]);
        digest.update(self.reviewer_id.as_bytes());
        let digest = digest.finalize();
        let mut key = [0u8; 8];
        key.copy_from_slice(&digest[..8]);
        StdRng::seed_from_u64(self.seed ^ u64::from_le_bytes(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use converge_models::{CandidateKind, FinishReason, TokenUsage};
    use std::collections::{HashMap, HashSet};

    fn candidate(model_id: &str) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            round: 1,
            model_id: model_id.to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: format!("answer from {model_id}"),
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

    /// `m0` … `m{count-1}`, best first under [`descending`].
    fn portfolio(count: usize) -> Vec<Candidate> {
        (0..count)
            .map(|index| candidate(&format!("m{index}")))
            .collect()
    }

    /// The deterministic order of a portfolio: `m0` first, `m{count-1}` last.
    fn descending(candidates: &[Candidate]) -> HashMap<Uuid, f64> {
        candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| (candidate.id, (candidates.len() - index) as f64))
            .collect()
    }

    /// One run of round 1: the reviewers differ only in their model id.
    fn run(reviewer_id: &str) -> ReviewerView<'_> {
        ReviewerView {
            run_id: Uuid::from_u128(7),
            round: 1,
            seed: 42,
            reviewer_id,
        }
    }

    fn view<'a>(
        reviewer_id: &str,
        candidates: &'a [Candidate],
        scores: &HashMap<Uuid, f64>,
    ) -> Vec<&'a Candidate> {
        run(reviewer_id).visible_set(candidates, |candidate| scores[&candidate.id])
    }

    fn ids(view: &[&Candidate]) -> Vec<Uuid> {
        view.iter().map(|candidate| candidate.id).collect()
    }

    fn set(view: &[&Candidate]) -> HashSet<Uuid> {
        ids(view).into_iter().collect()
    }

    /// §14.1 test 6: no reviewer ever sees the candidate it produced.
    #[test]
    fn test6_a_reviewer_never_sees_its_own_candidate() {
        let candidates = portfolio(5);
        let scores = descending(&candidates);

        for (index, own) in candidates.iter().enumerate() {
            let view = view(&format!("m{index}"), &candidates, &scores);
            assert_eq!(view.len(), 3, "n_j = 3 in full mode");
            assert!(
                !ids(&view).contains(&own.id),
                "reviewer m{index} sees its own candidate"
            );
        }
    }

    /// §14.1 test 25: with `m > 4` the selection is deterministic, the presentation
    /// order is the recorded `visible_candidates` order, and it is a per-reviewer
    /// permutation rather than the selection order itself.
    #[test]
    fn test25_more_than_four_candidates_are_selected_deterministically() {
        let candidates = portfolio(5);
        let scores = descending(&candidates);
        let first = view("m2", &candidates, &scores);
        let recorded = ids(&first);

        // The same run, round and reviewer produce the same recorded order.
        let again = view("m2", &candidates, &scores);
        assert_eq!(ids(&again), recorded, "the selection is deterministic");

        // §3.4 selection: the best `n_j − 1` candidates plus the rotation candidate,
        // which for the reviewer at position 2 is the fourth candidate (`2 mod 2`).
        let expected: HashSet<Uuid> = [candidates[0].id, candidates[1].id, candidates[3].id]
            .into_iter()
            .collect();
        assert_eq!(set(&first), expected);

        // Within one run the reviewers differ only in their model id, and their
        // presentation orders differ with it.
        let others: Vec<Vec<Uuid>> = (0..5)
            .map(|index| ids(&view(&format!("m{index}"), &candidates, &scores)))
            .collect();
        assert!(
            others.windows(2).any(|pair| pair[0] != pair[1]),
            "the presentation order is per reviewer: {others:?}"
        );
    }

    /// §14.1 test 39: at `a = 5` the rotation leaves no candidate without a reviewer.
    #[test]
    fn test39_every_candidate_is_visible_to_some_reviewer() {
        let candidates = portfolio(5);
        let scores = descending(&candidates);

        let mut seen = HashSet::new();
        for index in 0..5 {
            seen.extend(ids(&view(&format!("m{index}"), &candidates, &scores)));
        }
        for (index, expected) in candidates.iter().enumerate() {
            assert!(
                seen.contains(&expected.id),
                "candidate m{index} is seen by no reviewer"
            );
        }
        assert_eq!(seen.len(), 5);
    }

    /// §3.4: `n_j` follows the evaluation mode — 2 in compact mode, 3 in full mode — and
    /// a reviewer without a candidate takes the first `n_j`.
    #[test]
    fn the_view_size_follows_the_mode_and_a_failed_generation_skips_rotation() {
        let compact = portfolio(3);
        let compact_scores = descending(&compact);
        let compact_view = view("m1", &compact, &compact_scores);
        assert_eq!(compact_view.len(), 2, "n_j = 2 in compact mode");
        assert!(!ids(&compact_view).contains(&compact[1].id));

        let full = portfolio(4);
        let full_scores = descending(&full);
        let full_view = view("m1", &full, &full_scores);
        assert_eq!(full_view.len(), 3, "full mode sees every other candidate");

        // A model whose generation failed has no candidate and no rotation slot.
        let five = portfolio(5);
        let five_scores = descending(&five);
        let ghost_view = view("ghost", &five, &five_scores);
        let expected: HashSet<Uuid> = five[..3].iter().map(|candidate| candidate.id).collect();
        assert_eq!(set(&ghost_view), expected);
    }
}
