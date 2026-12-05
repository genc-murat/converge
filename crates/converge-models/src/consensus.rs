//! Consensus result, flags and validation types (DESIGN §7.6).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::run::TerminationReason;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsensusResult {
    pub run_id: Uuid,
    pub answer: String,
    pub final_candidate_id: Uuid,
    pub final_source: FinalSource,
    pub confidence_band: ConfidenceBand,
    pub confidence_signal: f64,
    pub consensus_score: f64,
    pub quality_score: f64,
    pub rater_agreement: f64,
    pub answer_agreement: f64,
    pub rounds: u8,
    pub selected_candidates: Vec<Uuid>,
    pub unresolved_issues: Vec<String>,
    pub flags: Vec<Flag>,
    pub termination: TerminationReason,
    pub validation: ValidationStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalSource {
    Synthesis,
    BestCandidate,
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceBand {
    Low,
    Medium,
    High,
}

/// Flags that live in the result report (18 kinds, §11.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    ReviewerPoolExhausted,
    InsufficientReviewers,
    ReviewerDiversityLimited,
    FamilyWeightCapped,
    UncalibratedReviewers,
    InsufficientAgreementData,
    AnswerAgreementDegenerate,
    InsufficientSynthesisPairs,
    SynthesisSingleVote,
    SynthesisRejected,
    ValidationFailed,
    QualityGateFailed,
    Truncated,
    ContextOverflow,
    RevisionFailed,
    BudgetExhausted,
    CriticalDisagreement,
    TokenUsageUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationStatus {
    pub status: ValidationState,
    pub checks: Vec<ValidationCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationState {
    Passed,
    Failed,
    Skipped,
    NotConfigured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationCheck {
    pub name: String,
    pub status: CheckStatus,
    pub details: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    Skipped,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_and_bands_use_snake_case() {
        assert_eq!(
            serde_json::to_string(&Flag::QualityGateFailed).unwrap(),
            "\"quality_gate_failed\""
        );
        assert_eq!(
            serde_json::to_string(&ConfidenceBand::Low).unwrap(),
            "\"low\""
        );
        assert_eq!(
            serde_json::to_string(&ValidationState::NotConfigured).unwrap(),
            "\"not_configured\""
        );
    }
}
