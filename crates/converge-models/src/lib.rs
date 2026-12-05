//! Shared data models — the single schema (DESIGN §7).
//!
//! This crate carries no decision logic: it defines only the types passed between
//! layers plus the error/exit-code mapping (§6.3).

pub mod budget;
pub mod candidate;
pub mod consensus;
pub mod error;
pub mod model;
pub mod profile;
pub mod review;
pub mod run;
pub mod task;

pub use budget::{BudgetOverrides, ExecutionBudget};
pub use candidate::{Candidate, CandidateKind, FinishReason, TokenUsage};
pub use consensus::{
    CheckStatus, ConfidenceBand, ConsensusResult, FinalSource, Flag, ValidationCheck,
    ValidationState, ValidationStatus,
};
pub use error::{ConvergeError, ExitCode, ProviderError};
pub use model::{ModelConfig, ProviderCapabilities, ProviderHealth, ProviderType};
pub use profile::{ModelProfile, ProfileError, ProfileObservations, QualityField};
pub use review::{Evaluation, RankGroup, ReviewSession, ReviewerResponse, ScoreEntry};
pub use run::{RunState, RunStatus, TerminationReason};
pub use task::{ConsensusMode, Strategy, Task, TaskType};
