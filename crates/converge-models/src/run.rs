//! Run state and termination reason (DESIGN §7.7) plus the §9 exit-code mapping.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ExitCode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: Uuid,
    pub status: RunStatus,
    pub termination: Option<TerminationReason>,
    /// Persisted at the end of every round; `runs resume` continues from here (§7.7).
    pub current_round: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminationReason {
    Converged,
    MaxRoundsReached,
    BudgetExhausted,
    Timeout,
    InsufficientCandidates,
    QualityGateFailed,
    CriticalDisagreement,
    Cancelled,
}

impl TerminationReason {
    /// Deterministic mapping from §7.7.
    #[must_use]
    pub fn run_status(self) -> RunStatus {
        use TerminationReason::*;
        match self {
            Converged | MaxRoundsReached | QualityGateFailed | CriticalDisagreement => {
                RunStatus::Completed
            }
            InsufficientCandidates | BudgetExhausted | Timeout => RunStatus::Failed,
            Cancelled => RunStatus::Cancelled,
        }
    }

    /// Exit-code table from §9.
    #[must_use]
    pub fn exit_code(self) -> ExitCode {
        use TerminationReason::*;
        match self {
            Converged | MaxRoundsReached => ExitCode::Success,
            QualityGateFailed | CriticalDisagreement => ExitCode::LowConfidence,
            InsufficientCandidates => ExitCode::InsufficientCandidates,
            BudgetExhausted | Timeout => ExitCode::BudgetOrTimeout,
            Cancelled => ExitCode::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [TerminationReason; 8] = [
        TerminationReason::Converged,
        TerminationReason::MaxRoundsReached,
        TerminationReason::BudgetExhausted,
        TerminationReason::Timeout,
        TerminationReason::InsufficientCandidates,
        TerminationReason::QualityGateFailed,
        TerminationReason::CriticalDisagreement,
        TerminationReason::Cancelled,
    ];

    #[test]
    fn status_mapping_matches_spec_table() {
        use TerminationReason::*;
        assert_eq!(Converged.run_status(), RunStatus::Completed);
        assert_eq!(MaxRoundsReached.run_status(), RunStatus::Completed);
        assert_eq!(QualityGateFailed.run_status(), RunStatus::Completed);
        assert_eq!(CriticalDisagreement.run_status(), RunStatus::Completed);
        assert_eq!(InsufficientCandidates.run_status(), RunStatus::Failed);
        assert_eq!(BudgetExhausted.run_status(), RunStatus::Failed);
        assert_eq!(Timeout.run_status(), RunStatus::Failed);
        assert_eq!(Cancelled.run_status(), RunStatus::Cancelled);
    }

    #[test]
    fn exit_code_mapping_matches_spec_table() {
        use TerminationReason::*;
        assert_eq!(Converged.exit_code(), ExitCode::Success);
        assert_eq!(MaxRoundsReached.exit_code(), ExitCode::Success);
        assert_eq!(QualityGateFailed.exit_code(), ExitCode::LowConfidence);
        assert_eq!(CriticalDisagreement.exit_code(), ExitCode::LowConfidence);
        assert_eq!(
            InsufficientCandidates.exit_code(),
            ExitCode::InsufficientCandidates
        );
        assert_eq!(BudgetExhausted.exit_code(), ExitCode::BudgetOrTimeout);
        assert_eq!(Timeout.exit_code(), ExitCode::BudgetOrTimeout);
        assert_eq!(Cancelled.exit_code(), ExitCode::Cancelled);
    }

    #[test]
    fn exit_codes_are_the_documented_numbers() {
        assert_eq!(ExitCode::Success.as_i32(), 0);
        assert_eq!(ExitCode::General.as_i32(), 1);
        assert_eq!(ExitCode::ConfigInvalid.as_i32(), 2);
        assert_eq!(ExitCode::InsufficientCandidates.as_i32(), 3);
        assert_eq!(ExitCode::LowConfidence.as_i32(), 4);
        assert_eq!(ExitCode::BudgetOrTimeout.as_i32(), 5);
        assert_eq!(ExitCode::ReplayUnavailable.as_i32(), 6);
        assert_eq!(ExitCode::Cancelled.as_i32(), 7);
        assert_eq!(ExitCode::ReplayMismatch.as_i32(), 8);
    }

    #[test]
    fn every_termination_has_a_status_and_exit_code() {
        for reason in ALL {
            let _ = reason.run_status();
            assert!((0..=8).contains(&reason.exit_code().as_i32()));
        }
    }
}
