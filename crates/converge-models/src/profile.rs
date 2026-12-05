//! Model capability profile and golden-task seeding (DESIGN §3.1).
//!
//! A [`ModelProfile`] is the run's profile snapshot (`runs.profile_snapshot`,
//! §11.1). Only the quality fields, the per-field counters, `weak_signal_bonus` and
//! `task_specialties` are carried into the next run; `latency` and `cost` are
//! recomputed in every run from that run's observations (§3.1).
//!
//! Seeding takes one observation per golden task from an **external** source only
//! (container validation for `code`, the blind judge for `generation`); agreement
//! with the consensus is never rewarded (PROFILE-SEEDING.md §1).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::task::TaskType;

/// Cold-start prior, `profile_prior` (§3.1).
pub const PROFILE_PRIOR: f64 = 0.5;
/// Virtual observations backing the prior, `profile_prior_weight` (§3.1).
pub const PROFILE_PRIOR_WEIGHT: u32 = 3;

/// The observation counter a golden-task score feeds (§3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityField {
    /// Updates `generation_quality`; `n` is `ProfileObservations.generation`.
    Generation,
    /// Updates `review_quality`; `n` is `ProfileObservations.review`. Golden tasks
    /// only — unverified live tasks never move it (§3.1).
    Review,
}

#[derive(Debug, Error, PartialEq)]
pub enum ProfileError {
    #[error("{field:?} observation must lie in [0, 1], got {value}")]
    ObservationOutOfRange { field: QualityField, value: f64 },
}

/// Per-field observation counters; `n` in the `Q_n` formula is the counter of the
/// field being updated (§3.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileObservations {
    pub generation: u32,
    pub review: u32,
    pub reasoning: u32,
    pub latency: u32,
    pub reliability: u32,
    pub cost: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub model_id: String,
    pub generation_quality: f64,
    pub review_quality: f64,
    pub reasoning_quality: f64,
    /// In-run mean latency (§3.2 `L`); not a persistent field.
    pub latency: f64,
    /// Input of `R` (§3.2).
    pub reliability: f64,
    /// In-run mean cost (§3.2 `C`); not a persistent field.
    pub cost: f64,
    pub task_specialties: Vec<TaskType>,
    pub observations: ProfileObservations,
    /// `B`: starts at `0.0`, capped at `0.1`, only the selection utility reads it
    /// and calibration never does (§3.1).
    pub weak_signal_bonus: f64,
}

impl ModelProfile {
    /// Every scalar at the prior, every counter at zero, no specialty, `B = 0.0`
    /// (§3.1 cold start).
    pub fn cold_start(model_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            generation_quality: PROFILE_PRIOR,
            review_quality: PROFILE_PRIOR,
            reasoning_quality: PROFILE_PRIOR,
            latency: PROFILE_PRIOR,
            reliability: PROFILE_PRIOR,
            cost: PROFILE_PRIOR,
            task_specialties: Vec::new(),
            observations: ProfileObservations::default(),
            weak_signal_bonus: 0.0,
        }
    }

    /// Applies one external golden-task score:
    /// `Q_n = (profile_prior_weight · profile_prior + Σ x_i) / (profile_prior_weight + n)`.
    ///
    /// The prior is folded into the running mean as `profile_prior_weight` virtual
    /// observations, so the profile keeps `Q` and `n` only. Out-of-range scores are
    /// rejected and leave the profile untouched (§4.7 validation).
    pub fn observe(&mut self, field: QualityField, observation: f64) -> Result<(), ProfileError> {
        if !(0.0..=1.0).contains(&observation) {
            return Err(ProfileError::ObservationOutOfRange {
                field,
                value: observation,
            });
        }
        let (quality, counter) = match field {
            QualityField::Generation => (
                &mut self.generation_quality,
                &mut self.observations.generation,
            ),
            QualityField::Review => (&mut self.review_quality, &mut self.observations.review),
        };
        let weight = f64::from(PROFILE_PRIOR_WEIGHT) + f64::from(*counter);
        *quality = (*quality * weight + observation) / (weight + 1.0);
        *counter += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_start_uses_the_prior_and_zeroed_counters() {
        let profile = ModelProfile::cold_start("qwen");
        assert_eq!(profile.model_id, "qwen");
        assert_eq!(profile.generation_quality, PROFILE_PRIOR);
        assert_eq!(profile.review_quality, PROFILE_PRIOR);
        assert_eq!(profile.reasoning_quality, PROFILE_PRIOR);
        assert_eq!(profile.weak_signal_bonus, 0.0);
        assert!(profile.task_specialties.is_empty());
        assert_eq!(profile.observations, ProfileObservations::default());
    }

    /// §3.1 worked example: `p0 = 0.5`, `x_1 = 1.0` → `Q_1 = 0.625`.
    #[test]
    fn the_first_golden_observation_moves_a_quarter_of_the_way() {
        let mut profile = ModelProfile::cold_start("qwen");
        profile.observe(QualityField::Generation, 1.0).unwrap();
        assert_eq!(profile.generation_quality, 0.625);
        assert_eq!(profile.observations.generation, 1);

        // (3 · 0.5 + 1.0 + 1.0) / 5 = 0.7
        profile.observe(QualityField::Generation, 1.0).unwrap();
        assert_eq!(profile.generation_quality, 0.7);
        assert_eq!(profile.observations.generation, 2);
    }

    #[test]
    fn quality_stays_inside_the_unit_interval() {
        let mut low = ModelProfile::cold_start("qwen");
        for _ in 0..10 {
            low.observe(QualityField::Generation, 0.0).unwrap();
        }
        assert!((0.0..=1.0).contains(&low.generation_quality));

        let mut high = ModelProfile::cold_start("qwen");
        for _ in 0..10 {
            high.observe(QualityField::Review, 1.0).unwrap();
        }
        assert!((0.0..=1.0).contains(&high.review_quality));
        assert_eq!(high.observations.review, 10);
    }

    #[test]
    fn an_out_of_range_score_is_rejected_and_leaves_the_profile_alone() {
        let mut profile = ModelProfile::cold_start("qwen");
        for value in [1.5, -0.1, f64::NAN] {
            assert!(matches!(
                profile.observe(QualityField::Generation, value),
                Err(ProfileError::ObservationOutOfRange { .. })
            ));
        }
        assert_eq!(profile, ModelProfile::cold_start("qwen"));
    }

    #[test]
    fn review_and_generation_counters_move_separately() {
        let mut profile = ModelProfile::cold_start("qwen");
        profile.observe(QualityField::Review, 0.0).unwrap();
        assert_eq!(profile.observations.review, 1);
        assert_eq!(profile.observations.generation, 0);
        assert_eq!(profile.generation_quality, PROFILE_PRIOR);
        assert_eq!(profile.review_quality, 0.375);
    }

    #[test]
    fn the_profile_snapshot_round_trips_as_json() {
        let mut profile = ModelProfile::cold_start("qwen");
        profile.observe(QualityField::Generation, 1.0).unwrap();
        profile.task_specialties = vec![TaskType::Code];

        let json = serde_json::to_string(&profile).unwrap();
        let parsed: ModelProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, profile);
        assert!(json.contains("\"weak_signal_bonus\":0.0"));
        assert!(json.contains("\"generation\":1"));
    }
}
