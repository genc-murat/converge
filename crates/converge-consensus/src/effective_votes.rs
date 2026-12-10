//! §4.3.3 `n_eff`: how many independent votes a panel really carries.
//!
//! `rater_agreement` and `answer_agreement` say how *consistent* a panel is, not how
//! *independent*; models fail on the same questions, so a panel of nine can be worth about
//! two (§4.2.7's `n_eff = 2.18`). Kish's effective sample size
//!
//! ```text
//! n_eff = n / (1 + (n − 1)·ρ̄)
//! ```
//!
//! needs `ρ̄`, the mean pairwise error correlation, and at run time there is no ground truth
//! to correlate. The stand-in is the validator's proxy label: `x_i(t) = 1` when model `i`'s
//! candidate on task `t` passed validation (§15.1.10's `validation_passed` source).
//!
//! **Telemetry only.** Nothing here feeds a threshold, a confidence band or a selection;
//! those functions take their own inputs and never read this value (§4.3.3), which is why
//! test 50 needs the engine that calls both sides and has nothing to assert here. The
//! development-time Phase 0 gate uses `n_eff` as an independence precondition (§15.1.7);
//! that gate is not this module.

use std::collections::BTreeMap;

use converge_models::ConfidenceBand;
use uuid::Uuid;

/// Minimum `n_eff / n` ratio below which the confidence band is discounted one step (C5).
pub const DISCOUNT_RATIO_THRESHOLD: f64 = 0.60;

/// Discounts `band` by one step when effective-to-nominal panel size `ratio = n_eff / n`
/// falls below [`DISCOUNT_RATIO_THRESHOLD`] (`0.60`).
#[must_use]
pub fn discount_band(band: ConfidenceBand, ratio: f64) -> ConfidenceBand {
    if ratio < DISCOUNT_RATIO_THRESHOLD {
        match band {
            ConfidenceBand::High => ConfidenceBand::Medium,
            ConfidenceBand::Medium | ConfidenceBand::Low => ConfidenceBand::Low,
        }
    } else {
        band
    }
}

/// §4.3.3: one proxy label. A model without a validator-decided candidate on a task simply
/// has no label for it; `Skipped`/`None` are never turned into `false`.
#[derive(Debug, Clone, Copy)]
pub struct ProxyLabel<'a> {
    pub model: &'a str,
    pub task: Uuid,
    pub passed: bool,
}

/// §4.3.3: `n_eff`, or `None` when the panel carries no usable evidence — fewer than two
/// models, or no pair with at least `min_shared_tasks` shared tasks (`no_valid_pairs`).
///
/// A panel whose labels never vary (every candidate passes, or none does) is perfectly
/// correlated: `ρ̄ = 1` and `n_eff = 1`. The result is clamped to `[1, n]`: a negative `ρ̄`
/// would otherwise push the formula above `n`, or even below zero for three models.
#[must_use]
pub fn n_eff(labels: &[ProxyLabel], min_shared_tasks: usize) -> Option<f64> {
    let mut by_model: BTreeMap<&str, BTreeMap<Uuid, bool>> = BTreeMap::new();
    for label in labels {
        by_model
            .entry(label.model)
            .or_default()
            .insert(label.task, label.passed);
    }
    let n = by_model.len();
    if n < 2 {
        return None;
    }

    let models: Vec<&BTreeMap<Uuid, bool>> = by_model.values().collect();
    let has_shared = (0..models.len()).any(|i| {
        (i + 1..models.len()).any(|j| {
            models[i]
                .keys()
                .filter(|task| models[j].contains_key(*task))
                .count()
                >= min_shared_tasks
        })
    });
    if !has_shared {
        return None;
    }
    if labels.iter().all(|label| label.passed) || labels.iter().all(|label| !label.passed) {
        return Some(1.0);
    }

    let mut correlations = Vec::new();
    for (position, left) in models.iter().enumerate() {
        for right in &models[position + 1..] {
            let mut cells = [0u32; 4];
            let mut shared = 0;
            for (task, passed) in left.iter() {
                let Some(other_passed) = right.get(task) else {
                    continue;
                };
                shared += 1;
                let cell = match (passed, other_passed) {
                    (true, true) => 0,
                    (true, false) => 1,
                    (false, true) => 2,
                    (false, false) => 3,
                };
                cells[cell] += 1;
            }
            if shared < min_shared_tasks {
                continue;
            }
            correlations.extend(phi(cells));
        }
    }
    if correlations.is_empty() {
        return None;
    }

    let rho = correlations.iter().sum::<f64>() / correlations.len() as f64;
    let count = n as f64;
    let denom = 1.0 + (count - 1.0) * rho;
    if denom <= 0.0 {
        return Some(count);
    }
    let value = count / denom;
    Some(value.clamp(1.0, count))
}

/// §4.3.3: the 2×2 phi coefficient over the pair's shared tasks. A model that never varies
/// on those tasks makes `φ` undefined, so the pair contributes nothing.
fn phi(cells: [u32; 4]) -> Option<f64> {
    let [both_passed, left_only, right_only, neither] = cells.map(f64::from);
    let total = both_passed + left_only + right_only + neither;
    let left_passed = both_passed + left_only;
    let right_passed = both_passed + right_only;
    let denominator =
        (left_passed * (total - left_passed) * right_passed * (total - right_passed)).sqrt();
    (denominator > 0.0).then(|| (both_passed * neither - left_only * right_only) / denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §14.1 test 49: with validation evidence the panel's `ρ̄` and `n_eff ≤ n` come out of
    /// the labels, and without usable evidence the answer is `null`, never a guess.
    #[test]
    fn test49_effective_votes_need_evidence() {
        let tasks: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let label = |model: &'static str, task: usize, passed: bool| ProxyLabel {
            model,
            task: tasks[task],
            passed,
        };

        // Perfectly anti-correlated: φ = −1, so the formula would exceed `n` and is capped.
        let opposite = [
            label("a", 0, true),
            label("a", 1, true),
            label("a", 2, false),
            label("a", 3, false),
            label("b", 0, false),
            label("b", 1, false),
            label("b", 2, true),
            label("b", 3, true),
        ];
        assert_eq!(n_eff(&opposite, 4), Some(2.0));
        assert!(n_eff(&opposite, 4).unwrap() <= 2.0);

        assert_eq!(n_eff(&opposite[..2], 2), None, "a single model has no pair");
        assert_eq!(n_eff(&opposite, 5), None, "no pair has five shared tasks");

        let unvalidated = [label("a", 0, false), label("b", 0, false)];
        assert_eq!(
            n_eff(&unvalidated, 1),
            Some(1.0),
            "a panel that never varies is one vote"
        );
    }

    #[test]
    fn c5_discount_band_steps_down_below_threshold() {
        assert_eq!(
            discount_band(ConfidenceBand::High, 0.49),
            ConfidenceBand::Medium
        );
        assert_eq!(
            discount_band(ConfidenceBand::Medium, 0.49),
            ConfidenceBand::Low
        );
        assert_eq!(
            discount_band(ConfidenceBand::Low, 0.49),
            ConfidenceBand::Low
        );
        assert_eq!(
            discount_band(ConfidenceBand::High, 0.68),
            ConfidenceBand::High
        );
        assert_eq!(
            discount_band(ConfidenceBand::Medium, 0.60),
            ConfidenceBand::Medium
        );
    }
}
