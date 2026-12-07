//! `converge-core` — public API, engine, orchestration, evaluation, consensus,
//! storage and validators.
//!
//! In the MVP these layers live as modules inside this crate; splitting them into
//! separate crates happens in v0.2, once the trait surfaces settle (§6.2).

pub mod agreement;
pub mod api;
pub mod budget;
pub mod concurrency;
pub mod config;
pub mod convergence;
pub mod data;
pub mod dataset;
pub mod effective_votes;
pub mod orchestration;
pub mod quality;
pub mod ranking;
mod request;
pub mod review;
pub mod reviewers;
pub mod revision;
pub mod rubric;
pub mod seeding;
pub mod selection;
pub mod storage;
pub mod synthesis;
pub mod templates;
mod text;
pub mod utility;
pub mod validators;
pub mod visible;
pub mod weights;

pub use api::{
    Converge, Engine, parse_consensus_mode, parse_strategy, parse_task_type, task_from_file,
    task_from_toml,
};
pub use config::Config;
pub use converge_models as models;
pub use converge_providers as providers;
pub use rubric::Rubric;

/// Replay prerequisite: same code version as the recorded run (§7.7, §11.5 rule 4).
pub const CODE_VERSION: &str = env!("CARGO_PKG_VERSION");
