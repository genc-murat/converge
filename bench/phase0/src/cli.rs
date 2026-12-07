//! `converge benchmark` argument surface (DESIGN §15.1.9; task `P0-01`).
//!
//! `run` is the default subcommand: `converge benchmark --dataset …` and
//! `converge benchmark run --dataset …` are the same invocation.

use std::fmt;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::dataset::Family;

/// One of the four Phase 0 arms (§15.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Arm {
    /// A — one model, best of n samples.
    #[value(name = "single-best-of-n")]
    SingleBestOfN,
    /// B — one model, self-consistency across n samples.
    #[value(name = "single-self-consistency")]
    SingleSelfConsistency,
    /// C — panel, verification only.
    #[value(name = "panel-verify-only")]
    PanelVerifyOnly,
    /// D — panel, ranking.
    #[value(name = "panel-rank")]
    PanelRank,
}

/// Canonical arm order, so every artifact lists the arms the same way.
pub const ALL_ARMS: [Arm; 4] = [
    Arm::SingleBestOfN,
    Arm::SingleSelfConsistency,
    Arm::PanelVerifyOnly,
    Arm::PanelRank,
];

impl fmt::Display for Arm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SingleBestOfN => "single-best-of-n",
            Self::SingleSelfConsistency => "single-self-consistency",
            Self::PanelVerifyOnly => "panel-verify-only",
            Self::PanelRank => "panel-rank",
        })
    }
}

/// Which quantity is held constant across arms (§15.1.3); also the value of
/// `provenance.budget_profile` in `summary.json`, so it serializes kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BudgetProfile {
    #[value(name = "equal-generations")]
    EqualGenerations,
    #[value(name = "equal-requests")]
    EqualRequests,
}

impl fmt::Display for BudgetProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EqualGenerations => "equal-generations",
            Self::EqualRequests => "equal-requests",
        })
    }
}

/// `--provider mock` is the CI smoke path (§15.1.9 step 6);
/// `openai-compatible` is the real path and reads its endpoints from
/// `--portfolio` (§8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProviderKind {
    Mock,
    #[value(name = "openai-compatible")]
    OpenAiCompatible,
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Mock => "mock",
            Self::OpenAiCompatible => "openai-compatible",
        })
    }
}

/// How the `code` family is scored (§15.1.12 "Skor"). `container` is the real
/// path; `mock` only exercises the wiring for `--provider mock` (§15.1.11/4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CodeScorerKind {
    Mock,
    Container,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct BenchmarkArgs {
    /// Omit the subcommand to run the arms (`run` is the default).
    #[command(subcommand)]
    pub command: Option<BenchmarkCommand>,

    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(Debug, Subcommand)]
pub enum BenchmarkCommand {
    /// Run the arms and write `runs.jsonl`, `summary.json`, `cost.json`.
    Run(RunArgs),
    /// Build `matrix.json`: `n_eff` and the φ matrix (§15.1.10).
    Matrix(MatrixArgs),
    /// Evaluate the Phase 0 gate; exit codes 0/10/11 are its own (§15.1.9).
    Gate(GateArgs),
    /// Import external Rust code tasks (MultiPL-E or generic JSONL) into Phase 0 JSONL.
    Import(crate::import::ImportArgs),
}

/// Step 0, 1, 2 and 6 of §15.1.9.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// JSONL dataset; every §15.1.9 command reads the same file. Required to
    /// run the arms; left out when only a subcommand is used.
    #[arg(long)]
    pub dataset: Option<PathBuf>,

    /// Arms to run; default is all four.
    #[arg(long, value_delimiter = ',', value_enum)]
    pub arms: Vec<Arm>,

    /// Seeds per task and arm.
    #[arg(long, default_value_t = 3)]
    pub seeds: u32,

    /// First N tasks per family in file order (pilot = 50); omit for all tasks.
    #[arg(long)]
    pub tasks: Option<usize>,

    /// Budget held constant across arms (§15.1.3).
    #[arg(long, value_enum, default_value = "equal-generations")]
    pub budget_profile: BudgetProfile,

    /// Families to keep; default is both.
    #[arg(long, value_delimiter = ',', value_enum)]
    pub families: Vec<Family>,

    /// Output directory for `summary.json` and `cost.json`; without it the run
    /// prints its results but writes no artifact.
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// `phase0.gate.toml`; its SHA-256 goes to `provenance.gate_config_hash`.
    #[arg(long)]
    pub gate: Option<PathBuf>,

    /// Provider under test; `mock` only validates the flow, never a measurement.
    #[arg(long, value_enum, default_value = "mock")]
    pub provider: ProviderKind,

    /// Portfolio TOML for a real provider: `[[models]]` in `ModelConfig` keys,
    /// `[generation_quality]` for arm A and `[judge]` for the blind judge.
    #[arg(long)]
    pub portfolio: Option<PathBuf>,

    /// `code` scoring: `container` runs `cargo test --offline` in the §7.8 image
    /// (needs a Docker daemon); `mock` keeps the mock flow Docker-free.
    #[arg(long, value_enum, default_value = "mock")]
    pub code_scorer: CodeScorerKind,

    /// Validate the dataset and print the plan only; writes no artifact.
    #[arg(long)]
    pub dry_run: bool,

    /// Resume from an existing `runs.jsonl` in `--output`, skipping completed pairs.
    #[arg(long)]
    pub resume: bool,
}

/// Step 3 of §15.1.9.
#[derive(Debug, Args)]
pub struct MatrixArgs {
    /// Directory holding the `runs.jsonl`/`summary.json` of step 1.
    #[arg(long)]
    pub results: PathBuf,

    /// Families to report; default is both.
    #[arg(long, value_delimiter = ',', value_enum)]
    pub families: Vec<Family>,

    #[arg(long)]
    pub output: Option<PathBuf>,
}

/// Step 0b, 4 and 5 of §15.1.9.
#[derive(Debug, Args)]
pub struct GateArgs {
    /// Directory of the equal-generations run (step 1).
    #[arg(long)]
    pub results: Option<PathBuf>,

    /// Directory of the equal-requests run (step 2): it labels `Δ_multi` and
    /// must score the same tasks as step 1.
    #[arg(long = "eq-results")]
    pub eq_results: Option<PathBuf>,

    /// `phase0.gate.toml`: thresholds, `blind_judge_model`, `gate_config_hash`.
    #[arg(long)]
    pub gate: Option<PathBuf>,

    /// `pilot.json` from step 0; `--dry-run` turns it into `min_tasks` only.
    #[arg(long)]
    pub pilot: Option<PathBuf>,

    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Human-readable report next to `gate.json` (step 5).
    #[arg(long)]
    pub report: Option<PathBuf>,

    /// Compute `min_tasks` from the pilot; takes no decision.
    #[arg(long)]
    pub dry_run: bool,
}
