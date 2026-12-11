//! TOML configuration: §7.9 section types, §10 schema and validation rules.
//!
//! `Config::parse` / `Config::from_file` deserialize the file (§7.9, every section
//! rejects unknown fields), apply the §10 rules and expand `~` in
//! `general.database`. `Config::execution_budget` builds the run budget (§7.2);
//! `Config::resolve_budget` layers `Task.budget` and CLI overrides on top of
//! `[budget]` field by field (**CLI > Task.budget > TOML**, §7.2/§10).
//!
//! `~` is expanded from `$HOME` instead of pulling in `dirs`/`shellexpand`
//! (§10 names those crates; §6.3 keeps the MVP dependency set closed). The result
//! is the same for `~` and `~/…`, the only forms the §10 schema produces.
//!
//! Endpoint parsing and the private-address check come from
//! `converge_providers::endpoint`, the same helper the provider clients use, so the
//! workspace keeps one URL parser (§10 rules 18/19). It runs once here, at load
//! time; the per-request re-check against DNS rebinding (§10 rule 18) is still
//! missing — `Endpoint::ensure_private` is the call it will make.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::budget::request_floor;

use converge_models::{
    BudgetOverrides, ConsensusMode, ConvergeError, ExecutionBudget, ModelConfig, ProviderType,
    Strategy, TaskType,
};
use converge_providers::endpoint::Endpoint;

use crate::rubric::Rubric;
use serde::{Deserialize, Serialize};

/// Root of the §10 TOML config. A section left out entirely falls back to its
/// documented defaults; a section that is present must be complete (§7.9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub orchestration: OrchestrationConfig,
    #[serde(default)]
    pub consensus: ConsensusConfig,
    #[serde(default)]
    pub budget: BudgetConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub validators: ValidatorConfig,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
    pub default_strategy: Strategy,
    pub default_consensus: ConsensusMode,
    /// `None` means persistence is off (§10 rule 20).
    pub database: Option<PathBuf>,
    pub seed: u64,
    pub temperature: f32,
    /// §3.1 seeded profiles (`converge profile`); absent means every run starts cold.
    pub profile_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationConfig {
    pub initial_models: usize,
    pub min_successful_generations: usize,
    pub minimum_reviewers: usize,
    pub max_reviewers: usize,
    pub reviewer_add_below: f64,
    pub critical_disagreement_below: f64,
    pub reviewer_add_confidence_below: f64,
    pub minimum_model_diversity: usize,
    /// `None` = the family cap is off (default, §4.2.3).
    pub family_weight_cap: Option<f64>,
    pub exploration_epsilon: f64,
    pub profile_prior: f64,
    pub profile_prior_weight: u32,
}

/// A `*_weight` field overrides the active profile weight; `None` keeps the
/// profile value (§4.1). Classification keeps its 2/3–1/3 weights regardless.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsensusConfig {
    pub correctness_weight: Option<f64>,
    pub completeness_weight: Option<f64>,
    pub reasoning_weight: Option<f64>,
    pub practicality_weight: Option<f64>,
    pub minimum_quality_score: f64,
    pub min_score_gap: f64,
    pub low_confidence_below: f64,
    pub high_confidence_above: f64,
    /// Optional `n_eff / n` ratio used to discount optimistic confidence bands (C5).
    #[serde(default)]
    pub effective_votes_ratio: Option<f64>,
    /// Optional quality-lead cap: skip `Hybrid` synthesis when the #1 candidate passes
    /// `minimum_quality_score` and leads #2 by more than this margin (`0..=10`).
    #[serde(default)]
    pub synthesis_max_quality_gap: Option<f64>,
    /// Optional Round-1 early-convergence threshold (`(0, 1]`): stop after Round 1 when
    /// `rater_agreement >= threshold`, top candidate clears `minimum_quality_score`, and
    /// consensus lead is at least `min_score_gap`.
    #[serde(default)]
    pub early_stop_agreement: Option<f64>,
}

/// `[budget]` section; `ExecutionBudget::try_from` applies the budget-local §10
/// rules. No field here is optional, so a partial section is a parse error (§7.9,
/// §14.1 test 37).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    pub max_rounds: u8,
    pub max_models: usize,
    pub max_parallel_requests: usize,
    pub max_requests: u32,
    pub max_total_tokens: u64,
    pub max_output_tokens: u32,
    pub run_timeout_seconds: u64,
    pub request_timeout_seconds: u64,
    pub connect_timeout_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    pub max_retries: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    pub allow_public_endpoints: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatorConfig {
    pub enabled: Vec<String>,
    pub timeout_seconds: u64,
    pub sandbox: SandboxMode,
    /// Command argv invoked by the built-in `command` validator (`["python3", "check.py"]`).
    #[serde(default)]
    pub command: Vec<String>,
    /// Optional container image used by the `command` validator when `sandbox = "container"`.
    #[serde(default)]
    pub command_image: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    Container,
    None,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_strategy: Strategy::Adaptive,
            default_consensus: ConsensusMode::Hybrid,
            database: None,
            seed: 42,
            temperature: 0.2,
            profile_file: None,
        }
    }
}

impl Default for OrchestrationConfig {
    fn default() -> Self {
        Self {
            initial_models: 3,
            min_successful_generations: 3,
            minimum_reviewers: 2,
            max_reviewers: 5,
            reviewer_add_below: 0.75,
            critical_disagreement_below: 0.40,
            reviewer_add_confidence_below: 0.5,
            minimum_model_diversity: 2,
            family_weight_cap: None,
            exploration_epsilon: 0.15,
            profile_prior: 0.5,
            profile_prior_weight: 3,
        }
    }
}

impl Default for ConsensusConfig {
    fn default() -> Self {
        Self {
            correctness_weight: None,
            completeness_weight: None,
            reasoning_weight: None,
            practicality_weight: None,
            minimum_quality_score: 7.0,
            min_score_gap: 0.5,
            low_confidence_below: 0.45,
            high_confidence_above: 0.70,
            effective_votes_ratio: None,
            synthesis_max_quality_gap: None,
            early_stop_agreement: None,
        }
    }
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_rounds: 3,
            max_models: 3,
            max_parallel_requests: 5,
            max_requests: 59,
            max_total_tokens: 200_000,
            max_output_tokens: 4096,
            run_timeout_seconds: 600,
            request_timeout_seconds: 120,
            connect_timeout_seconds: 10,
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self { max_retries: 3 }
    }
}

impl Default for ValidatorConfig {
    fn default() -> Self {
        Self {
            enabled: vec!["code-compile".to_string()],
            timeout_seconds: 30,
            sandbox: SandboxMode::Container,
            command: Vec::new(),
            command_image: None,
        }
    }
}

impl Config {
    /// Parses and validates a config; every §10 violation is a `Config` error
    /// (exit code 2, §9). `~` is expanded after validation.
    pub fn parse(text: &str) -> Result<Self, ConvergeError> {
        let mut config: Self =
            toml::from_str(text).map_err(|err| ConvergeError::Config(err.to_string()))?;
        config.validate_for(config.general.default_strategy)?;
        if let Some(database) = config.general.database.take() {
            config.general.database = Some(expand_tilde(&database));
        }
        if let Some(profile_file) = config.general.profile_file.take() {
            config.general.profile_file = Some(expand_tilde(&profile_file));
        }
        Ok(config)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConvergeError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|err| {
            ConvergeError::Config(format!("cannot read {}: {err}", path.display()))
        })?;
        Self::parse(&text)
    }

    /// Validates the run under `strategy`. A run-time `AllModels` selection must
    /// pass §10 rule 21 before its first request even when the config default is
    /// `adaptive` (§14.1 test 35).
    ///
    /// Rule 22 needs no check: `RankOnly` makes no synthesis requests, and rule 9
    /// already applies the Hybrid upper bound.
    fn check_common(&self, violations: &mut Vec<String>) {
        self.check_rubric_weights(violations);
        self.check_models(violations);
        self.check_topology(violations);
        self.check_budget(violations);
        self.check_ranges(violations);
        self.check_validators(violations);
    }

    pub fn validate_for(&self, strategy: Strategy) -> Result<(), ConvergeError> {
        let mut violations = Vec::new();
        self.check_common(&mut violations);
        self.check_strategy(strategy, &mut violations);

        if violations.is_empty() {
            Ok(())
        } else {
            Err(config_error(violations))
        }
    }

    /// Runtime variant of [`Self::validate_for`] aware of `consensus_mode` and the resolved
    /// run `budget`: under `VerifyOnly`, `AllModels` performs a single generation round with
    /// zero reviews/revisions/synthesis and only needs `max_requests >= enabled_models`
    /// (§10 rule 21, §14.3 `P2-10`).
    pub fn validate_for_run(
        &self,
        strategy: Strategy,
        consensus_mode: ConsensusMode,
        budget: &ExecutionBudget,
    ) -> Result<(), ConvergeError> {
        let mut violations = Vec::new();
        self.check_common(&mut violations);
        check_execution_budget(budget, &mut violations);
        let enabled = self.enabled_models().count();
        if matches!(
            consensus_mode,
            ConsensusMode::VerifyOnly | ConsensusMode::MajorityVote
        ) {
            if strategy == Strategy::AllModels && u64::from(budget.max_requests) < enabled as u64 {
                push_rule(
                    &mut violations,
                    21,
                    format!(
                        "strategy all_models in a mode without peer review needs max_requests >= {enabled} for {enabled} enabled models, got {}",
                        budget.max_requests
                    ),
                );
            }
        } else {
            let initial_required =
                request_floor(self.orchestration.initial_models, budget.max_rounds);
            if u64::from(budget.max_requests) < initial_required {
                push_rule(
                    &mut violations,
                    9,
                    format!(
                        "max_requests ({}) must be >= {initial_required} for initial_models = {}, max_rounds = {} (§3.6)",
                        budget.max_requests, self.orchestration.initial_models, budget.max_rounds
                    ),
                );
            }
            if strategy == Strategy::AllModels {
                let required = request_floor(enabled, budget.max_rounds);
                if u64::from(budget.max_requests) < required {
                    push_rule(
                        &mut violations,
                        21,
                        format!(
                            "strategy all_models needs max_requests >= {required} for {enabled} enabled models, got {}",
                            budget.max_requests
                        ),
                    );
                }
            }
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(config_error(violations))
        }
    }

    /// Effective default consensus mode for `task_type` (post-`P0-10` hybrid routing):
    /// verifiable [`TaskType::Code`] tasks with at least one enabled validator skip peer
    /// review and default to [`ConsensusMode::VerifyOnly`], while non-verifiable task types
    /// keep `general.default_consensus`.
    #[must_use]
    pub fn default_consensus_for(&self, task_type: TaskType) -> ConsensusMode {
        if task_type == TaskType::Code && !self.validators.enabled.is_empty() {
            ConsensusMode::VerifyOnly
        } else {
            self.general.default_consensus
        }
    }

    /// Effective default strategy for `task_type`: non-verifiable [`TaskType::Generation`]
    /// tasks with no enabled validators and `general.default_strategy = Adaptive` route to
    /// [`Strategy::SingleBest`] (empirical 30-task non-verifiable comparison: `+0.933`
    /// blind-judge points and `+40 pp` net wins vs `AdaptiveHybrid` at ~39× fewer tokens),
    /// while explicit strategy choices and other task types keep `general.default_strategy`.
    #[must_use]
    pub fn default_strategy_for(&self, task_type: TaskType) -> Strategy {
        if task_type == TaskType::Generation
            && self.validators.enabled.is_empty()
            && self.general.default_strategy == Strategy::Adaptive
        {
            Strategy::SingleBest
        } else {
            self.general.default_strategy
        }
    }

    /// Models that generate candidates (§10 rules 3–7 count these).
    pub fn enabled_models(&self) -> impl Iterator<Item = &ModelConfig> {
        self.models.iter().filter(|model| model.enabled)
    }

    /// `[budget]` as a run budget; §10 rules 8/10/11 are re-applied here.
    pub fn execution_budget(&self) -> Result<ExecutionBudget, ConvergeError> {
        ExecutionBudget::try_from(&self.budget)
    }

    /// Effective budget with the §7.2 precedence: CLI > `Task.budget` > `[budget]`.
    pub fn resolve_budget(
        &self,
        task: Option<&BudgetOverrides>,
        cli: Option<&BudgetOverrides>,
    ) -> Result<ExecutionBudget, ConvergeError> {
        let mut budget = self.execution_budget()?;
        for overrides in [task, cli].into_iter().flatten() {
            budget = budget.merge(overrides);
        }
        let mut violations = Vec::new();
        check_execution_budget(&budget, &mut violations);
        if !violations.is_empty() {
            return Err(config_error(violations));
        }
        Ok(budget)
    }

    /// Rule 1. The config cannot know the active profile, so both four-criteria
    /// profiles go through the same resolver a run uses (§4.1); the weight sum and
    /// its tolerance live in [`Rubric::resolve`] alone.
    fn check_rubric_weights(&self, violations: &mut Vec<String>) {
        for task_type in [TaskType::Code, TaskType::Generation] {
            // `resolve` reports rule 1 violations as `ConvergeError::Config` only.
            if let Err(ConvergeError::Config(message)) = Rubric::resolve(task_type, &self.consensus)
            {
                push_rule(violations, 1, message);
            }
        }
    }

    /// Rules 2, 16, 18, 19, 23 and 24 for every entry of `[[models]]`.
    fn check_models(&self, violations: &mut Vec<String>) {
        let mut seen: HashSet<&str> = HashSet::new();
        for model in &self.models {
            if model.id.trim().is_empty() || model.model_name.trim().is_empty() {
                push_rule(
                    violations,
                    2,
                    format!("model `{}` needs a non-empty `id` and `model`", model.id),
                );
            }
            if model.context_window == 0 {
                push_rule(
                    violations,
                    2,
                    format!("model `{}`: context_window must be > 0", model.id),
                );
            }
            if !seen.insert(model.id.as_str()) {
                push_rule(violations, 2, format!("duplicate model id `{}`", model.id));
            }
            for (name, cost) in [
                ("cost_per_1k_input_tokens", model.cost_per_1k_input_tokens),
                ("cost_per_1k_output_tokens", model.cost_per_1k_output_tokens),
            ] {
                if !cost.is_finite() || cost < 0.0 {
                    push_rule(
                        violations,
                        16,
                        format!("model `{}`: {name} must be >= 0, got {cost}", model.id),
                    );
                }
            }
            if model.max_concurrency < 1 {
                push_rule(
                    violations,
                    24,
                    format!("model `{}`: max_concurrency must be >= 1", model.id),
                );
            }
            if model.provider == ProviderType::HuggingFace {
                push_rule(
                    violations,
                    23,
                    format!(
                        "model `{}` uses huggingface; supported providers are openai-compatible, \
                         anthropic, gemini (and ollama config alias)",
                        model.id
                    ),
                );
            }
            self.check_endpoint(model, violations);
        }
    }

    /// Rules 18 and 19: a valid `http(s)` endpoint, private unless explicitly
    /// allowed.
    fn check_endpoint(&self, model: &ModelConfig, violations: &mut Vec<String>) {
        let endpoint = match Endpoint::parse(&model.endpoint) {
            Ok(endpoint) => endpoint,
            Err(message) => {
                push_rule(violations, 19, format!("model `{}`: {message}", model.id));
                return;
            }
        };
        if !self.security.allow_public_endpoints {
            if let Err(message) = endpoint.ensure_private() {
                push_rule(violations, 18, format!("model `{}`: {message}", model.id));
            }
        } else if endpoint.is_http() {
            tracing::warn!(
                model = %model.id,
                "rule 19: allow_public_endpoints = true over plain http sends the API key in clear text; prefer https"
            );
        }
    }

    /// Rules 3–7: portfolio size and the reviewer/growth topology.
    fn check_topology(&self, violations: &mut Vec<String>) {
        let enabled = self.enabled_models().count();
        let orchestration = &self.orchestration;
        let budget = &self.budget;

        if enabled < 3 {
            push_rule(
                violations,
                3,
                format!("enabled_models must be >= 3, got {enabled}"),
            );
        }
        if orchestration.initial_models < 3 || orchestration.initial_models > enabled {
            push_rule(
                violations,
                4,
                format!(
                    "initial_models ({}) must be >= 3 and <= enabled_models ({enabled})",
                    orchestration.initial_models
                ),
            );
        }
        let generations = orchestration.min_successful_generations;
        if generations < 3 || generations > orchestration.initial_models {
            push_rule(
                violations,
                5,
                format!(
                    "min_successful_generations ({generations}) must be >= 3 and <= initial_models ({})",
                    orchestration.initial_models
                ),
            );
        }
        let effective_reviewers = orchestration.max_reviewers.min(enabled.saturating_sub(1));
        if orchestration.minimum_reviewers < 2
            || effective_reviewers < orchestration.minimum_reviewers
        {
            push_rule(
                violations,
                6,
                format!(
                    "minimum_reviewers ({}) must be >= 2 and <= maximum_reviewers_effective ({effective_reviewers})",
                    orchestration.minimum_reviewers
                ),
            );
        }
        if budget.max_models < orchestration.initial_models || budget.max_models > enabled {
            push_rule(
                violations,
                7,
                format!(
                    "max_models ({}) must be >= initial_models ({}) and <= enabled_models ({enabled})",
                    budget.max_models, orchestration.initial_models
                ),
            );
        }
    }

    /// Rules 8–11, plus rule 9's context-dependent request floor.
    fn check_budget(&self, violations: &mut Vec<String>) {
        check_budget_section(&self.budget, violations);

        let required = request_floor(self.orchestration.initial_models, self.budget.max_rounds);
        if u64::from(self.budget.max_requests) < required {
            push_rule(
                violations,
                9,
                format!(
                    "max_requests ({}) must be >= {required} for initial_models = {}, max_rounds = {} (§3.6)",
                    self.budget.max_requests,
                    self.orchestration.initial_models,
                    self.budget.max_rounds
                ),
            );
        }
    }

    /// Rules 12–15: confidence, quality and exploration ranges.
    fn check_ranges(&self, violations: &mut Vec<String>) {
        let consensus = &self.consensus;
        let low = consensus.low_confidence_below;
        let high = consensus.high_confidence_above;
        if !(0.0..=1.0).contains(&low) || !(0.0..=1.0).contains(&high) || low >= high {
            push_rule(
                violations,
                12,
                format!(
                    "need 0 <= low_confidence_below ({low}) < high_confidence_above ({high}) <= 1"
                ),
            );
        }
        if let Some(ratio) = consensus.effective_votes_ratio {
            if !ratio.is_finite() || ratio <= 0.0 || ratio > 1.0 {
                push_rule(
                    violations,
                    12,
                    format!("effective_votes_ratio must be within (0, 1], got {ratio}"),
                );
            }
        }
        if let Some(gap) = consensus.synthesis_max_quality_gap {
            if !gap.is_finite() || gap < 0.0 {
                push_rule(
                    violations,
                    13,
                    format!("synthesis_max_quality_gap must be >= 0, got {gap}"),
                );
            }
        }
        if let Some(agreement) = consensus.early_stop_agreement {
            if !agreement.is_finite() || agreement <= 0.0 || agreement > 1.0 {
                push_rule(
                    violations,
                    12,
                    format!("early_stop_agreement must be within (0, 1], got {agreement}"),
                );
            }
        }
        if !consensus.min_score_gap.is_finite() || consensus.min_score_gap < 0.0 {
            push_rule(
                violations,
                13,
                format!(
                    "min_score_gap must be >= 0, got {}",
                    consensus.min_score_gap
                ),
            );
        }
        if !(0.0..=10.0).contains(&consensus.minimum_quality_score) {
            push_rule(
                violations,
                13,
                format!(
                    "minimum_quality_score must be within 0..=10, got {}",
                    consensus.minimum_quality_score
                ),
            );
        }
        let epsilon = self.orchestration.exploration_epsilon;
        if !(0.0..=1.0).contains(&epsilon) {
            push_rule(
                violations,
                14,
                format!("exploration_epsilon must be within 0..=1, got {epsilon}"),
            );
        }
        if let Some(cap) = self.orchestration.family_weight_cap {
            if !(cap > 0.0 && cap <= 1.0) {
                push_rule(
                    violations,
                    14,
                    format!("family_weight_cap must be within (0, 1], got {cap}"),
                );
            }
        }
        if !(0.0..=2.0).contains(&self.general.temperature) {
            push_rule(
                violations,
                15,
                format!(
                    "temperature must be within 0..=2, got {}",
                    self.general.temperature
                ),
            );
        }
        if self.network.max_retries > 20 {
            push_rule(
                violations,
                15,
                format!(
                    "network.max_retries must be <= 20, got {}",
                    self.network.max_retries
                ),
            );
        }
        for (name, value) in [
            ("reviewer_add_below", self.orchestration.reviewer_add_below),
            (
                "critical_disagreement_below",
                self.orchestration.critical_disagreement_below,
            ),
            (
                "reviewer_add_confidence_below",
                self.orchestration.reviewer_add_confidence_below,
            ),
            ("profile_prior", self.orchestration.profile_prior),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                push_rule(
                    violations,
                    12,
                    format!("{name} must be within 0..=1, got {value}"),
                );
            }
        }
        if self.orchestration.minimum_model_diversity < 1 {
            push_rule(violations, 6, "minimum_model_diversity must be >= 1");
        }
        if self.orchestration.max_reviewers < self.orchestration.minimum_reviewers {
            push_rule(
                violations,
                6,
                format!(
                    "max_reviewers ({}) must be >= minimum_reviewers ({})",
                    self.orchestration.max_reviewers, self.orchestration.minimum_reviewers
                ),
            );
        }
    }

    fn check_validators(&self, violations: &mut Vec<String>) {
        if self.validators.timeout_seconds < 1 {
            push_rule(violations, 11, "validators.timeout_seconds must be >= 1");
        }
        if self.validators.enabled.iter().any(|name| name == "command")
            && self
                .validators
                .command
                .first()
                .is_none_or(|arg| arg.trim().is_empty())
        {
            push_rule(
                violations,
                19,
                "validators.command must provide a non-empty executable when `command` validator is enabled",
            );
        }
        if let Some(ref image) = self.validators.command_image {
            if let Err(err) = crate::validators::validate_command_image(image) {
                push_rule(violations, 19, err);
            }
        }
    }

    /// Rule 21: `all_models` must fit the request ceiling for the whole enabled
    /// portfolio, not just `initial_models`.
    fn check_strategy(&self, strategy: Strategy, violations: &mut Vec<String>) {
        if strategy != Strategy::AllModels {
            return;
        }
        let enabled = self.enabled_models().count();
        let required = request_floor(enabled, self.budget.max_rounds);
        if u64::from(self.budget.max_requests) < required {
            push_rule(
                violations,
                21,
                format!(
                    "strategy all_models needs max_requests >= {required} for {enabled} enabled models, got {}",
                    self.budget.max_requests
                ),
            );
        }
    }
}

/// The subset of budget fields shared by [`BudgetConfig`] and [`ExecutionBudget`] checks.
struct BudgetValues {
    max_rounds: u8,
    max_models: usize,
    max_parallel_requests: usize,
    max_requests: u32,
    max_total_tokens: u64,
    max_output_tokens: u32,
    connect: u64,
    request: u64,
    run: u64,
}

impl From<&BudgetConfig> for BudgetValues {
    fn from(budget: &BudgetConfig) -> Self {
        Self {
            max_rounds: budget.max_rounds,
            max_models: budget.max_models,
            max_parallel_requests: budget.max_parallel_requests,
            max_requests: budget.max_requests,
            max_total_tokens: budget.max_total_tokens,
            max_output_tokens: budget.max_output_tokens,
            connect: budget.connect_timeout_seconds,
            request: budget.request_timeout_seconds,
            run: budget.run_timeout_seconds,
        }
    }
}

impl From<&ExecutionBudget> for BudgetValues {
    fn from(budget: &ExecutionBudget) -> Self {
        Self {
            max_rounds: budget.max_rounds,
            max_models: budget.max_models,
            max_parallel_requests: budget.max_parallel_requests,
            max_requests: budget.max_requests,
            max_total_tokens: budget.max_total_tokens,
            max_output_tokens: budget.max_output_tokens,
            connect: budget.connect_timeout_seconds,
            request: budget.request_timeout_seconds,
            run: budget.run_timeout_seconds,
        }
    }
}

/// Rules 8, 10 and 11 — the ones decidable from `[budget]` alone.
fn check_budget_section(budget: &BudgetConfig, violations: &mut Vec<String>) {
    check_budget_values(BudgetValues::from(budget), violations);
}

fn check_execution_budget(budget: &ExecutionBudget, violations: &mut Vec<String>) {
    check_budget_values(BudgetValues::from(budget), violations);
}

fn check_budget_values(values: BudgetValues, violations: &mut Vec<String>) {
    let BudgetValues {
        max_rounds,
        max_models,
        max_parallel_requests,
        max_requests,
        max_total_tokens,
        max_output_tokens,
        connect,
        request,
        run,
    } = values;
    if max_rounds < 1 {
        push_rule(violations, 8, "max_rounds must be >= 1");
    }
    if max_models < 1 {
        push_rule(violations, 7, "max_models must be >= 1");
    }
    if max_parallel_requests < 1 {
        push_rule(violations, 24, "max_parallel_requests must be >= 1");
    }
    if max_requests < 1 {
        push_rule(violations, 9, "max_requests must be >= 1");
    }
    if max_total_tokens == 0
        || max_output_tokens == 0
        || max_total_tokens < u64::from(max_output_tokens)
    {
        push_rule(
            violations,
            10,
            format!(
                "need 0 < max_output_tokens ({max_output_tokens}) <= max_total_tokens ({max_total_tokens})"
            ),
        );
    }
    if connect == 0 || request == 0 || run == 0 || connect > request || request > run {
        push_rule(
            violations,
            11,
            format!("need 0 < connect ({connect}) <= request ({request}) <= run ({run})"),
        );
    }
}

impl TryFrom<&BudgetConfig> for ExecutionBudget {
    type Error = ConvergeError;

    /// Budget-local §10 rules (8, 10, 11); rules 9 and 21 need the orchestration
    /// section and are applied by `Config::validate_for`.
    fn try_from(budget: &BudgetConfig) -> Result<Self, Self::Error> {
        let mut violations = Vec::new();
        check_budget_section(budget, &mut violations);
        if !violations.is_empty() {
            return Err(config_error(violations));
        }
        Ok(Self {
            max_rounds: budget.max_rounds,
            max_models: budget.max_models,
            max_parallel_requests: budget.max_parallel_requests,
            max_requests: budget.max_requests,
            max_total_tokens: budget.max_total_tokens,
            max_output_tokens: budget.max_output_tokens,
            run_timeout_seconds: budget.run_timeout_seconds,
            request_timeout_seconds: budget.request_timeout_seconds,
            connect_timeout_seconds: budget.connect_timeout_seconds,
        })
    }
}

fn push_rule(violations: &mut Vec<String>, rule: u8, message: impl Into<String>) {
    violations.push(format!("rule {rule}: {}", message.into()));
}

fn config_error(violations: Vec<String>) -> ConvergeError {
    ConvergeError::Config(violations.join("; "))
}

/// `~`, `~/…`, or `~\…` against `$HOME` (falling back to `%USERPROFILE%` on Windows);
/// anything else is returned untouched.
fn expand_tilde(path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()));
    expand_tilde_with_home(path, home.as_deref())
}

fn expand_tilde_with_home(path: &Path, home: Option<&std::ffi::OsStr>) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    // `~/x`, `~\x`, and the bare `~`; `~name` is not a home shortcut and is left alone.
    let Some(rest) = text.strip_prefix('~') else {
        return path.to_path_buf();
    };
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        return path.to_path_buf();
    }
    match home {
        Some(home) if !home.is_empty() => {
            Path::new(home).join(rest.trim_start_matches(['/', '\\']))
        }
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::ExitCode;

    /// The §10 example: compact (3 models), every section present and valid.
    fn example_config() -> String {
        r#"
[general]
default_strategy = "adaptive"
default_consensus = "hybrid"
database = "~/.local/share/converge/converge.db"
seed = 42
temperature = 0.2

[orchestration]
initial_models = 3
min_successful_generations = 3
minimum_reviewers = 2
max_reviewers = 5
reviewer_add_below = 0.75
critical_disagreement_below = 0.40
reviewer_add_confidence_below = 0.5
minimum_model_diversity = 2
exploration_epsilon = 0.15
profile_prior = 0.5
profile_prior_weight = 3

[consensus]
correctness_weight = 0.40
completeness_weight = 0.25
reasoning_weight = 0.20
practicality_weight = 0.15
minimum_quality_score = 7.0
min_score_gap = 0.5
low_confidence_below = 0.45
high_confidence_above = 0.70

[budget]
max_rounds = 3
max_models = 3
max_parallel_requests = 5
max_requests = 59
max_total_tokens = 200000
max_output_tokens = 4096
run_timeout_seconds = 600
request_timeout_seconds = 120
connect_timeout_seconds = 10

[network]
max_retries = 3

[security]
allow_public_endpoints = false

[validators]
enabled = ["code-compile"]
timeout_seconds = 30
sandbox = "container"

[[models]]
id = "qwen"
provider = "openai-compatible"
endpoint = "http://192.168.68.55:8000/v1"
model = "Qwen2.5-3B"
family = "qwen"
context_window = 32768
enabled = true
max_concurrency = 2
cost_per_1k_input_tokens = 0.0
cost_per_1k_output_tokens = 0.0
api_key_env = "CONVERGE_QWEN_API_KEY"

[[models]]
id = "gemma"
provider = "openai-compatible"
endpoint = "http://192.168.68.56:8000/v1"
model = "Gemma-3-4B"
family = "gemma"
context_window = 131072
enabled = true
max_concurrency = 2
cost_per_1k_input_tokens = 0.0
cost_per_1k_output_tokens = 0.0
api_key_env = "CONVERGE_GEMMA_API_KEY"

[[models]]
id = "phi"
provider = "ollama"
endpoint = "http://192.168.68.57:11434"
model = "phi4-mini"
family = "phi"
context_window = 16384
enabled = true
max_concurrency = 2
cost_per_1k_input_tokens = 0.0
cost_per_1k_output_tokens = 0.0
"#
        .to_string()
    }

    /// Two more enabled models: the portfolio rule 21 needs to overflow 59.
    fn extra_models() -> &'static str {
        r#"
[[models]]
id = "llama"
provider = "ollama"
endpoint = "http://192.168.68.58:11434"
model = "llama3.2:3b"
family = "llama"
context_window = 32768
enabled = true

[[models]]
id = "mistral"
provider = "ollama"
endpoint = "http://192.168.68.59:11434"
model = "mistral:7b"
family = "mistral"
context_window = 32768
enabled = true
"#
    }

    /// §10: the documented example is valid and produces the documented budget.
    #[test]
    fn documented_example_parses_into_the_stated_budget() {
        let config = Config::parse(&example_config()).unwrap();

        assert_eq!(config.enabled_models().count(), 3);
        assert_eq!(config.validators.sandbox, SandboxMode::Container);
        let budget = config.execution_budget().unwrap();
        assert_eq!(budget.max_requests, 59);
        assert_eq!(budget.max_rounds, 3);
        assert_eq!(budget.max_total_tokens, 200_000);
        assert_eq!(budget.run_timeout_seconds, 600);

        let database = config.general.database.expect("database is set");
        assert!(
            database
                .to_string_lossy()
                .ends_with(".local/share/converge/converge.db")
        );
        if std::env::var_os("HOME").is_some() {
            assert!(database.is_absolute(), "{}", database.display());
        }
    }

    /// §14.1 test 19: an invalid `minimum_reviewers` is rejected.
    #[test]
    fn test19_invalid_minimum_reviewers_is_rejected() {
        let text = example_config().replace("minimum_reviewers = 2", "minimum_reviewers = 1");
        let err = Config::parse(&text).unwrap_err();

        assert_eq!(err.exit_code(), ExitCode::ConfigInvalid);
        assert!(err.to_string().contains("rule 6"), "{err}");
    }

    /// §14.1 test 19: `max_rounds = 0` is rejected.
    #[test]
    fn test19_zero_max_rounds_is_rejected() {
        let text = example_config().replace("max_rounds = 3", "max_rounds = 0");
        let err = Config::parse(&text).unwrap_err();

        assert_eq!(err.exit_code(), ExitCode::ConfigInvalid);
        assert!(err.to_string().contains("rule 8"), "{err}");
    }

    /// §14.1 test 35: a run-time `all_models` selection that does not fit the
    /// request ceiling is a config error before any request; the same config is
    /// valid under the `adaptive` default.
    #[test]
    fn test35_all_models_budget_overflow_is_a_config_error() {
        let text = example_config() + extra_models();
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.enabled_models().count(), 5);
        config
            .validate_for(Strategy::Adaptive)
            .expect("59 requests cover 3 initial models");

        let err = config.validate_for(Strategy::AllModels).unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::ConfigInvalid);
        assert!(err.to_string().contains("rule 21"), "{err}");
        assert!(err.to_string().contains("64"), "{err}");

        let optimized = text.replace(
            "default_strategy = \"adaptive\"",
            "default_strategy = \"all_models\"",
        );
        assert!(Config::parse(&optimized).is_err());
    }

    /// §14.1 test 37: a partial `[budget]` section is a parse error (§7.9).
    #[test]
    fn test37_partial_budget_section_is_a_parse_error() {
        let err = Config::parse("[budget]\nmax_rounds = 3\n").unwrap_err();

        assert_eq!(err.exit_code(), ExitCode::ConfigInvalid);
        assert!(err.to_string().contains("max_models"), "{err}");
    }

    /// §7.2: field-wise precedence CLI > `Task.budget` > `[budget]`.
    #[test]
    fn budget_overrides_are_merged_field_by_field() {
        let config = Config::parse(&example_config()).unwrap();
        let task = BudgetOverrides {
            max_requests: Some(70),
            max_rounds: Some(2),
            ..BudgetOverrides::default()
        };
        let cli = BudgetOverrides {
            max_requests: Some(80),
            ..BudgetOverrides::default()
        };

        let budget = config.resolve_budget(Some(&task), Some(&cli)).unwrap();
        assert_eq!(budget.max_requests, 80, "CLI wins over Task.budget");
        assert_eq!(budget.max_rounds, 2, "Task.budget wins over TOML");
        assert_eq!(
            budget.max_total_tokens, 200_000,
            "untouched field from TOML"
        );
        assert_eq!(budget.connect_timeout_seconds, 10);

        let budget = config.resolve_budget(None, None).unwrap();
        assert_eq!(budget, config.execution_budget().unwrap());
    }

    /// Rule 1: a single overridden weight has to keep the effective sum at 1.0.
    #[test]
    fn partial_weight_override_is_rejected_unless_the_set_sums_to_one() {
        let broken =
            example_config().replace("correctness_weight = 0.40", "correctness_weight = 0.50");
        let err = Config::parse(&broken).unwrap_err();
        assert!(err.to_string().contains("rule 1"), "{err}");

        let valid = example_config()
            .replace("correctness_weight = 0.40", "correctness_weight = 0.50")
            .replace("practicality_weight = 0.15", "practicality_weight = 0.05");
        Config::parse(&valid).expect("0.50 / 0.25 / 0.20 / 0.05 sums to 1.0");
    }

    /// Rules 18/19: a public endpoint is refused unless it is allowed explicitly.
    #[test]
    fn public_endpoints_are_rejected_unless_allowed() {
        let public = example_config().replace("192.168.68.55", "8.8.8.8");
        let err = Config::parse(&public).unwrap_err();
        assert!(err.to_string().contains("rule 18"), "{err}");

        let allowed = public.replace(
            "allow_public_endpoints = false",
            "allow_public_endpoints = true",
        );
        Config::parse(&allowed).expect("allow_public_endpoints = true accepts the endpoint");

        let unsupported =
            example_config().replace("http://192.168.68.57:11434", "ftp://192.168.68.57");
        let err = Config::parse(&unsupported).unwrap_err();
        assert!(err.to_string().contains("rule 19"), "{err}");

        // Rule 19: both `http://` and `https://` endpoints are accepted (TLS via rustls).
        let tls = example_config().replace(
            "http://192.168.68.55:8000/v1",
            "https://192.168.68.55:8000/v1",
        );
        Config::parse(&tls).expect("https endpoint is accepted");
    }

    /// D5: the endpoint & idempotency key is the portfolio `id`, so two distinct `id`s may
    /// serve the same upstream `model` name across different endpoints, while duplicate `id`s
    /// remain invalid under rule 2.
    #[test]
    fn same_upstream_model_name_on_distinct_ids_is_allowed() {
        let shared = example_config().replace("model = \"Gemma-3-4B\"", "model = \"Qwen2.5-3B\"");
        Config::parse(&shared).expect("distinct portfolio ids may share an upstream model name");

        let dup_id = example_config().replace("id = \"gemma\"", "id = \"qwen\"");
        let err = Config::parse(&dup_id).unwrap_err();
        assert!(err.to_string().contains("rule 2"), "{err}");
    }

    /// §7.9: `~/x` and the bare `~` expand to the home directory; `~name` is not a shortcut.
    #[test]
    fn tilde_expands_the_home_directory_and_nothing_else() {
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return;
        };
        assert_eq!(expand_tilde(Path::new("~")), home);
        assert_eq!(
            expand_tilde(Path::new("~/converge.db")),
            home.join("converge.db")
        );
        assert_eq!(
            expand_tilde(Path::new("~other/converge.db")),
            std::path::PathBuf::from("~other/converge.db")
        );
        assert_eq!(
            expand_tilde(Path::new("/tmp/converge.db")),
            std::path::PathBuf::from("/tmp/converge.db")
        );
        let win_home = std::ffi::OsStr::new("C:\\Users\\alice");
        assert_eq!(
            expand_tilde_with_home(Path::new("~"), Some(win_home)),
            std::path::PathBuf::from("C:\\Users\\alice")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~\\.local\\converge.db"), Some(win_home)),
            std::path::PathBuf::from("C:\\Users\\alice").join(".local\\converge.db")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~/converge.db"), None),
            std::path::PathBuf::from("~/converge.db")
        );
    }

    /// Rule 23: `huggingface` is a v0.3 provider and is rejected by validation.
    #[test]
    fn huggingface_provider_is_rejected() {
        let text = example_config().replace("provider = \"ollama\"", "provider = \"huggingface\"");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.to_string().contains("rule 23"), "{err}");
    }

    /// Rule 24: a model that can never hold a permit is a config error, not a hung run.
    #[test]
    fn a_model_without_permits_is_rejected() {
        let text = example_config().replace("max_concurrency = 2", "max_concurrency = 0");
        let err = Config::parse(&text).unwrap_err();
        assert!(err.to_string().contains("rule 24"), "{err}");
    }

    /// §7.9: every section rejects unknown keys, including the root.
    #[test]
    fn unknown_sections_and_fields_are_rejected() {
        let section = format!("{}[surprise]\nvalue = 1\n", example_config());
        let err = Config::parse(&section).unwrap_err();
        assert!(err.to_string().contains("surprise"), "{err}");

        let field = example_config().replace("seed = 42", "seed = 42\nsurprise = 1");
        let err = Config::parse(&field).unwrap_err();
        assert!(err.to_string().contains("surprise"), "{err}");
    }

    #[test]
    fn invalid_budget_override_is_rejected() {
        let cfg = Config::parse(&example_config()).unwrap();

        let err = cfg
            .resolve_budget(
                Some(&BudgetOverrides {
                    max_rounds: Some(0),
                    ..Default::default()
                }),
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("rule 8"), "{err}");

        let err = cfg
            .resolve_budget(
                None,
                Some(&BudgetOverrides {
                    request_timeout_seconds: Some(5),
                    ..Default::default()
                }),
            )
            .unwrap_err();
        assert!(err.to_string().contains("rule 11"), "{err}");
    }

    /// Post-`P0-10` hybrid routing: `Code` with enabled validators defaults to `VerifyOnly`,
    /// while `Code` without validators and non-verifiable task types keep `general.default_consensus`.
    #[test]
    fn default_consensus_for_routes_verifiable_code_to_verify_only() {
        let mut cfg = Config::parse(&example_config()).unwrap();
        assert_eq!(cfg.general.default_consensus, ConsensusMode::Hybrid);
        assert_eq!(
            cfg.default_consensus_for(TaskType::Code),
            ConsensusMode::VerifyOnly
        );
        assert_eq!(
            cfg.default_consensus_for(TaskType::Generation),
            ConsensusMode::Hybrid
        );
        assert_eq!(
            cfg.default_consensus_for(TaskType::Analysis),
            ConsensusMode::Hybrid
        );
        assert_eq!(
            cfg.default_consensus_for(TaskType::Classification),
            ConsensusMode::Hybrid
        );

        cfg.validators.enabled.clear();
        assert_eq!(
            cfg.default_consensus_for(TaskType::Code),
            ConsensusMode::Hybrid
        );
    }

    #[test]
    fn mixed_native_providers_and_command_image_parse() {
        let toml = r#"
[security]
allow_public_endpoints = true

[validators]
enabled = ["command"]
timeout_seconds = 30
sandbox = "container"
command = ["python3", "check.py"]
command_image = "python:3.12-slim"

[[models]]
id = "qwen"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8000/v1"
model = "qwen2.5:3b"
family = "qwen"
context_window = 32768
enabled = true

[[models]]
id = "claude"
provider = "anthropic"
endpoint = "http://127.0.0.1:8001/v1"
model = "claude-sonnet-4-5"
family = "anthropic"
context_window = 200000
enabled = true
api_key_env = "ANTHROPIC_API_KEY"

[[models]]
id = "gem"
provider = "gemini"
endpoint = "http://127.0.0.1:8002/v1beta"
model = "gemini-2.5-flash"
family = "gemini"
context_window = 1000000
enabled = true
api_key_env = "GEMINI_API_KEY"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.models[0].provider, ProviderType::OpenAiCompatible);
        assert_eq!(cfg.models[1].provider, ProviderType::Anthropic);
        assert_eq!(cfg.models[2].provider, ProviderType::Gemini);
        assert_eq!(
            cfg.validators.command_image.as_deref(),
            Some("python:3.12-slim")
        );
    }

    #[test]
    fn default_strategy_for_routes_validatorless_generation_to_single_best() {
        let mut cfg = Config::parse(&example_config()).unwrap();
        // `example_config` has `code-compile` enabled -> Generation stays `Adaptive`.
        assert_eq!(
            cfg.default_strategy_for(TaskType::Generation),
            Strategy::Adaptive
        );
        cfg.validators.enabled.clear();
        assert_eq!(
            cfg.default_strategy_for(TaskType::Generation),
            Strategy::SingleBest
        );
        assert_eq!(
            cfg.default_strategy_for(TaskType::Analysis),
            Strategy::Adaptive
        );
        assert_eq!(cfg.default_strategy_for(TaskType::Code), Strategy::Adaptive);

        cfg.general.default_strategy = Strategy::AllModels;
        assert_eq!(
            cfg.default_strategy_for(TaskType::Generation),
            Strategy::AllModels
        );
    }

    #[test]
    fn context_window_zero_is_rejected_by_rule_2() {
        let mut raw = example_config();
        raw = raw.replacen("context_window = 32768", "context_window = 0", 1);
        let err = Config::parse(&raw).unwrap_err();
        assert!(
            err.to_string().contains("context_window must be > 0"),
            "{err}"
        );
    }
}
