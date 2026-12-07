//! The reviewer pool and its deterministic selection (DESIGN §3.4, §3.5).
//!
//! A candidate's pool is the enabled models minus its own producer (§3.4 rule 1), kept in
//! `U` descending and `model_id` ascending order (rule 4), so a round assigns the same
//! reviewers to the same candidate. [`Pool::assign`] takes the initial panel, preferring a
//! family not yet on it and reporting `reviewer_diversity_limited` when a same-family
//! reviewer had to fill a slot anyway (rule 3); [`Pool::renew`] is the replacement and
//! top-up path and reports `reviewer_pool_exhausted` only when the need arose and nothing
//! was left (§3.5). `insufficient_reviewers` is the caller's reading of an assignment
//! shorter than `minimum_reviewers`: one reviewer keeps the candidate with a band step
//! down, none eliminates it.
//!
//! `reviewer_diversity_limited` is raised here at selection time and again by
//! `weights::Panel` on the finished panel's composition (§4.2.3). The two are thresholds
//! of one idea, not one predicate: a panel drawn from two families can still have needed a
//! repeat (flagged here, not there), and a lone reviewer is one family to the panel while
//! having no family to share here. Both readings are informational and the run's flag list
//! takes either.

use std::collections::BTreeSet;

use converge_models::Flag;
use uuid::Uuid;

/// One model that may review this round (§3.4 rule 1).
#[derive(Debug, Clone)]
pub struct Reviewer {
    pub id: String,
    pub family: String,
    /// `U` from the utility module; rule 4 orders by it.
    pub utility: f64,
}

/// §3.4 rules 1–4: the round's reviewers, ordered once so selection needs no sorting.
#[derive(Debug)]
pub struct Pool {
    models: Vec<Reviewer>,
}

/// §4.7.1: the synthesis panel. `S` itself is added by the caller, which is why the sets
/// here carry `C1` and `C2` only.
#[derive(Debug)]
pub struct Synthesis {
    /// The producer of `S`: the highest `U` model owning neither `C1` nor `C2`.
    pub synthesizer: String,
    pub reviewers: Vec<SynthesisReviewer>,
}

/// §4.7.1: one synthesis reviewer and the best candidates it ranks beside `S`.
#[derive(Debug)]
pub struct SynthesisReviewer {
    pub id: String,
    /// `C1` and `C2` minus the reviewer's own candidate.
    pub sees: Vec<Uuid>,
}

/// §3.4 rule 3: one candidate's initial panel.
#[derive(Debug)]
pub struct Assignment {
    /// `ModelConfig.id` in selection order.
    pub reviewers: Vec<String>,
    /// `reviewer_diversity_limited` at selection time: a slot had no fresh family left.
    pub diversity_limited: bool,
}

impl Pool {
    #[must_use]
    pub fn new(mut models: Vec<Reviewer>) -> Self {
        models.sort_by(|left, right| {
            right
                .utility
                .total_cmp(&left.utility)
                .then_with(|| left.id.cmp(&right.id))
        });
        Self { models }
    }

    /// §3.4 rules 1–4: reviewers for `owner`'s candidate, at most
    /// `min(minimum_reviewers, max_reviewers, pool)`, each preferring a fresh family.
    #[must_use]
    pub fn assign(&self, owner: &str, minimum: usize, maximum: usize) -> Assignment {
        let eligible: Vec<&Reviewer> = self
            .models
            .iter()
            .filter(|model| model.id != owner)
            .collect();
        let target = minimum.min(maximum).min(eligible.len());

        let mut reviewers: Vec<&Reviewer> = Vec::with_capacity(target);
        let mut families: BTreeSet<&str> = BTreeSet::new();
        let mut diversity_limited = false;
        while reviewers.len() < target {
            let fresh = eligible.iter().copied().find(|model| {
                !reviewers.iter().any(|picked| picked.id == model.id)
                    && !families.contains(model.family.as_str())
            });
            let next = fresh.or_else(|| {
                // §3.4 rule 3: no other family is left, so a repeat fills the slot.
                diversity_limited = true;
                eligible
                    .iter()
                    .copied()
                    .find(|model| !reviewers.iter().any(|picked| picked.id == model.id))
            });
            let Some(model) = next else { break };
            families.insert(model.family.as_str());
            reviewers.push(model);
        }

        Assignment {
            reviewers: reviewers
                .into_iter()
                .map(|model| model.id.clone())
                .collect(),
            diversity_limited,
        }
    }

    /// §4.7.1: the synthesizer and its reviewers for `candidates` successful candidates.
    /// `producers` carries the active set's `model_id`s: the synthesizer is chosen among
    /// **them** (rule 1), so an enabled model that produced nothing cannot synthesize even
    /// when its `U` is higher. It owns neither `C1` nor `C2` either (rule 2), which keeps
    /// both owners free to review. The reviewers then come from the whole pool minus the
    /// synthesizer (rule 3), the pair's owners filling the first seats so both `(S, C1)`
    /// and `(S, C2)` are seen, the rest in pool order up to `min(3, a−1)`.
    #[must_use]
    pub fn synthesis(
        &self,
        producers: &[&str],
        c1: (Uuid, &str),
        c2: (Uuid, &str),
        candidates: usize,
    ) -> Option<Synthesis> {
        let synthesizer = self.models.iter().find(|model| {
            producers.contains(&model.id.as_str()) && model.id != c1.1 && model.id != c2.1
        })?;
        let seats = candidates.saturating_sub(1).min(3);
        let mut ids: Vec<&str> = [c1.1, c2.1].into_iter().take(seats).collect();
        for model in &self.models {
            if ids.len() >= seats {
                break;
            }
            if model.id != synthesizer.id && !ids.contains(&model.id.as_str()) {
                ids.push(model.id.as_str());
            }
        }

        Some(Synthesis {
            synthesizer: synthesizer.id.clone(),
            reviewers: ids
                .into_iter()
                .map(|id| SynthesisReviewer {
                    id: id.to_string(),
                    sees: [c1, c2]
                        .into_iter()
                        .filter(|(_, owner)| *owner != id)
                        .map(|(candidate, _)| candidate)
                        .collect(),
                })
                .collect(),
        })
    }

    /// §3.4 rules 6–7 / §3.5: the highest-`U` model not yet on the candidate — a
    /// replacement after a failed request (`reviewer_replaced`) or a top-up for low
    /// confidence. The error is the flag: the need arose and the pool had nothing left. A
    /// static small pool is no reason by itself, so `assign` never reports it.
    pub fn renew<'a>(&'a self, owner: &str, assigned: &[String]) -> Result<&'a str, Flag> {
        self.models
            .iter()
            .find(|model| model.id != owner && !assigned.contains(&model.id))
            .map(|model| model.id.as_str())
            .ok_or(Flag::ReviewerPoolExhausted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviewer(id: &str, family: &str, utility: f64) -> Reviewer {
        Reviewer {
            id: id.to_string(),
            family: family.to_string(),
            utility,
        }
    }

    fn pool() -> Pool {
        Pool::new(vec![
            reviewer("phi", "phi", 0.4),
            reviewer("gemma", "gemma", 0.9),
            reviewer("llama", "llama", 0.7),
            reviewer("qwen", "qwen", 0.9),
        ])
    }

    /// Every model of [`pool`] produced a candidate.
    const PRODUCERS: [&str; 4] = ["phi", "gemma", "llama", "qwen"];

    /// §3.4 rules 1 and 4: the candidate's own model is never assigned, and the order is
    /// `U` descending with ties by `model_id` ascending.
    #[test]
    fn the_owner_is_out_and_the_order_is_utility_then_id() {
        let assignment = pool().assign("phi", 2, 3);
        assert_eq!(
            assignment.reviewers,
            ["gemma", "qwen"],
            "0.9 beats 0.7 and gemma < qwen"
        );
        assert!(!assignment.diversity_limited);

        assert_eq!(pool().assign("gemma", 1, 3).reviewers, ["qwen"]);
    }

    /// §3.4 rule 3: a family not yet on the panel wins over a higher `U`, and a forced
    /// repeat reports `reviewer_diversity_limited`.
    #[test]
    fn a_fresh_family_beats_a_higher_utility_and_a_forced_repeat_is_reported() {
        let diverse = Pool::new(vec![
            reviewer("phi", "phi", 0.9),
            reviewer("phi2", "phi", 0.8),
            reviewer("gemma", "gemma", 0.5),
        ]);
        let assignment = diverse.assign("llama", 2, 3);
        assert_eq!(assignment.reviewers, ["phi", "gemma"]);
        assert!(!assignment.diversity_limited);

        let single = Pool::new(vec![
            reviewer("phi", "phi", 0.9),
            reviewer("phi2", "phi", 0.8),
        ]);
        let assignment = single.assign("llama", 2, 3);
        assert_eq!(assignment.reviewers, ["phi", "phi2"]);
        assert!(assignment.diversity_limited, "one family in the pool");
    }

    /// §3.4 rule 2: `max_reviewers` caps the panel, and a pool smaller than
    /// `minimum_reviewers` gives what it has for the caller to read.
    #[test]
    fn the_maximum_caps_the_panel_and_a_short_pool_gives_what_it_has() {
        assert_eq!(pool().assign("phi", 2, 1).reviewers, ["gemma"]);

        let small = Pool::new(vec![
            reviewer("phi", "phi", 0.9),
            reviewer("gemma", "gemma", 0.4),
        ]);
        let assignment = small.assign("phi", 2, 3);
        assert_eq!(assignment.reviewers, ["gemma"]);
        assert!(
            !assignment.diversity_limited,
            "a lone reviewer shares no family"
        );
    }

    /// §3.4 rules 6–7 / §3.5: renewal hands out an unused reviewer and stops with
    /// `reviewer_pool_exhausted` once every model has been on the candidate.
    #[test]
    fn renewal_skips_assigned_reviewers_and_reports_an_exhausted_pool() {
        assert_eq!(pool().renew("llama", &[]), Ok("gemma"));

        let assigned = vec!["gemma".to_string()];
        assert_eq!(pool().renew("llama", &assigned), Ok("qwen"));

        let assigned = ["phi", "gemma", "llama", "qwen"].map(str::to_string);
        assert_eq!(
            pool().renew("llama", &assigned),
            Err(Flag::ReviewerPoolExhausted)
        );
        assert_eq!(
            pool().renew("gemma", &[]),
            Ok("qwen"),
            "the owner is skipped"
        );
    }

    /// §4.7.1 rule 2: the synthesizer is the best model owning neither `C1` nor `C2`, so
    /// both owners stay free to review.
    #[test]
    fn the_synthesizer_owns_neither_of_the_top_two_candidates() {
        let c1 = (Uuid::new_v4(), "gemma");
        let c2 = (Uuid::new_v4(), "qwen");

        let synthesis = pool().synthesis(&PRODUCERS, c1, c2, 4).unwrap();

        assert_eq!(synthesis.synthesizer, "llama", "the 0.9 owners are skipped");
        assert_eq!(
            synthesis
                .reviewers
                .iter()
                .map(|reviewer| reviewer.id.as_str())
                .collect::<Vec<_>>(),
            ["gemma", "qwen", "phi"],
            "owners first, then the pool order without the synthesizer"
        );
    }

    /// §14.1 test 40: at `a = 4` the third reviewer sees everything, so `(S, C1)` and
    /// `(S, C2)` each get two observations.
    #[test]
    fn four_candidates_cover_both_pairs_twice() {
        let c1 = (Uuid::new_v4(), "gemma");
        let c2 = (Uuid::new_v4(), "qwen");
        let synthesis = pool().synthesis(&PRODUCERS, c1, c2, 4).unwrap();

        let coverage = |candidate: Uuid| {
            synthesis
                .reviewers
                .iter()
                .filter(|reviewer| reviewer.sees.contains(&candidate))
                .count()
        };
        assert_eq!(coverage(c1.0), 2, "(S, C1)");
        assert_eq!(coverage(c2.0), 2, "(S, C2)");
        assert_eq!(
            synthesis.reviewers[0].sees,
            [c2.0],
            "C1's owner ranks C2 only"
        );
        assert_eq!(
            synthesis.reviewers[1].sees,
            [c1.0],
            "C2's owner ranks C1 only"
        );
    }

    /// §4.7.1: at `a = 3` the two owners are the whole panel, one vote per pair; a pool
    /// without a third producer has no synthesizer to pick.
    #[test]
    fn three_candidates_give_one_vote_per_pair_and_a_short_pool_has_no_synthesizer() {
        let c1 = (Uuid::new_v4(), "gemma");
        let c2 = (Uuid::new_v4(), "qwen");

        assert_eq!(
            pool()
                .synthesis(&PRODUCERS, c1, c2, 3)
                .unwrap()
                .reviewers
                .len(),
            2
        );

        let owners = Pool::new(vec![
            reviewer("gemma", "gemma", 0.9),
            reviewer("qwen", "qwen", 0.9),
        ]);
        assert!(owners.synthesis(&["gemma", "qwen"], c1, c2, 3).is_none());
    }

    /// §4.7.1 rules 1–3: the synthesizer has to be a producer, so a higher-`U` model that
    /// produced nothing is passed over — yet it may still review, because the reviewers
    /// come from the pool, not from the producers.
    #[test]
    fn a_model_without_a_candidate_cannot_synthesize_but_can_review() {
        let pool = Pool::new(vec![
            reviewer("qwen", "qwen", 0.9),
            reviewer("gemma", "gemma", 0.8),
            reviewer("phi", "phi", 0.7),
            reviewer("llama", "llama", 0.6),
        ]);
        let c1 = (Uuid::new_v4(), "gemma");
        let c2 = (Uuid::new_v4(), "phi");
        let producers = ["gemma", "phi", "llama"];

        let synthesis = pool.synthesis(&producers, c1, c2, 4).unwrap();

        assert_eq!(synthesis.synthesizer, "llama", "qwen produced nothing");
        assert_eq!(
            synthesis
                .reviewers
                .iter()
                .map(|reviewer| reviewer.id.as_str())
                .collect::<Vec<_>>(),
            ["gemma", "phi", "qwen"],
            "reviewers come from the whole pool"
        );
    }
}
