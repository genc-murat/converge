//! §13 library surface: `Converge` and the engine behind it.
//!
//! `Converge` is the public entry point — config in, task in, `ConsensusResult` out — and
//! `Engine` is the part that runs. One `execute` is one round: generation (§3.4), the
//! reviewers' ranking and scores (§3.4, §4.2), the weighted consensus (§4.2.3, §4.2.4), the
//! quality gate (§4.2.5, §4.2.6), validation (§4.6) and the §4.2.7/§4.7.2 final selection.
//! Everything the decision needs is written before it is made: the run and its task, the
//! round's candidates, the request rows, the review sessions and finally the result, so a
//! replay has the same inputs.
//!
//! `execute` is the §5 round loop: each round generates, validates and reviews; the critical
//! path may revise and re-evaluate (§4.5), the portfolio may grow between rounds (§3.3), and
//! `convergence::stop` decides whether the run ends. Once it does, §4.7.1 synthesis is tried
//! exactly once under `Hybrid`, and the §4.7.2 fallback chain answers for a rejected or
//! `RankOnly` run. [`decide::decide`] repeats the whole sequence over the recorded rows, which is what
//! makes `replay` the same computation.

mod decide;
mod drive;
mod phases;
mod replay;
mod stream;
mod task_file;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use converge_models::{
    BudgetOverrides, ConsensusMode, ConsensusResult, ConvergeError, ExecutionBudget, FinalSource,
    Flag, ModelConfig, ModelProfile, RunState, RunStatus, Strategy, Task, TaskType,
    TerminationReason,
};
use converge_providers::{HttpTimeouts, ModelProvider, PortfolioProvider};
use rand::SeedableRng;
use rand::rngs::StdRng;
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use uuid::Uuid;

use self::decide::{active_set, digest, round_state};
use self::drive::DriveInput;
use self::replay::{decision_snapshots, reparse};
use self::stream::{EventSinks, SinkGuard, emit_event};
use crate::budget::{ConservativeByteEstimator, Ledger, TokenEstimator};
use crate::config::Config;
use crate::rubric::Rubric;
use crate::validators::Validator;
use crate::{seeding, storage, templates, utility};

pub use stream::{ExecuteOptions, ProgressEvent, RunStream};
pub use task_file::{
    parse_consensus_mode, parse_strategy, parse_task_type, task_from_file, task_from_toml,
};

/// §13: the round a fresh run starts at; the checkpoint always names the next one.
const FIRST_ROUND: u8 = 1;

/// §13: the public library entry point.
pub struct Converge {
    engine: Arc<Engine>,
}

impl Converge {
    pub async fn from_file(path: impl AsRef<Path>) -> Result<Self, ConvergeError> {
        Self::from_config(Config::from_file(path)?).await
    }

    /// §9 `runs cancel` without a provider: the command only writes `runs.status`, so a
    /// missing API key cannot stop it. Without a database there is no run to cancel.
    pub async fn cancel_at(config: Config, run_id: Uuid) -> Result<bool, ConvergeError> {
        let Some(path) = &config.general.database else {
            return Err(ConvergeError::Storage(
                "`runs cancel` needs a database; without one the run has no record to cancel"
                    .to_string(),
            ));
        };
        let pool = storage::open(path).await?;
        let cancelled = storage::cancel_run(&pool, run_id).await?;
        storage::checkpoint(&pool).await?;
        Ok(cancelled)
    }

    /// §11.5 replay without constructing a provider (needs no API keys).
    pub async fn replay_at(config: Config, run_id: Uuid) -> Result<ConsensusResult, ConvergeError> {
        let Some(path) = &config.general.database else {
            return Err(ConvergeError::Storage(
                "`replay` needs a database; without one there is no recorded run to replay"
                    .to_string(),
            ));
        };
        let pool = storage::open(path).await?;
        replay::replay_pool(&pool, &ConservativeByteEstimator, run_id).await
    }

    pub async fn from_config(config: Config) -> Result<Self, ConvergeError> {
        let engine = Engine::new(config).await?;
        Ok(Self {
            engine: Arc::new(engine),
        })
    }

    /// §13: construct `Converge` with an explicit [`ModelProvider`] implementation.
    pub async fn with_provider(
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, ConvergeError> {
        let engine = Engine::with_provider(config, provider).await?;
        Ok(Self {
            engine: Arc::new(engine),
        })
    }

    /// §7.8 / §13 (v0.2): registers a custom validator so enabling its `name()` under
    /// `[validators].enabled` runs it during candidate and synthesis validation.
    pub fn register_validator(&self, validator: Arc<dyn Validator>) {
        self.engine.register_validator(validator);
    }

    /// E4: replaces the token estimator used when computing fallback token spending for
    /// requests whose provider omitted token usage.
    pub fn set_token_estimator(&self, estimator: Arc<dyn TokenEstimator>) {
        self.engine.set_token_estimator(estimator);
    }

    pub async fn execute(&self, task: Task) -> Result<ConsensusResult, ConvergeError> {
        self.execute_with_options(task, ExecuteOptions::default())
            .await
    }

    /// §13 (v0.2): execute `task` with per-run strategy, consensus, budget, seed, or
    /// temperature overrides without mutating the loaded config.
    pub async fn execute_with_options(
        &self,
        task: Task,
        options: ExecuteOptions,
    ) -> Result<ConsensusResult, ConvergeError> {
        self.engine.execute_with_options(task, options).await
    }

    /// §13 (v0.2): execute `task` in the background and stream live [`ProgressEvent`]s
    /// alongside the final [`ConsensusResult`] handle.
    #[must_use]
    pub fn execute_stream(&self, task: Task, options: ExecuteOptions) -> RunStream {
        let run_id = Uuid::new_v4();
        let (tx, events) = mpsc::unbounded_channel();
        if let Ok(mut guard) = self.engine.event_sinks.write() {
            guard.insert(run_id, tx);
        }
        let engine = Arc::clone(&self.engine);
        let handle = tokio::spawn(async move {
            let _guard = SinkGuard::new(Arc::clone(&engine.event_sinks), run_id);
            engine.execute_internal(task, options, Some(run_id)).await
        });
        RunStream {
            run_id,
            events,
            handle,
        }
    }

    /// §13 (v0.2): returns recorded runs, newest first.
    pub async fn list_runs(&self, limit: u32) -> Result<Vec<storage::RunSummary>, ConvergeError> {
        self.engine.list_runs(limit).await
    }

    #[must_use]
    pub fn default_strategy(&self) -> Strategy {
        self.engine.config.general.default_strategy
    }

    /// Effective default strategy for `task_type`: validator-less [`TaskType::Generation`]
    /// tasks with `general.default_strategy = Adaptive` default to [`Strategy::SingleBest`],
    /// while other task types and explicit overrides keep `general.default_strategy`.
    #[must_use]
    pub fn default_strategy_for(&self, task_type: TaskType) -> Strategy {
        self.engine.config.default_strategy_for(task_type)
    }

    #[must_use]
    pub fn default_consensus(&self) -> ConsensusMode {
        self.engine.config.general.default_consensus
    }

    /// Effective default consensus mode for `task_type`: verifiable [`TaskType::Code`] tasks
    /// with enabled validators default to [`ConsensusMode::VerifyOnly`] (post-`P0-10`), while
    /// non-verifiable task types keep `general.default_consensus`.
    #[must_use]
    pub fn default_consensus_for(&self, task_type: TaskType) -> ConsensusMode {
        self.engine.config.default_consensus_for(task_type)
    }

    /// Parses a TOML task file (§9) and resolves omitted `strategy` / `consensus_mode` fields
    /// against this engine's defaults ([`Self::default_strategy_for`],
    /// [`Self::default_consensus_for`]).
    pub fn load_task_file(&self, path: impl AsRef<Path>) -> Result<Task, ConvergeError> {
        self.load_task_file_with_type(path, None)
    }

    /// Parses a TOML task file (§9) with an optional CLI `--task-type` override applied
    /// *before* resolving omitted `strategy` and `consensus_mode` defaults.
    pub fn load_task_file_with_type(
        &self,
        path: impl AsRef<Path>,
        task_type: Option<TaskType>,
    ) -> Result<Task, ConvergeError> {
        task_file::task_from_file_with_defaults(
            path,
            task_type,
            |resolved| self.default_strategy_for(resolved),
            |resolved| self.default_consensus_for(resolved),
        )
    }

    #[must_use]
    pub fn default_seed(&self) -> u64 {
        self.engine.config.general.seed
    }

    #[must_use]
    pub fn profiles(&self) -> BTreeMap<String, ModelProfile> {
        self.engine.profiles_snapshot()
    }

    pub async fn get_run(&self, run_id: Uuid) -> Result<RunState, ConvergeError> {
        self.engine.get_run(run_id).await
    }

    pub async fn replay(&self, run_id: Uuid) -> Result<ConsensusResult, ConvergeError> {
        self.engine.replay(run_id).await
    }

    /// Token totals use the same recorded usage as the run budget. Older rows may need
    /// the configured estimator or the candidate usage fallback.
    pub async fn run_tokens(&self, run_id: Uuid) -> Result<(u64, u64), ConvergeError> {
        let estimator = self.engine.token_estimator();
        if let Some(usage) = storage::token_usage(&self.engine.pool, run_id, &*estimator).await? {
            return Ok(usage);
        }

        let candidates = storage::load_candidates(&self.engine.pool, run_id).await?;
        Ok(candidates
            .iter()
            .fold((0u64, 0u64), |(input, output), candidate| {
                (
                    input.saturating_add(candidate.token_usage.input_tokens.unwrap_or(0)),
                    output.saturating_add(candidate.token_usage.output_tokens.unwrap_or(0)),
                )
            }))
    }

    pub(crate) fn dataset_config_digest(&self) -> Result<String, ConvergeError> {
        let config = toml::to_string(&self.engine.config).map_err(|err| {
            ConvergeError::Config(format!("cannot fingerprint dataset config: {err}"))
        })?;
        Ok(digest(&config))
    }

    #[must_use]
    pub fn enabled_validators(&self) -> &[String] {
        &self.engine.config.validators.enabled
    }

    /// §9 `runs cancel`: flips `runs.status` and says whether anything was still running.
    pub async fn cancel(&self, run_id: Uuid) -> Result<bool, ConvergeError> {
        self.engine.cancel(run_id).await
    }

    /// §9/§12.1 `runs resume`: the round loop from `runs.current_round`, over the candidates,
    /// sessions and replies the run already recorded. A cancelled run cannot be resumed and a
    /// completed one is answered from its recorded result.
    pub async fn resume(&self, run_id: Uuid) -> Result<ConsensusResult, ConvergeError> {
        self.engine.resume(run_id).await
    }

    /// §12.4: a graceful shutdown — the running loop stops at its next phase transition,
    /// folds the WAL into the database file and returns `Cancelled`. The checkpoint keeps the
    /// last completed round, so `runs resume` continues from there.
    pub fn shutdown(&self) {
        self.engine.interrupted.store(true, Ordering::Relaxed);
    }
}

/// The configured engine: one storage boundary, one provider, the validated config.
pub struct Engine {
    config: Config,
    pool: SqlitePool,
    provider: Arc<dyn ModelProvider>,
    /// §3.1: seeded and online-updated profiles, keyed by portfolio `id`; empty means cold start.
    profiles: Arc<RwLock<BTreeMap<String, ModelProfile>>>,
    /// §7.8 / §13 (v0.2): user-registered custom validators, keyed by `Validator::name`.
    validators: RwLock<BTreeMap<String, Arc<dyn Validator>>>,
    /// E4: fallback token estimator for unreported provider responses.
    token_estimator: RwLock<Arc<dyn TokenEstimator>>,
    /// §13 (v0.2): active `execute_stream` subscribers keyed by `run_id`.
    event_sinks: EventSinks,
    /// §12.4: the graceful-shutdown flag `Converge::shutdown` raises.
    interrupted: Arc<AtomicBool>,
}

impl Engine {
    /// Constructs an engine from explicit components (used by `Engine::new`,
    /// `Engine::with_provider`, and unit tests).
    pub(crate) fn from_parts(
        config: Config,
        pool: SqlitePool,
        provider: Arc<dyn ModelProvider>,
        profiles: BTreeMap<String, ModelProfile>,
    ) -> Self {
        Self {
            config,
            pool,
            provider,
            profiles: Arc::new(RwLock::new(profiles)),
            validators: RwLock::new(BTreeMap::new()),
            token_estimator: RwLock::new(Arc::new(ConservativeByteEstimator)),
            event_sinks: Arc::new(RwLock::new(HashMap::new())),
            interrupted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The production construction: the wire provider is built from the portfolio (§8.1) and
    /// storage from `general.database` (§11.3); without a database (§10 rule 20) the run's
    /// records live in memory and nothing is left on disk.
    pub async fn new(config: Config) -> Result<Self, ConvergeError> {
        // §8.3: the configured connect timeout reaches the client; the request timeout is
        // left to `request::generate`, which bounds each attempt with the run's resolved
        // budget (so a task or CLI override above the config value is honoured).
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(config.budget.connect_timeout_seconds),
            request: None,
        };
        let provider: Arc<dyn ModelProvider> = Arc::new(
            PortfolioProvider::from_models_with_timeouts(&config.models, timeouts)?,
        );
        Self::with_provider(config, provider).await
    }

    /// Constructs the engine with a caller-supplied [`ModelProvider`].
    pub async fn with_provider(
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, ConvergeError> {
        let pool = match &config.general.database {
            Some(path) => storage::open(path).await?,
            None => storage::open_memory().await?,
        };
        let profiles = match &config.general.profile_file {
            Some(path) => seeding::load_profiles(path)?,
            None => BTreeMap::new(),
        };
        Ok(Self::from_parts(config, pool, provider, profiles))
    }

    /// §7.8 / §13 (v0.2): registers a custom validator on this engine instance.
    pub fn register_validator(&self, validator: Arc<dyn Validator>) {
        let mut guard = self
            .validators
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(validator.name().to_string(), validator);
    }

    /// E4: replaces the fallback token estimator used for unreported provider responses.
    pub fn set_token_estimator(&self, estimator: Arc<dyn TokenEstimator>) {
        let mut guard = self
            .token_estimator
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = estimator;
    }

    pub(super) fn token_estimator(&self) -> Arc<dyn TokenEstimator> {
        self.token_estimator
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// §13 (v0.2): returns recorded runs, newest first.
    pub async fn list_runs(&self, limit: u32) -> Result<Vec<storage::RunSummary>, ConvergeError> {
        storage::recent_runs(&self.pool, i64::from(limit)).await
    }

    pub(super) fn validators_snapshot(&self) -> BTreeMap<String, Arc<dyn Validator>> {
        self.validators
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(super) fn profiles_snapshot(&self) -> BTreeMap<String, ModelProfile> {
        self.profiles
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn profiles(&self) -> BTreeMap<String, ModelProfile> {
        self.profiles_snapshot()
    }

    /// §3.1: the run's `profile_snapshot` — every selected model's seeded profile,
    /// cold start for one the file does not cover. `latency`/`cost` are the run-start
    /// values, never an earlier run's means.
    fn profile_snapshot(
        profiles: &BTreeMap<String, ModelProfile>,
        models: &[ModelConfig],
    ) -> Result<String, ConvergeError> {
        let snapshot: BTreeMap<&str, ModelProfile> = models
            .iter()
            .map(|model| {
                let profile = profiles
                    .get(&model.id)
                    .cloned()
                    .unwrap_or_else(|| ModelProfile::cold_start(model.id.clone()));
                (model.id.as_str(), profile)
            })
            .collect();
        serde_json::to_string(&snapshot)
            .map_err(|err| ConvergeError::Config(format!("cannot snapshot the profiles: {err}")))
    }

    fn check_task_schema(&self, task: &Task) -> Result<(), ConvergeError> {
        let name = crate::validators::JsonSchemaValidator::NAME;
        if self
            .config
            .validators
            .enabled
            .iter()
            .any(|enabled| enabled == name)
            && !self.validators_snapshot().contains_key(name)
        {
            crate::validators::check_task_schema(task)?;
        }
        Ok(())
    }

    /// §13: one task, the §5 round loop, one result. Each round generates, validates and
    /// reviews; the critical path may revise and re-evaluate (§4.5), the portfolio may grow
    /// between rounds (§3.3), and `convergence::stop` says whether the run ends. `Err(
    /// InsufficientCandidates)` when a round produced nothing to decide on — a generation
    /// below the quorum or no candidate left with a consensus. A quality-gate veto is an
    /// `Ok` result with `QualityGateFailed`.
    pub async fn execute(&self, task: Task) -> Result<ConsensusResult, ConvergeError> {
        self.execute_with_options(task, ExecuteOptions::default())
            .await
    }

    pub async fn execute_with_options(
        &self,
        task: Task,
        options: ExecuteOptions,
    ) -> Result<ConsensusResult, ConvergeError> {
        self.execute_internal(task, options, None).await
    }

    pub(super) async fn execute_internal(
        &self,
        mut task: Task,
        options: ExecuteOptions,
        preallocated_run_id: Option<Uuid>,
    ) -> Result<ConsensusResult, ConvergeError> {
        if let Some(strategy) = options.strategy {
            task.strategy = strategy;
        }
        if let Some(consensus_mode) = options.consensus_mode {
            task.consensus_mode = consensus_mode;
        }
        task.budget = merge_budget_overrides(task.budget.take(), options.budget);
        self.check_task_schema(&task)?;

        let seed = options.seed.unwrap_or(self.config.general.seed);
        let temperature = options
            .temperature
            .unwrap_or(self.config.general.temperature);
        if !(0.0..=2.0).contains(&temperature) {
            return Err(ConvergeError::Config(format!(
                "rule 15: temperature must be within 0..=2, got {temperature}"
            )));
        }

        let rubric = Rubric::resolve(task.task_type, &self.config.consensus)?;
        let profiles = self.profiles_snapshot();
        let models = self.models_for(&task, seed, &profiles);

        let run_id = preallocated_run_id.unwrap_or_else(Uuid::new_v4);
        let config_snapshot = if seed == self.config.general.seed
            && (temperature - self.config.general.temperature).abs() <= f32::EPSILON
        {
            toml::to_string(&self.config)
        } else {
            let mut patched = self.config.clone();
            patched.general.seed = seed;
            patched.general.temperature = temperature;
            toml::to_string(&patched)
        }
        .map_err(|err| ConvergeError::Config(format!("cannot snapshot the config: {err}")))?;
        let rubric_snapshot = serde_json::to_string(&rubric)
            .map_err(|err| ConvergeError::Storage(format!("cannot snapshot the rubric: {err}")))?;
        let all_enabled: Vec<ModelConfig> = self.config.enabled_models().cloned().collect();
        let profile_snapshot = Self::profile_snapshot(&profiles, &all_enabled)?;
        let prompt_snapshot = templates::snapshot()?;

        storage::insert_task(&self.pool, &task).await?;
        storage::insert_run(
            &self.pool,
            &storage::NewRun {
                run_id,
                task: &task,
                profile_snapshot: &profile_snapshot,
                config_snapshot: &config_snapshot,
                prompt_template_version: templates::VERSION,
                prompt_template_snapshot: &prompt_snapshot,
                rubric_snapshot: &rubric_snapshot,
                seed,
                temperature,
                config_hash: &digest(&config_snapshot),
                started_at: Utc::now(),
            },
        )
        .await?;

        self.event(
            run_id,
            None,
            "run_started",
            serde_json::json!({
                "strategy": task.strategy,
                "consensus_mode": task.consensus_mode,
                "models": models.len(),
            }),
        )
        .await?;
        let outcome = match self.checked_budget(&task) {
            Ok(budget) => {
                self.drive(DriveInput {
                    run_id,
                    task: &task,
                    models,
                    profiles,
                    candidates: Vec::new(),
                    sessions: Vec::new(),
                    previous: None,
                    round: FIRST_ROUND,
                    seed,
                    temperature,
                    budget,
                    rubric,
                    resume_models: None,
                })
                .await
            }
            Err(error) => Err(error),
        };
        self.record_failure(run_id, outcome).await
    }

    pub async fn get_run(&self, run_id: Uuid) -> Result<RunState, ConvergeError> {
        storage::load_run(&self.pool, run_id)
            .await?
            .ok_or_else(|| ConvergeError::Storage(format!("run {run_id} not found")))
    }

    /// §9 `runs cancel`: the command is not a second writer; it flips `runs.status` and the
    /// running process reads that one column back at a phase transition.
    pub async fn cancel(&self, run_id: Uuid) -> Result<bool, ConvergeError> {
        storage::cancel_run(&self.pool, run_id).await
    }

    /// §9/§12.1: `runs resume` — the run's task and its checkpoint from `runs.current_round`,
    /// over the candidates, sessions and recorded replies. The loop enters at that round, so a
    /// finished round is never generated again (§14.1 test 22).
    pub async fn resume(&self, run_id: Uuid) -> Result<ConsensusResult, ConvergeError> {
        let summary = storage::load_summary(&self.pool, run_id)
            .await?
            .ok_or_else(|| ConvergeError::Storage(format!("run {run_id} not found")))?;
        if summary.status == RunStatus::Cancelled {
            return Err(ConvergeError::Cancelled);
        }
        if summary.status == RunStatus::Completed
            || summary.termination == Some(TerminationReason::BudgetExhausted)
        {
            if let Some(result) = storage::load_result(&self.pool, run_id).await? {
                return Ok(result);
            }
            if summary.status == RunStatus::Completed {
                return Err(ConvergeError::Storage(format!(
                    "run {run_id} completed without a result"
                )));
            }
        }
        let task = storage::load_task(&self.pool, summary.task_id)
            .await?
            .ok_or_else(|| ConvergeError::Storage(format!("task {} not found", summary.task_id)))?;
        let round = summary.current_round;
        let inputs = storage::load_replay_inputs(&self.pool, run_id)
            .await?
            .ok_or_else(|| ConvergeError::Storage(format!("run {run_id} not found")))?;
        let (mut config, rubric, profiles) = decision_snapshots(run_id, &inputs)?;
        // The provider was built from the live portfolio. Reject changed routes before
        // touching a checkpoint, rather than sending a recorded model's work elsewhere.
        if config.models != self.config.models {
            return Err(ConvergeError::Config(
                "resume requires the recorded model portfolio".to_owned(),
            ));
        }
        let seed = config.general.seed;
        let temperature = config.general.temperature;
        config.general.profile_file = self.config.general.profile_file.clone();
        let engine = Self {
            config,
            pool: self.pool.clone(),
            provider: Arc::clone(&self.provider),
            interrupted: Arc::clone(&self.interrupted),
            validators: RwLock::new(self.validators_snapshot()),
            event_sinks: Arc::clone(&self.event_sinks),
            token_estimator: RwLock::new(self.token_estimator()),
            profiles: Arc::clone(&self.profiles),
        };
        engine.check_task_schema(&task)?;
        let budget = engine.checked_budget(&task)?;
        let models = engine
            .grown_models(&task, run_id, seed, &profiles, round)
            .await?;
        let mut candidates = storage::load_candidates(&self.pool, run_id).await?;
        let mut resume_models = Vec::new();
        for candidate in candidates
            .iter()
            .filter(|candidate| candidate.round == round)
        {
            let slot = match candidate.kind {
                converge_models::CandidateKind::Initial => {
                    resume_models.push(candidate.model_id.clone());
                    "initial"
                }
                converge_models::CandidateKind::Revision => "revision",
                converge_models::CandidateKind::Synthesis => "synthesis",
            };
            let key = format!("{slot}:{}", candidate.model_id);
            if candidate.id != crate::orchestration::candidate_id(run_id, round, &key) {
                return Err(ConvergeError::ReplayUnavailable(format!(
                    "run {run_id} round {round} uses a legacy candidate identity"
                )));
            }
        }
        if resume_models.is_empty() {
            let events = storage::load_events(&self.pool, run_id).await?;
            if let Some(event) = events
                .iter()
                .rev()
                .find(|event| event.round == Some(round) && event.kind == "quorum_reached")
            {
                let payload: serde_json::Value =
                    serde_json::from_str(&event.payload).map_err(|err| {
                        ConvergeError::Storage(format!("invalid quorum event: {err}"))
                    })?;
                resume_models =
                    serde_json::from_value(payload["models"].clone()).map_err(|err| {
                        ConvergeError::Storage(format!("invalid quorum models: {err}"))
                    })?;
            }
        }
        candidates.retain(|candidate| candidate.round < round);
        let recorded = storage::load_review_sessions(&self.pool, run_id).await?;
        let recorded: Vec<_> = recorded
            .into_iter()
            .filter(|session| session.round < round)
            .collect();
        let replies = storage::load_replies(&self.pool, run_id).await?;
        let sessions = reparse(
            &engine.config,
            &rubric,
            run_id,
            &recorded,
            &replies,
            &candidates,
        )?;
        // §5's compact arms read the previous round, so the resumed loop enters with it.
        let previous = (round > FIRST_ROUND).then(|| {
            let before = active_set(&candidates, round - 1);
            round_state(
                &engine.config,
                &task,
                &engine.config.models,
                &before,
                &sessions,
                round - 1,
                &profiles,
            )
        });
        let outcome = engine
            .drive(DriveInput {
                run_id,
                task: &task,
                models,
                profiles,
                candidates,
                sessions,
                previous,
                round,
                seed,
                temperature,
                budget,
                rubric,
                resume_models: Some(resume_models),
            })
            .await;
        engine.record_failure(run_id, outcome).await
    }

    /// §3.3: the portfolio the run had grown to, from its `model_added` events — a resumed run
    /// keeps the reviewer a growth step added.
    async fn grown_models(
        &self,
        task: &Task,
        run_id: Uuid,
        seed: u64,
        profiles: &BTreeMap<String, ModelProfile>,
        round: u8,
    ) -> Result<Vec<ModelConfig>, ConvergeError> {
        let mut models = self.models_for(task, seed, profiles);
        for event in storage::load_events(&self.pool, run_id).await? {
            if event.kind != "model_added" || event.round.is_some_and(|added| added >= round) {
                continue;
            }
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.payload) else {
                continue;
            };
            let Some(id) = payload.get("model_id").and_then(|id| id.as_str()) else {
                continue;
            };
            let Some(model) = self.config.enabled_models().find(|model| model.id == id) else {
                continue;
            };
            if !models.iter().any(|used| used.id == model.id) {
                models.push(model.clone());
            }
        }
        Ok(models)
    }

    /// §11.2: one `run_events` row. The payload carries the number the event reports —
    /// latency, tokens, an error, an agreement — so a run's metrics are readable from its log.
    async fn event(
        &self,
        run_id: Uuid,
        round: Option<u8>,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<(), ConvergeError> {
        emit_event(&self.pool, &self.event_sinks, run_id, round, kind, payload).await
    }

    /// §11.2: a terminal event. A log row that cannot be written must not replace the outcome —
    /// the caller gets the run's own error, not a storage failure on top of it.
    async fn terminal_event(
        &self,
        run_id: Uuid,
        round: Option<u8>,
        kind: &str,
        payload: serde_json::Value,
    ) {
        if let Err(error) = self.event(run_id, round, kind, payload).await {
            tracing::warn!(%error, kind, "cannot record the run's terminal event");
        }
    }

    /// §7.2: the run's ledger as the recorded requests leave it. `execute` reads it between
    /// phases to stop at the ceiling; `decide` and `replay` read the same rows, so the
    /// ceiling stays one rule (§11.5).
    async fn ledger(
        &self,
        run_id: Uuid,
        budget: &ExecutionBudget,
    ) -> Result<Ledger, ConvergeError> {
        let estimator = self.token_estimator();
        let spent = storage::spent_with_estimator(&self.pool, run_id, &*estimator).await?;
        Ok(Ledger::new(budget.clone()).with_spent(spent))
    }

    /// §9/§3.6/§12.4: the phase-transition stop — a cancel command, a shutdown or the run's
    /// wall clock ends the loop before the next request. All three are read between the
    /// phases, so a phase already under way is not cut short.
    async fn stop_if_done(
        &self,
        run_id: Uuid,
        round: u8,
        deadline: Instant,
    ) -> Result<(), ConvergeError> {
        if self.interrupted.load(Ordering::Relaxed) {
            self.terminal_event(
                run_id,
                Some(round),
                "run_cancelled",
                serde_json::json!({ "cause": "interrupted" }),
            )
            .await;
            storage::checkpoint(&self.pool).await?;
            return Err(ConvergeError::Cancelled);
        }
        // Before the deadline: `save_round` never moves a cancelled row (§9), so a timeout
        // written after `runs cancel` would leave the row cancelled and still exit 5.
        if self.get_run(run_id).await?.status == RunStatus::Cancelled {
            self.terminal_event(
                run_id,
                Some(round),
                "run_cancelled",
                serde_json::json!({ "cause": "cancelled" }),
            )
            .await;
            return Err(ConvergeError::Cancelled);
        }
        if Instant::now() >= deadline {
            // §12.1: the run timeout is a failed run with its own termination, not a phase
            // decision; the checkpoint keeps the last finished round.
            if !storage::stop_run(&self.pool, run_id, round, TerminationReason::Timeout).await? {
                return Err(ConvergeError::Cancelled);
            }
            self.terminal_event(run_id, Some(round), "timeout", serde_json::json!({}))
                .await;
            storage::checkpoint(&self.pool).await?;
            return Err(ConvergeError::Timeout);
        }
        Ok(())
    }

    /// §11.2: a run that ends on an error leaves one `run_failed` row; the cancel and timeout
    /// paths already wrote their own event.
    async fn record_failure(
        &self,
        run_id: Uuid,
        outcome: Result<ConsensusResult, ConvergeError>,
    ) -> Result<ConsensusResult, ConvergeError> {
        match outcome {
            Err(ConvergeError::BudgetExhausted) => {
                let round = self.get_run(run_id).await?.current_round;
                if !storage::stop_run(
                    &self.pool,
                    run_id,
                    round,
                    TerminationReason::BudgetExhausted,
                )
                .await?
                {
                    return Err(ConvergeError::Cancelled);
                }
                self.terminal_event(
                    run_id,
                    Some(round),
                    "budget_exhausted",
                    serde_json::json!({}),
                )
                .await;
                Err(ConvergeError::BudgetExhausted)
            }
            Err(error) if !matches!(error, ConvergeError::Cancelled | ConvergeError::Timeout) => {
                // §12.1: a run that ends on an error is `failed`; the termination stays empty
                // because no phase decided the outcome. Marking is best-effort: the error that
                // brought us here is the one worth reporting, so a failed write is logged.
                if let Err(mark) = storage::fail_run(&self.pool, run_id).await {
                    tracing::warn!(run_id = %run_id, error = %mark, "could not mark the run failed");
                }
                if self
                    .get_run(run_id)
                    .await
                    .is_ok_and(|run| run.status == RunStatus::Cancelled)
                {
                    return Err(ConvergeError::Cancelled);
                }
                self.terminal_event(
                    run_id,
                    None,
                    "run_failed",
                    serde_json::json!({ "error": error.to_string() }),
                )
                .await;
                Err(error)
            }
            outcome => outcome,
        }
    }

    /// §11.2: the decision's events. The phase events are written where they happen; the
    /// flag-backed ones that decide computes are written here, once.
    async fn decision_events(
        &self,
        run_id: Uuid,
        round: u8,
        result: &ConsensusResult,
    ) -> Result<(), ConvergeError> {
        let flags = &result.flags;
        if result.final_source == FinalSource::Synthesis {
            self.event(
                run_id,
                Some(round),
                "synthesis_accepted",
                serde_json::json!({
                    "consensus_score": result.consensus_score,
                    "quality_score": result.quality_score,
                }),
            )
            .await?;
        } else {
            if flags.contains(&Flag::SynthesisRejected)
                || flags.contains(&Flag::InsufficientSynthesisPairs)
            {
                self.event(
                    run_id,
                    Some(round),
                    "synthesis_rejected",
                    serde_json::json!({}),
                )
                .await?;
            }
            self.event(
                run_id,
                Some(round),
                "fallback_selected",
                serde_json::json!({
                    "final_source": result.final_source,
                    "quality_score": result.quality_score,
                }),
            )
            .await?;
        }
        if flags.contains(&Flag::QualityGateFailed) {
            self.event(
                run_id,
                Some(round),
                "quality_gate_failed",
                serde_json::json!({
                    "quality_score": result.quality_score,
                    "minimum_quality_score": self.config.consensus.minimum_quality_score,
                }),
            )
            .await?;
        }
        if flags.contains(&Flag::ContextOverflow)
            && !storage::has_event(&self.pool, run_id, "context_overflow").await?
        {
            self.event(
                run_id,
                Some(round),
                "context_overflow",
                serde_json::json!({}),
            )
            .await?;
        }
        if flags.contains(&Flag::InsufficientReviewers) {
            self.event(
                run_id,
                Some(round),
                "insufficient_reviewers",
                serde_json::json!({}),
            )
            .await?;
        }
        match result.termination {
            TerminationReason::Converged => {
                self.event(run_id, Some(round), "converged", serde_json::json!({}))
                    .await?;
            }
            TerminationReason::BudgetExhausted => {
                let estimator = self.token_estimator();
                let spent = storage::spent_with_estimator(&self.pool, run_id, &*estimator).await?;
                self.event(
                    run_id,
                    Some(round),
                    "budget_exhausted",
                    serde_json::json!({
                        "requests": spent.requests,
                        "tokens": spent.tokens,
                    }),
                )
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// §3.2: full 6-term utility for `id` on `task_type` (neutral `L = C = 0.5`).
    pub(super) fn selection_utility(
        profiles: &BTreeMap<String, ModelProfile>,
        id: &str,
        task_type: TaskType,
    ) -> f64 {
        let profile = profiles
            .get(id)
            .cloned()
            .unwrap_or_else(|| ModelProfile::cold_start(id));
        utility::utility(&profile, task_type, utility::NEUTRAL, utility::NEUTRAL)
    }

    /// §3.1: seeded generation utility when calibrated, cold prior `1.0` otherwise.
    pub(super) fn model_utility(profiles: &BTreeMap<String, ModelProfile>, id: &str) -> f64 {
        profiles
            .get(id)
            .filter(|profile| profile.observations.generation > 0)
            .map_or(1.0, |profile| profile.generation_quality)
    }

    /// §3.1: seeded review utility when calibrated, cold prior `1.0` otherwise.
    pub(super) fn reviewer_utility(profiles: &BTreeMap<String, ModelProfile>, id: &str) -> f64 {
        profiles
            .get(id)
            .filter(|profile| profile.observations.review > 0)
            .map_or(1.0, |profile| profile.review_quality)
    }

    /// §3.7/C1: `all_models` uses every enabled model; `single_best` picks the top model by
    /// `selection_utility` (ties by config order); `adaptive` sorts by `selection_utility` when
    /// `enabled.len() <= initial_models`, or selects `initial_models` distinct models without
    /// replacement via ε-greedy `utility::choose` (`StdRng::seed_from_u64(seed)`) when larger.
    fn models_for(
        &self,
        task: &Task,
        seed: u64,
        profiles: &BTreeMap<String, ModelProfile>,
    ) -> Vec<ModelConfig> {
        let enabled: Vec<ModelConfig> = self.config.enabled_models().cloned().collect();
        let sort_by_utility = |models: Vec<ModelConfig>| -> Vec<ModelConfig> {
            let mut indexed: Vec<(usize, ModelConfig)> = models.into_iter().enumerate().collect();
            indexed.sort_by(|(idx_a, a), (idx_b, b)| {
                Self::selection_utility(profiles, &b.id, task.task_type)
                    .total_cmp(&Self::selection_utility(profiles, &a.id, task.task_type))
                    .then_with(|| idx_a.cmp(idx_b))
            });
            indexed.into_iter().map(|(_, model)| model).collect()
        };
        match task.strategy {
            Strategy::AllModels => enabled,
            Strategy::SingleBest => sort_by_utility(enabled).into_iter().take(1).collect(),
            Strategy::Adaptive => {
                let target = self.config.orchestration.initial_models;
                let has_calibrated = enabled.iter().any(|model| {
                    profiles.get(&model.id).is_some_and(|profile| {
                        profile.observations.generation > 0
                            || !profile.task_specialties.is_empty()
                            || profile.weak_signal_bonus > 0.0
                    })
                });
                if !has_calibrated {
                    return enabled.into_iter().take(target).collect();
                }
                if enabled.len() <= target {
                    return sort_by_utility(enabled);
                }
                let mut pool = enabled;
                let mut picked = Vec::with_capacity(target);
                let mut rng = StdRng::seed_from_u64(seed);
                let epsilon = self.config.orchestration.exploration_epsilon;
                while picked.len() < target && !pool.is_empty() {
                    let scored: Vec<(&str, f64)> = pool
                        .iter()
                        .map(|model| {
                            (
                                model.id.as_str(),
                                Self::selection_utility(profiles, &model.id, task.task_type),
                            )
                        })
                        .collect();
                    let Some(chosen_id) =
                        utility::choose(&scored, epsilon, &mut rng).map(str::to_string)
                    else {
                        break;
                    };
                    if let Some(pos) = pool.iter().position(|model| model.id == chosen_id) {
                        picked.push(pool.remove(pos));
                    } else {
                        break;
                    }
                }
                picked
            }
        }
    }
}

fn merge_budget_overrides(
    base: Option<BudgetOverrides>,
    over: Option<BudgetOverrides>,
) -> Option<BudgetOverrides> {
    match (base, over) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(o)) => Some(o),
        (Some(b), Some(o)) => Some(BudgetOverrides {
            max_rounds: o.max_rounds.or(b.max_rounds),
            max_models: o.max_models.or(b.max_models),
            max_parallel_requests: o.max_parallel_requests.or(b.max_parallel_requests),
            max_requests: o.max_requests.or(b.max_requests),
            max_total_tokens: o.max_total_tokens.or(b.max_total_tokens),
            max_output_tokens: o.max_output_tokens.or(b.max_output_tokens),
            run_timeout_seconds: o.run_timeout_seconds.or(b.run_timeout_seconds),
            request_timeout_seconds: o.request_timeout_seconds.or(b.request_timeout_seconds),
            connect_timeout_seconds: o.connect_timeout_seconds.or(b.connect_timeout_seconds),
        }),
    }
}
