//! Reviewer weights and their aggregation (DESIGN §4.2.3, §4.2.4).
//!
//! `W_j = review_quality_j · CalibrationFactor_j`, and `CalibrationFactor` is 1.0 in the
//! MVP, so a reviewer without calibration keeps the neutral weight and a panel with none
//! reports `uncalibrated_reviewers` (§4.2.3). Weights are normalized to sum to 1 before
//! the opt-in family cap pulls a dominant family down and shares what it held out over
//! the other families (§14.1 tests 7, 28, 44); a panel of one family cannot be capped at
//! all and reports `reviewer_diversity_limited` instead. §4.2.4 then reduces one
//! candidate's weighted ranks to `r̄_i`; its reviewer-count rule is `trimmed`, which the
//! quality module applies to the reviewer `S_i` values as well (§4.2.5).

use std::collections::{BTreeMap, BTreeSet};

/// One reviewer's weight inputs (§4.2.3).
#[derive(Debug)]
pub struct Reviewer {
    /// `ModelConfig.id`; it keys the resulting weights.
    pub id: String,
    /// `ModelConfig.family`; the cap and the diversity report read it.
    pub family: String,
    /// `review_quality`; `None` keeps the neutral 1.0.
    pub review_quality: Option<f64>,
}

/// The panel's normalized weights and the flags they raise (§4.2.3).
#[derive(Debug, Default)]
pub struct Panel {
    /// `W_j`, summing to 1.
    pub weights: BTreeMap<String, f64>,
    /// `family_weight_capped`: the cap pulled a family down.
    pub family_capped: bool,
    /// `reviewer_diversity_limited`: one family holds the whole panel.
    pub diversity_limited: bool,
    /// `uncalibrated_reviewers`: no reviewer had a calibrated `review_quality`.
    pub uncalibrated: bool,
}

/// §4.2.3: the panel's `W_j` for `cap = family_weight_cap` (the cap is off when `None`).
#[must_use]
pub fn reviewer_weights(reviewers: &[Reviewer], cap: Option<f64>) -> Panel {
    let quality = |reviewer: &Reviewer| match reviewer.review_quality {
        Some(q) if q.is_finite() && q >= 0.0 => q,
        Some(_) => 0.0,
        None => 1.0,
    };
    let total: f64 = reviewers.iter().map(quality).sum();
    if !total.is_finite() || total <= 0.0 {
        // Nothing to normalize: a panel of zero or non-finite quality carries no weight.
        return Panel::default();
    }
    let mut weights: BTreeMap<&str, f64> = reviewers
        .iter()
        .map(|reviewer| (reviewer.id.as_str(), quality(reviewer) / total))
        .collect();

    let diversity_limited = reviewers
        .iter()
        .map(|reviewer| reviewer.family.as_str())
        .collect::<BTreeSet<_>>()
        .len()
        == 1;
    let uncalibrated = reviewers
        .iter()
        .all(|reviewer| reviewer.review_quality.is_none());
    let family_capped = match cap {
        Some(cap) if !diversity_limited => cap_families(reviewers, &mut weights, cap),
        _ => false,
    };

    Panel {
        weights: weights
            .into_iter()
            .map(|(id, weight)| (id.to_string(), weight))
            .collect(),
        family_capped,
        diversity_limited,
        uncalibrated,
    }
}

/// §4.2.3: every family above `cap` is pulled down to it and what it held out is shared
/// over the other families in proportion to their share. The pass is simultaneous, so a
/// family the pass leaves above the cap keeps what it got and the outcome does not depend
/// on iteration order.
fn cap_families<'a>(
    reviewers: &'a [Reviewer],
    weights: &mut BTreeMap<&'a str, f64>,
    cap: f64,
) -> bool {
    let mut shares: BTreeMap<&str, f64> = BTreeMap::new();
    for reviewer in reviewers {
        *shares.entry(reviewer.family.as_str()).or_default() += weights[reviewer.id.as_str()];
    }
    let capped = shares.values().filter(|share| **share > cap).count();
    let rest: f64 = shares.values().filter(|share| **share <= cap).sum();
    if capped == 0 || rest <= 0.0 {
        return false;
    }

    let room = 1.0 - cap * capped as f64;
    for reviewer in reviewers {
        let share = shares[reviewer.family.as_str()];
        let factor = if share > cap {
            cap / share
        } else {
            room / rest
        };
        let weight = weights[reviewer.id.as_str()] * factor;
        weights.insert(reviewer.id.as_str(), weight);
    }
    true
}

/// §4.2.4: one candidate's weighted rank, `r̄_i`.
#[derive(Debug)]
pub struct WeightedRank {
    /// `r̄_i`; 0 is best.
    pub rank: f64,
    /// `insufficient_reviewers`: only one reviewer ranked the candidate.
    pub insufficient_reviewers: bool,
}

impl WeightedRank {
    /// §4.2.4: `consensus_score_i = 10 · (1 − r̄_i)`; 10 is best.
    #[must_use]
    pub fn consensus_score(&self) -> f64 {
        10.0 * (1.0 - self.rank)
    }
}

/// §4.2.4: `r̄_i` from the candidate's `(rank, weight)` pairs; `None` when no reviewer
/// with a weight ranked it.
#[must_use]
pub fn weighted_rank(ranks: &[(f64, f64)]) -> Option<WeightedRank> {
    let (rank, reviewers) = trimmed(ranks)?;
    Some(WeightedRank {
        rank,
        insufficient_reviewers: reviewers == 1,
    })
}

/// §4.2.4's reviewer-count rule over `(value, weight)` pairs, shared by `r̄_i` and the
/// quality score (§4.2.5): one value stands as it is, two are averaged, three take the
/// weighted median, four and more are trimmed then averaged. Returns the value and the
/// number of pairs that carried a weight; `None` when none did.
pub(crate) fn trimmed(pairs: &[(f64, f64)]) -> Option<(f64, usize)> {
    let mut sorted: Vec<(f64, f64)> = pairs
        .iter()
        .copied()
        .filter(|(_, weight)| *weight > 0.0)
        .collect();
    sorted.sort_by(|left, right| left.0.total_cmp(&right.0));
    let value = match sorted.len() {
        0 => return None,
        // One reviewer's value stands as it is; §4.6 applies the discount once.
        1 => sorted[0].0,
        2 => mean(&sorted),
        3 => median(&sorted),
        // Four and more: the lowest and the highest value are dropped.
        _ => mean(&sorted[1..sorted.len() - 1]),
    };
    Some((value, sorted.len()))
}

/// The weighted mean of the values; every weight is positive, so their total is too.
fn mean(ranks: &[(f64, f64)]) -> f64 {
    let total: f64 = ranks.iter().map(|(_, weight)| weight).sum();
    ranks
        .iter()
        .map(|(rank, weight)| rank * weight)
        .sum::<f64>()
        / total
}

/// The value where the running weight first reaches half of the total (§4.2.4).
fn median(ranks: &[(f64, f64)]) -> f64 {
    let half = ranks.iter().map(|(_, weight)| weight).sum::<f64>() / 2.0;
    let mut running = 0.0;
    for (rank, weight) in ranks {
        running += weight;
        if running >= half {
            return *rank;
        }
    }
    // The running weight reaches half at the last value at the latest.
    ranks[ranks.len() - 1].0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviewer(id: &str, family: &str, review_quality: Option<f64>) -> Reviewer {
        Reviewer {
            id: id.to_string(),
            family: family.to_string(),
            review_quality,
        }
    }

    /// Two heavy models of one family against two light ones of another.
    fn lopsided() -> [Reviewer; 4] {
        [
            reviewer("a1", "alpha", Some(0.9)),
            reviewer("a2", "alpha", Some(0.9)),
            reviewer("b1", "beta", Some(0.1)),
            reviewer("b2", "beta", Some(0.1)),
        ]
    }

    /// §14.1 test 44: the dominant family is pulled to the cap and the freed weight is
    /// shared out over the other families.
    #[test]
    fn test44_the_family_cap_renormalizes_the_other_families() {
        let panel = reviewer_weights(&lopsided(), Some(0.5));

        assert!(panel.family_capped);
        assert!(!panel.diversity_limited);
        for id in ["a1", "a2", "b1", "b2"] {
            assert!(
                (panel.weights[id] - 0.25).abs() < 1e-12,
                "{id}: {:?}",
                panel.weights
            );
        }
        assert!((panel.weights.values().sum::<f64>() - 1.0).abs() < 1e-12);
    }

    /// §14.1 test 7: the cap is opt-in, so without it the weights keep their own balance.
    #[test]
    fn test7_without_the_cap_the_weights_keep_their_balance() {
        let panel = reviewer_weights(&lopsided(), None);

        assert!(!panel.family_capped);
        assert!((panel.weights["a1"] - 0.45).abs() < 1e-12);
        assert!((panel.weights["b1"] - 0.05).abs() < 1e-12);
    }

    /// §14.1 test 28: one family has nowhere to share its weight, so the cap cannot apply
    /// and the panel reports its limited diversity instead.
    #[test]
    fn test28_a_single_family_is_not_capped() {
        let panel = reviewer_weights(
            &[
                reviewer("a1", "alpha", Some(0.9)),
                reviewer("a2", "alpha", Some(0.3)),
            ],
            Some(0.5),
        );

        assert!(!panel.family_capped);
        assert!(panel.diversity_limited);
        assert!((panel.weights["a1"] - 0.75).abs() < 1e-12);
        assert!((panel.weights["a2"] - 0.25).abs() < 1e-12);
    }

    /// §4.2.3: no calibration data means equal weights and the flag; a partly calibrated
    /// panel uses the data it has and keeps the neutral 1.0 for the rest.
    #[test]
    fn calibration_decides_whether_the_weights_differ() {
        let uncalibrated = reviewer_weights(
            &[reviewer("a1", "alpha", None), reviewer("b1", "beta", None)],
            None,
        );
        assert!(uncalibrated.uncalibrated);
        assert!((uncalibrated.weights["a1"] - 0.5).abs() < 1e-12);

        let partial = reviewer_weights(
            &[
                reviewer("a1", "alpha", None),
                reviewer("b1", "beta", Some(0.6)),
            ],
            None,
        );
        assert!(!partial.uncalibrated);
        assert!((partial.weights["a1"] - 0.625).abs() < 1e-12);
        assert!((partial.weights["b1"] - 0.375).abs() < 1e-12);
    }

    /// §4.2.4: one reviewer's rank stands as it is and raises `insufficient_reviewers`.
    #[test]
    fn one_reviewer_is_taken_as_is() {
        let weighted = weighted_rank(&[(0.25, 0.5)]).unwrap();

        assert_eq!(weighted.rank, 0.25);
        assert!(weighted.insufficient_reviewers);
        assert!((weighted.consensus_score() - 7.5).abs() < 1e-12);
    }

    /// §4.2.4: two reviewers average, three take the weighted median.
    #[test]
    fn two_reviewers_average_and_three_take_the_weighted_median() {
        let two = weighted_rank(&[(0.0, 0.5), (1.0, 0.5)]).unwrap();
        assert!((two.rank - 0.5).abs() < 1e-12);

        let three = weighted_rank(&[(0.0, 0.9), (0.5, 0.05), (1.0, 0.05)]).unwrap();
        assert_eq!(three.rank, 0.0, "the heaviest reviewer decides the median");
        assert!(!three.insufficient_reviewers);
    }

    /// §4.2.4: from four reviewers on, the extremes are trimmed before averaging.
    #[test]
    fn the_trimmed_mean_drops_the_extremes() {
        let ranks: Vec<(f64, f64)> = [0.0, 0.25, 0.5, 0.75, 1.0]
            .iter()
            .map(|rank| (*rank, 0.2))
            .collect();

        let weighted = weighted_rank(&ranks).unwrap();
        assert!((weighted.rank - 0.5).abs() < 1e-12);
        assert!(weighted_rank(&[]).is_none());
    }
}
