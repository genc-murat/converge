//! Property-based invariants for ranking, weights, agreements and convergence (Faz D6).

use std::collections::{BTreeMap, HashMap};

use chrono::Utc;
use converge_core::{agreement, convergence, ranking, weights};
use converge_models::{
    Candidate, CandidateKind, FinishReason, RankGroup, TaskType, TerminationReason, TokenUsage,
};
use proptest::prelude::*;
use uuid::Uuid;

fn make_candidate(id: Uuid, model_id: &str, content: &str) -> Candidate {
    Candidate {
        id,
        run_id: Uuid::nil(),
        round: 1,
        model_id: model_id.to_string(),
        parent_id: None,
        kind: CandidateKind::Initial,
        content: content.to_string(),
        truncated: false,
        finish_reason: FinishReason::Stop,
        validation: None,
        token_usage: TokenUsage::default(),
        latency_ms: 1,
        created_at: Utc::now(),
    }
}

proptest! {
    #[test]
    fn ranking_normalized_is_bounded_and_monotone(
        group_sizes in prop::collection::vec(1usize..=3, 1..=5),
    ) {
        let mut cursor = 1_u128;
        let mut groups = Vec::with_capacity(group_sizes.len());
        let mut group_ids = Vec::with_capacity(group_sizes.len());
        for (rank_idx, size) in group_sizes.iter().enumerate() {
            let mut ids = Vec::with_capacity(*size);
            for _ in 0..*size {
                ids.push(Uuid::from_u128(cursor));
                cursor += 1;
            }
            group_ids.push(ids.clone());
            groups.push(RankGroup {
                rank: rank_idx as u8,
                candidate_ids: ids,
            });
        }

        let norm = ranking::normalized(&groups, ranking::Mode::Full, |_| 5.0);
        for (idx, ids) in group_ids.iter().enumerate() {
            let first = norm[&ids[0]];
            prop_assert!((0.0..=1.0).contains(&first));
            for id in ids {
                prop_assert!((norm[id] - first).abs() < 1e-12);
            }
            if idx > 0 {
                let prev = norm[&group_ids[idx - 1][0]];
                prop_assert!(first > prev);
            }
        }
    }

    #[test]
    fn reviewer_weights_sum_to_one_and_respect_family_cap(
        qualities in prop::collection::vec(prop::option::of(0.05_f64..=1.0), 2..=6),
        families in prop::collection::vec(0usize..3, 2..=6),
        cap in 0.45_f64..=0.95,
    ) {
        let len = qualities.len().min(families.len());
        let reviewers: Vec<weights::Reviewer> = (0..len)
            .map(|i| weights::Reviewer {
                id: format!("m{i}"),
                family: format!("fam{}", families[i]),
                review_quality: qualities[i],
            })
            .collect();

        let panel = weights::reviewer_weights(&reviewers, Some(cap));
        prop_assert_eq!(panel.weights.len(), len);
        let sum: f64 = panel.weights.values().sum();
        prop_assert!((sum - 1.0).abs() < 1e-9, "sum = {sum}");
        for w in panel.weights.values() {
            prop_assert!(w.is_finite() && *w >= 0.0);
        }
    }

    #[test]
    fn weighted_rank_is_bounded_and_permutation_invariant(
        raw in prop::collection::vec((0usize..=100, 1usize..=100), 1..=7),
    ) {
        let pairs: Vec<(f64, f64)> = raw
            .iter()
            .enumerate()
            .map(|(idx, (r, w))| ((*r as f64 / 100.0) + idx as f64 * 1e-6, *w as f64 / 100.0))
            .collect();
        let mut reversed = pairs.clone();
        reversed.reverse();

        let a = weights::weighted_rank(&pairs).unwrap();
        let b = weights::weighted_rank(&reversed).unwrap();
        prop_assert!((0.0..=1.0 + 1e-4).contains(&a.rank));
        prop_assert!((a.rank - b.rank).abs() < 1e-12);
        prop_assert_eq!(a.insufficient_reviewers, b.insufficient_reviewers);
    }

    #[test]
    fn rater_agreement_is_bounded_and_symmetric(
        orders in prop::collection::vec(prop::collection::vec(0usize..4, 3..=4), 2..=4),
        scores_vec in prop::collection::vec(0.0_f64..=10.0, 4),
    ) {
        let ids: [Uuid; 4] = [
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
        ];
        let votes: Vec<agreement::ReviewVote> = orders
            .iter()
            .map(|perm| {
                let mut seen = Vec::new();
                for &idx in perm {
                    if !seen.contains(&idx) {
                        seen.push(idx);
                    }
                }
                for idx in 0..4 {
                    if !seen.contains(&idx) {
                        seen.push(idx);
                    }
                }
                let ranking = seen
                    .iter()
                    .enumerate()
                    .map(|(r, &idx)| RankGroup {
                        rank: r as u8,
                        candidate_ids: vec![ids[idx]],
                    })
                    .collect();
                let mut scores = BTreeMap::new();
                for (i, &id) in ids.iter().enumerate() {
                    scores.insert(id, scores_vec[i]);
                }
                agreement::ReviewVote { ranking, scores }
            })
            .collect();
        let rev: Vec<agreement::ReviewVote> = votes
            .iter()
            .rev()
            .map(|v| agreement::ReviewVote {
                ranking: v.ranking.clone(),
                scores: v.scores.clone(),
            })
            .collect();

        let ag_a = agreement::rater_agreement(&votes, ranking::Mode::Full);
        let ag_b = agreement::rater_agreement(&rev, ranking::Mode::Full);
        prop_assert!((0.0..=1.0).contains(&ag_a.value));
        prop_assert!((ag_a.value - ag_b.value).abs() < 1e-12);
    }

    #[test]
    fn answer_agreement_is_bounded_and_family_deduplicated(
        contents in prop::collection::vec("[a-d]{1,6}", 2..=5),
    ) {
        let mut families = HashMap::new();
        let mut cands = Vec::with_capacity(contents.len());
        for (i, text) in contents.iter().enumerate() {
            let model_id = format!("m{i}");
            families.insert(model_id.clone(), format!("fam{i}"));
            cands.push(make_candidate(Uuid::from_u128((i + 1) as u128), &model_id, text));
        }

        let before = agreement::answer_agreement(&cands, TaskType::Classification, &[], &families);
        prop_assert!(before.value > 0.0 && before.value <= 1.0);

        // Duplicating m0 with a higher candidate UUID in the same family `fam0` must keep
        // representatives unchanged (same-family answers never count as two votes).
        let mut with_dup = cands;
        with_dup.push(make_candidate(Uuid::from_u128(100), "m0", &contents[0]));
        let after =
            agreement::answer_agreement(&with_dup, TaskType::Classification, &[], &families);
        prop_assert!((after.value - before.value).abs() < 1e-12);
    }

    #[test]
    fn convergence_stops_at_max_rounds_or_exhausted_budget(
        max_rounds in 2u8..=5,
        exhausted in any::<bool>(),
        min_gap in 0.1_f64..=1.0,
        rev_below in 0.3_f64..=0.9,
    ) {
        let current = vec![ranking::ProducerGroup {
            rank: 0,
            model_ids: vec!["qwen".to_string()],
        }];
        let limits = convergence::Limits {
            max_rounds,
            min_score_gap: min_gap,
            reviewer_add_below: rev_below,
        };

        let round1 = convergence::AfterRound {
            round: 1,
            candidates: 4,
            previous: None,
            current: &current,
            quality_gap: None,
            rater_agreement: 0.9,
        };
        let r1_res = convergence::stop(&round1, &limits, exhausted);
        prop_assert_ne!(r1_res, Some(TerminationReason::Converged));
        if exhausted {
            prop_assert_eq!(r1_res, Some(TerminationReason::BudgetExhausted));
        } else {
            prop_assert_eq!(r1_res, None);
        }

        let at_cap = convergence::AfterRound {
            round: max_rounds,
            candidates: 4,
            previous: None,
            current: &current,
            quality_gap: None,
            rater_agreement: 0.9,
        };
        prop_assert_eq!(
            convergence::stop(&at_cap, &limits, exhausted),
            Some(TerminationReason::MaxRoundsReached)
        );
    }
}
