//! Task definition (DESIGN §7.1) and strategy/mode semantics (§3.7).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::budget::BudgetOverrides;

/// A single task to execute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    pub prompt: String,
    pub task_type: TaskType,
    pub strategy: Strategy,
    pub consensus_mode: ConsensusMode,
    pub constraints: Vec<String>,
    pub expected_output: Option<String>,
    pub budget: Option<BudgetOverrides>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Code,
    Generation,
    Classification,
    Analysis,
    Reasoning,
    General,
}

/// How the generator set is selected (§3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// §3.3 adaptive selection (default).
    Adaptive,
    /// Every `enabled` model in every round; no adaptive selection/growth (§3.7).
    AllModels,
    /// Single strongest enabled model with no peer review or synthesis.
    SingleBest,
}

/// Selection strategy of the result (§3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusMode {
    /// Rank + quality gate + verified synthesis (default).
    Hybrid,
    /// Synthesis is skipped; the answer is picked from the rank order.
    RankOnly,
    /// External validation only; peer review and synthesis are skipped.
    VerifyOnly,
    /// Selects the largest answer cluster after the generation panel completes.
    MajorityVote,
}

impl Task {
    /// `General` / `Adaptive` / `Hybrid`, empty constraints, `budget = None` (§7.1).
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            prompt: prompt.into(),
            task_type: TaskType::General,
            strategy: Strategy::Adaptive,
            consensus_mode: ConsensusMode::Hybrid,
            constraints: Vec::new(),
            expected_output: None,
            budget: None,
            created_at: Utc::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_applies_documented_defaults() {
        let task = Task::new("analyze");
        assert_eq!(task.prompt, "analyze");
        assert_eq!(task.task_type, TaskType::General);
        assert_eq!(task.strategy, Strategy::Adaptive);
        assert_eq!(task.consensus_mode, ConsensusMode::Hybrid);
        assert!(task.constraints.is_empty());
        assert!(task.expected_output.is_none());
        assert!(task.budget.is_none());
    }

    #[test]
    fn enums_serialize_snake_case() {
        let json = serde_json::to_string(&TaskType::Code).unwrap();
        assert_eq!(json, "\"code\"");
        let json = serde_json::to_string(&Strategy::AllModels).unwrap();
        assert_eq!(json, "\"all_models\"");
        let json = serde_json::to_string(&Strategy::SingleBest).unwrap();
        assert_eq!(json, "\"single_best\"");
        let json = serde_json::to_string(&ConsensusMode::RankOnly).unwrap();
        assert_eq!(json, "\"rank_only\"");
        let json = serde_json::to_string(&ConsensusMode::VerifyOnly).unwrap();
        assert_eq!(json, "\"verify_only\"");
    }
}
