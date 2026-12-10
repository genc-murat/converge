//! `converge-core` — public API, engine, orchestration, evaluation,
//! storage and validators.

pub mod api;
pub mod budget;
pub mod concurrency;
pub mod config;
pub mod data;
pub mod dataset;
pub mod orchestration;
mod request;
pub mod review;
pub mod rubric;
pub mod seeding;
pub mod storage;
pub mod templates;
mod text;
pub mod utility;
pub mod validators;
pub mod visible;

pub use converge_consensus as consensus;
pub use converge_consensus::{
    agreement, convergence, effective_votes, quality, ranking, reviewers, revision, selection,
    synthesis, weights,
};

pub use api::{
    Converge, Engine, ExecuteOptions, ProgressEvent, RunStream, parse_consensus_mode,
    parse_strategy, parse_task_type, task_from_file, task_from_toml,
};
pub use budget::{
    CONTEXT_SAFETY_MARGIN, ConservativeByteEstimator, MIN_OUTPUT_TOKENS, SubwordHeuristicEstimator,
    TokenEstimator, est_prompt, est_prompt_with, estimate_text_tokens, fit_context_window,
    fit_request_context,
};
pub use config::Config;
pub use converge_models as models;
pub use converge_providers as providers;
pub use rubric::Rubric;
pub use storage::RunSummary;
pub use validators::{
    CodeCompile, CodeTest, CommandValidator, JsonSchemaValidator, Validator, compile_and_test,
};

/// Replay prerequisite: same code version as the recorded run (§7.7, §11.5 rule 4).
pub const CODE_VERSION: &str = env!("CARGO_PKG_VERSION");
