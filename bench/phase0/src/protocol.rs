//! Equalization protocol — `provenance.protocol` of `summary.json` (§15.1.2, §15.1.3).
//!
//! Three field classes are kept apart (test 54):
//!
//! 1. **Audited conditions** — `max_tokens`, `temperature`, `prompt_template_id`:
//!    identical in all four arms.
//! 2. **Equalized budget** — `budget`: identical in all four arms; *what it counts*
//!    is named by `budget_profile` (`equal-generations` → generations,
//!    `equal-requests` → requests).
//! 3. **Arm-specific design** — `samples_per_task`: not equalized; only A == B
//!    (the best-of-n vs self-consistency comparison runs at fixed `n`).
//!
//! Sample counts are *derived* from the shared budget instead of being configured,
//! so the equalization cannot drift: an arm cannot "accidentally" get more work.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::cli::{Arm, BudgetProfile};

/// §4.9 prompt template id. The template text lands with PR-02; the id is what the
/// protocol equalizes, so it is recorded from the start.
const PROMPT_TEMPLATE_ID: &str = "1";

/// One arm's entry of `provenance.protocol.<arm>` (§15.1.10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmProtocol {
    pub max_tokens: u32,
    pub temperature: f32,
    pub prompt_template_id: String,
    pub samples_per_task: usize,
    pub budget: u32,
}

/// `provenance.protocol`: `budget_profile` plus one entry per arm.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Protocol {
    pub budget_profile: BudgetProfile,
    /// Keyed by the arm's canonical name; `BTreeMap` keeps keys lexical (§15.1.10 rule 4).
    pub arms: BTreeMap<String, ArmProtocol>,
}

/// The conditions every arm shares, plus the budget all four receive.
#[derive(Debug, Clone, PartialEq)]
pub struct Equalization {
    pub max_tokens: u32,
    pub temperature: f32,
    /// Total budget per task, in the unit named by the profile.
    pub budget_per_task: u32,
}

impl Default for Equalization {
    /// §10 defaults for `max_output_tokens` / `temperature`, and a budget of 6 so
    /// every arm keeps at least one sample with a 3-model portfolio:
    /// equal-requests gives D `(6 − 3) / 3 = 1` sample per model.
    fn default() -> Self {
        Self {
            max_tokens: 4096,
            temperature: 0.2,
            budget_per_task: 6,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(String);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

impl Protocol {
    /// Derive the per-arm sample counts from the shared budget.
    ///
    /// * A and B add one request per sample, so they get the whole budget.
    /// * C never reviews, so its requests are its generations.
    /// * D spends `review_requests` of an equal-requests budget on review, so it
    ///   can only generate the remainder; under equal-generations review is free
    ///   (it is not a generation) and D matches C.
    pub fn derive(
        profile: BudgetProfile,
        equalization: &Equalization,
        models: usize,
        review_requests: usize,
    ) -> Result<Self, ProtocolError> {
        let budget = equalization.budget_per_task;
        if budget == 0 {
            return Err(ProtocolError("the budget per task must be positive".into()));
        }
        if models == 0 {
            return Err(ProtocolError("the portfolio must contain a model".into()));
        }
        let models = models as u32;

        let panel = split(budget, models, "generations")?;
        let panel_ranked = match profile {
            BudgetProfile::EqualGenerations => panel,
            BudgetProfile::EqualRequests => {
                let generations = budget
                    .checked_sub(review_requests as u32)
                    .filter(|generations| *generations > 0)
                    .ok_or_else(|| {
                        ProtocolError(format!(
                            "budget {budget} cannot cover {review_requests} review request(s) per task"
                        ))
                    })?;
                split(generations, models, "generations after review")?
            }
        };

        let mut arms = BTreeMap::new();
        for arm in [
            Arm::SingleBestOfN,
            Arm::SingleSelfConsistency,
            Arm::PanelVerifyOnly,
            Arm::PanelRank,
        ] {
            let samples = match arm {
                Arm::SingleBestOfN | Arm::SingleSelfConsistency => budget,
                Arm::PanelVerifyOnly => panel,
                Arm::PanelRank => panel_ranked,
            };
            arms.insert(
                arm.to_string(),
                ArmProtocol {
                    max_tokens: equalization.max_tokens,
                    temperature: equalization.temperature,
                    prompt_template_id: PROMPT_TEMPLATE_ID.to_string(),
                    samples_per_task: samples as usize,
                    budget,
                },
            );
        }

        Ok(Self {
            budget_profile: profile,
            arms,
        })
    }

    #[must_use]
    pub fn arm(&self, arm: Arm) -> &ArmProtocol {
        &self.arms[&arm.to_string()]
    }

    /// Samples per task for `arm`; C/D read this as samples *per model*.
    #[must_use]
    pub fn samples(&self, arm: Arm) -> usize {
        self.arm(arm).samples_per_task
    }

    /// `budget` must be identical in all four arms (class 2).
    #[must_use]
    pub fn budget(&self) -> u32 {
        self.arm(Arm::SingleBestOfN).budget
    }
}

/// Splits `total` evenly; a positive total that divides evenly always leaves at
/// least one per model, so divisibility is the only thing to reject.
fn split(total: u32, models: u32, what: &str) -> Result<u32, ProtocolError> {
    if total % models != 0 {
        return Err(ProtocolError(format!(
            "{what}: budget {total} is not divisible by {models} model(s)"
        )));
    }
    Ok(total / models)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Arm; 4] = [
        Arm::SingleBestOfN,
        Arm::SingleSelfConsistency,
        Arm::PanelVerifyOnly,
        Arm::PanelRank,
    ];

    fn derive(profile: BudgetProfile) -> Protocol {
        Protocol::derive(profile, &Equalization::default(), 3, 3).unwrap()
    }

    #[test]
    fn covers_all_four_arms() {
        let protocol = derive(BudgetProfile::EqualGenerations);
        assert_eq!(protocol.arms.len(), 4);
        for arm in ALL {
            assert!(
                protocol.arms.contains_key(&arm.to_string()),
                "missing {arm}"
            );
        }
    }

    #[test]
    fn audited_conditions_and_budget_are_identical() {
        for profile in [
            BudgetProfile::EqualGenerations,
            BudgetProfile::EqualRequests,
        ] {
            let protocol = derive(profile);
            let first = protocol.arm(Arm::SingleBestOfN).clone();
            for arm in ALL {
                let entry = protocol.arm(arm);
                assert_eq!(entry.max_tokens, first.max_tokens);
                assert_eq!(entry.temperature, first.temperature);
                assert_eq!(entry.prompt_template_id, first.prompt_template_id);
                assert_eq!(entry.budget, first.budget);
                assert_eq!(entry.budget, protocol.budget());
            }
        }
    }

    #[test]
    fn samples_are_arm_specific_and_a_equals_b() {
        let protocol = derive(BudgetProfile::EqualGenerations);
        assert_eq!(
            protocol.samples(Arm::SingleBestOfN),
            protocol.samples(Arm::SingleSelfConsistency)
        );
        // Panel arms spread the same generation budget over the three models.
        assert_eq!(protocol.samples(Arm::PanelVerifyOnly), 2);
        assert_eq!(protocol.samples(Arm::PanelRank), 2);
    }

    #[test]
    fn equal_generations_spends_the_whole_budget_on_generations() {
        let protocol = derive(BudgetProfile::EqualGenerations);
        for arm in ALL {
            let generations = protocol.samples(arm) * panel_multiplier(arm);
            assert_eq!(generations as u32, protocol.budget(), "arm {arm}");
        }
    }

    #[test]
    fn equal_requests_leaves_room_for_review() {
        let protocol = derive(BudgetProfile::EqualRequests);
        // D generates 3 × 1 and spends 3 requests on review = 6.
        assert_eq!(protocol.samples(Arm::PanelRank), 1);
        let generations = protocol.samples(Arm::PanelRank) * 3;
        assert_eq!(generations as u32 + 3, protocol.budget());
        // A, B and C spend the whole budget themselves.
        assert_eq!(
            protocol.samples(Arm::SingleBestOfN) as u32,
            protocol.budget()
        );
        assert_eq!(
            protocol.samples(Arm::PanelVerifyOnly) * 3,
            protocol.budget() as usize
        );
    }

    #[test]
    fn rejects_budgets_that_cannot_be_split() {
        let err = Protocol::derive(
            BudgetProfile::EqualGenerations,
            &Equalization {
                budget_per_task: 7,
                ..Equalization::default()
            },
            3,
            3,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not divisible"), "{err}");

        // Review alone consumes the whole budget.
        let err = Protocol::derive(
            BudgetProfile::EqualRequests,
            &Equalization {
                budget_per_task: 6,
                ..Equalization::default()
            },
            3,
            6,
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot cover"), "{err}");

        // Divisible remainder, but more review than the budget.
        let err = Protocol::derive(
            BudgetProfile::EqualRequests,
            &Equalization {
                budget_per_task: 3,
                ..Equalization::default()
            },
            3,
            4,
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot cover"), "{err}");

        let err = Protocol::derive(
            BudgetProfile::EqualGenerations,
            &Equalization::default(),
            0,
            0,
        )
        .unwrap_err();
        assert!(err.to_string().contains("must contain a model"), "{err}");

        let err = Protocol::derive(
            BudgetProfile::EqualGenerations,
            &Equalization {
                budget_per_task: 0,
                ..Equalization::default()
            },
            3,
            3,
        )
        .unwrap_err();
        assert!(err.to_string().contains("must be positive"), "{err}");
    }

    #[test]
    fn serializes_with_kebab_arm_keys_and_profile() {
        let json = serde_json::to_value(derive(BudgetProfile::EqualRequests)).unwrap();
        assert_eq!(json["budget_profile"], "equal-requests");
        assert_eq!(json["arms"]["single-best-of-n"]["samples_per_task"], 6);
        assert_eq!(json["arms"]["panel-rank"]["samples_per_task"], 1);
        assert_eq!(json["arms"]["panel-rank"]["budget"], 6);
        assert_eq!(json["arms"]["panel-rank"]["prompt_template_id"], "1");
    }

    /// A and B sample one model; C and D sample every model.
    fn panel_multiplier(arm: Arm) -> usize {
        match arm {
            Arm::SingleBestOfN | Arm::SingleSelfConsistency => 1,
            Arm::PanelVerifyOnly | Arm::PanelRank => 3,
        }
    }
}
