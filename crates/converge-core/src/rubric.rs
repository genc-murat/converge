//! Rubric profiles and their effective weights (DESIGN §4.1).
//!
//! Every criterion is an absolute 0–10 score and `S_i` is the weighted sum, so
//! every profile's weights add up to 1.0. `ScoreEntry`/`Evaluation` always carry
//! the four fields; Classification scores all four but weights only correctness and
//! reasoning, and it is the one profile the `[consensus]` override never touches.
//!
//! The effective weights are what `runs.rubric_snapshot` records and what replay
//! recomputes with (§11.5).

use converge_models::{ConvergeError, ScoreEntry, TaskType};
use serde::{Deserialize, Serialize};

use crate::config::ConsensusConfig;

/// Weights are decimals; `0.15 + 0.40 + 0.10 + 0.35` is not exactly 1.0 in binary
/// floating point, so rule 1 is checked with the same tolerance as §10.
const WEIGHT_TOLERANCE: f64 = 1e-9;

/// One profile's weights; `S_i = Σ w_k · x_k` over the four criteria (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rubric {
    pub correctness: f64,
    pub completeness: f64,
    pub reasoning: f64,
    pub practicality: f64,
}

impl Rubric {
    /// Code, and the Analysis/Reasoning/General profiles that share its weights.
    pub const CODE: Self = Self {
        correctness: 0.40,
        completeness: 0.25,
        reasoning: 0.20,
        practicality: 0.15,
    };

    pub const GENERATION: Self = Self {
        correctness: 0.15,
        completeness: 0.40,
        reasoning: 0.10,
        practicality: 0.35,
    };

    /// Classification already drops completeness and practicality to zero weight
    /// here, which is why the `[consensus]` override cannot move it (§4.1).
    pub const CLASSIFICATION: Self = Self {
        correctness: 2.0 / 3.0,
        completeness: 0.0,
        reasoning: 1.0 / 3.0,
        practicality: 0.0,
    };

    /// The profile of `task_type` before any `[consensus]` override (§4.1 table).
    #[must_use]
    pub fn for_task_type(task_type: TaskType) -> Self {
        match task_type {
            TaskType::Generation => Self::GENERATION,
            TaskType::Classification => Self::CLASSIFICATION,
            TaskType::Code | TaskType::Analysis | TaskType::Reasoning | TaskType::General => {
                Self::CODE
            }
        }
    }

    /// The effective weights of `task_type` under `consensus` (§4.1): each
    /// `*_weight` overrides its field, `None` keeps the profile value, and
    /// Classification ignores the section entirely.
    ///
    /// This is the one place rule 1 (§10) is checked: `Config` validates at load
    /// time by resolving both four-criteria profiles, so loading and running
    /// cannot disagree about the tolerance.
    pub fn resolve(
        task_type: TaskType,
        consensus: &ConsensusConfig,
    ) -> Result<Self, ConvergeError> {
        let profile = Self::for_task_type(task_type);
        if task_type == TaskType::Classification {
            return Ok(profile);
        }
        let effective = Self {
            correctness: consensus.correctness_weight.unwrap_or(profile.correctness),
            completeness: consensus
                .completeness_weight
                .unwrap_or(profile.completeness),
            reasoning: consensus.reasoning_weight.unwrap_or(profile.reasoning),
            practicality: consensus
                .practicality_weight
                .unwrap_or(profile.practicality),
        };
        if (effective.total() - 1.0).abs() > WEIGHT_TOLERANCE {
            return Err(ConvergeError::Config(format!(
                "rubric weights of {task_type:?} must sum to 1.0, got {}",
                effective.total()
            )));
        }
        Ok(effective)
    }

    fn total(&self) -> f64 {
        self.correctness + self.completeness + self.reasoning + self.practicality
    }

    /// `runs.rubric_snapshot` (§11.1): the effective weights as JSON, which replay
    /// reads instead of the config (§11.5).
    pub fn snapshot(&self) -> Result<String, ConvergeError> {
        serde_json::to_string(self)
            .map_err(|error| ConvergeError::Config(format!("rubric snapshot: {error}")))
    }

    /// `S_i` for one reviewer's four raw scores, 0–10 (§4.1).
    #[must_use]
    pub fn score(&self, scores: &ScoreEntry) -> f64 {
        self.correctness * f64::from(scores.correctness)
            + self.completeness * f64::from(scores.completeness)
            + self.reasoning * f64::from(scores.reasoning)
            + self.practicality * f64::from(scores.practicality)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn scores(correctness: u8, completeness: u8, reasoning: u8, practicality: u8) -> ScoreEntry {
        ScoreEntry {
            candidate_id: Uuid::new_v4(),
            correctness,
            completeness,
            reasoning,
            practicality,
        }
    }

    fn overrides(
        correctness: Option<f64>,
        completeness: Option<f64>,
        reasoning: Option<f64>,
        practicality: Option<f64>,
    ) -> ConsensusConfig {
        ConsensusConfig {
            correctness_weight: correctness,
            completeness_weight: completeness,
            reasoning_weight: reasoning,
            practicality_weight: practicality,
            ..ConsensusConfig::default()
        }
    }

    fn assert_sum_one(rubric: Rubric) {
        assert!(
            (rubric.total() - 1.0).abs() <= WEIGHT_TOLERANCE,
            "weights must add up to 1.0, got {}",
            rubric.total()
        );
    }

    /// §14.1 test 34: Classification keeps every field on the wire and in storage,
    /// but `S_i` is only `(2/3)·correctness + (1/3)·reasoning`.
    #[test]
    fn classification_scores_all_four_fields_but_weights_two() {
        let rubric = Rubric::for_task_type(TaskType::Classification);
        assert_eq!(rubric.completeness, 0.0);
        assert_eq!(rubric.practicality, 0.0);

        let entry = scores(9, 1, 6, 1);
        assert!((rubric.score(&entry) - 8.0).abs() < 1e-12);

        // The dropped fields still exist and still change nothing.
        let other = scores(9, 10, 6, 10);
        assert_eq!(rubric.score(&entry), rubric.score(&other));
    }

    #[test]
    fn the_profiles_match_the_table_and_add_up_to_one() {
        assert_eq!(
            Rubric::for_task_type(TaskType::Code),
            Rubric {
                correctness: 0.40,
                completeness: 0.25,
                reasoning: 0.20,
                practicality: 0.15,
            }
        );
        assert_eq!(
            Rubric::for_task_type(TaskType::Generation),
            Rubric {
                correctness: 0.15,
                completeness: 0.40,
                reasoning: 0.10,
                practicality: 0.35,
            }
        );
        for task_type in [TaskType::Analysis, TaskType::Reasoning, TaskType::General] {
            assert_eq!(Rubric::for_task_type(task_type), Rubric::CODE);
        }
        for task_type in [
            TaskType::Code,
            TaskType::Generation,
            TaskType::Classification,
            TaskType::Analysis,
            TaskType::Reasoning,
            TaskType::General,
        ] {
            assert_sum_one(Rubric::for_task_type(task_type));
        }
    }

    /// §14.1 test 45: with `[consensus]` weights defined, Classification still keeps
    /// 2/3–1/3 while the four-criteria profiles take the overrides.
    #[test]
    fn the_consensus_override_never_moves_classification() {
        let consensus = overrides(Some(0.50), Some(0.25), Some(0.20), Some(0.05));

        assert_eq!(
            Rubric::resolve(TaskType::Classification, &consensus).unwrap(),
            Rubric::CLASSIFICATION
        );
        assert_eq!(
            Rubric::resolve(TaskType::Code, &consensus).unwrap(),
            Rubric {
                correctness: 0.50,
                completeness: 0.25,
                reasoning: 0.20,
                practicality: 0.05,
            }
        );
        assert_eq!(
            Rubric::resolve(TaskType::Generation, &consensus).unwrap(),
            Rubric {
                correctness: 0.50,
                completeness: 0.25,
                reasoning: 0.20,
                practicality: 0.05,
            }
        );
    }

    #[test]
    fn an_undefined_override_field_keeps_the_profile_weight() {
        let consensus = overrides(Some(0.50), None, None, Some(0.05));
        let resolved = Rubric::resolve(TaskType::Code, &consensus).unwrap();
        assert_eq!(resolved.correctness, 0.50);
        assert_eq!(resolved.completeness, Rubric::CODE.completeness);
        assert_eq!(resolved.reasoning, Rubric::CODE.reasoning);
        assert_eq!(resolved.practicality, 0.05);
        assert_sum_one(resolved);
    }

    /// Rule 1 applies to the effective set, not to the section on its own.
    #[test]
    fn an_effective_set_that_does_not_add_up_to_one_is_rejected() {
        let consensus = overrides(Some(0.50), None, None, None);
        assert!(matches!(
            Rubric::resolve(TaskType::Code, &consensus),
            Err(ConvergeError::Config(message)) if message.contains("must sum to 1.0")
        ));

        // Either default set accepts it when the fields add up (§10 rule 1).
        let balanced = overrides(Some(0.50), Some(0.25), Some(0.20), Some(0.05));
        assert!(Rubric::resolve(TaskType::Generation, &balanced).is_ok());
    }

    #[test]
    fn the_snapshot_is_the_effective_weight_json() {
        let resolved = Rubric::resolve(
            TaskType::Generation,
            &overrides(Some(0.20), Some(0.40), None, Some(0.30)),
        )
        .unwrap();

        let snapshot = resolved.snapshot().unwrap();
        assert_eq!(
            snapshot,
            r#"{"correctness":0.2,"completeness":0.4,"reasoning":0.1,"practicality":0.3}"#
        );
        assert_eq!(serde_json::from_str::<Rubric>(&snapshot).unwrap(), resolved);
    }
}
