//! The production dataset path (§15.1.9): a general JSONL dataset, one record per
//! task and the §14.2 report.
//!
//! This is **not** the Phase 0 gate: `bench/phase0` measures the gate (§15.1) and
//! keeps its own artifacts. Here the engine runs every task once and writes the two
//! files the metrics are read from — `runs.jsonl` (one [`DatasetRecord`] per task)
//! and `report.md` ([`report`]). The metrics are computed from the consensus
//! results, so they cannot be produced without the review and consensus layers
//! (§14.2). Golden-task seeding reads the Phase 0 arm-A artifacts instead
//! ([`crate::seeding`]) — the two paths stay separate.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use converge_models::consensus::{ConsensusResult, Flag};
use converge_models::run::TerminationReason;
use converge_models::task::{ConsensusMode, Strategy, Task, TaskType};
use converge_models::{BudgetOverrides, ConvergeError};

use crate::api::{Converge, ExecuteOptions, parse_task_type};

/// One line of the dataset: the task plus the golden answer when there is one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DatasetTask {
    pub task_id: String,
    pub prompt: String,
    /// A §9 task type name; absent means `general`.
    pub task_type: Option<String>,
    /// The golden answer, used for `Consensus Accuracy` (§14.2).
    pub expected_output: Option<String>,
}

impl DatasetTask {
    fn to_task(&self) -> Result<Task, ConvergeError> {
        let mut task = Task::new(self.prompt.clone());
        task.task_type = match &self.task_type {
            Some(name) => parse_task_type(name)?,
            None => TaskType::General,
        };
        task.expected_output = self.expected_output.clone();
        Ok(task)
    }
}

/// Reads the dataset: one JSON task per line, blank lines skipped. A repeated
/// `task_id`, an empty prompt or an empty file is a config error (§10), because the
/// report is keyed by task and would otherwise count the same task twice.
pub fn load(path: impl AsRef<Path>) -> Result<Vec<DatasetTask>, ConvergeError> {
    let path = path.as_ref();
    let text = fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("dataset `{}`: {err}", path.display())))?;
    let mut tasks = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let task: DatasetTask = serde_json::from_str(line).map_err(|err| {
            ConvergeError::Config(format!(
                "dataset `{}` line {}: {err}",
                path.display(),
                index + 1
            ))
        })?;
        if task.task_id.trim().is_empty() {
            return Err(ConvergeError::Config(format!(
                "dataset `{}` line {}: empty task_id",
                path.display(),
                index + 1
            )));
        }
        if task.prompt.trim().is_empty() {
            return Err(ConvergeError::Config(format!(
                "dataset `{}` line {}: empty prompt",
                path.display(),
                index + 1
            )));
        }
        let _ = task.to_task()?;
        if !seen.insert(task.task_id.clone()) {
            return Err(ConvergeError::Config(format!(
                "dataset `{}` line {}: repeated task id `{}`",
                path.display(),
                index + 1,
                task.task_id
            )));
        }
        tasks.push(task);
    }
    if tasks.is_empty() {
        return Err(ConvergeError::Config(format!(
            "dataset `{}`: no tasks",
            path.display()
        )));
    }
    Ok(tasks)
}

/// One task's outcome, the row `runs.jsonl` stores and the report reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetRecord {
    pub task_id: String,
    pub run_id: Uuid,
    pub answer: String,
    pub termination: TerminationReason,
    pub quality_score: f64,
    pub consensus_score: f64,
    pub rater_agreement: f64,
    pub rounds: u8,
    pub flags: Vec<Flag>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub latency_ms: u64,
    pub expected_output: Option<String>,
    /// `Some` only when the dataset carries a golden answer: the answer matched it.
    pub expected_match: Option<bool>,
    /// Confidence signal in `[0, 1]` used for Expected Calibration Error (C5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_signal: Option<f64>,
    /// Error message when execution failed mid-batch under resilient mode (C4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Execution options for [`Converge::run_dataset_resilient`] (C4).
#[derive(Debug, Clone, Default)]
pub struct DatasetRunOptions {
    pub limit: Option<usize>,
    pub strategy: Option<Strategy>,
    pub consensus: Option<ConsensusMode>,
    pub resume: bool,
}

/// The three §14.3 strategy arms compared under equal budgets (`P2-10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonArm {
    SingleBest,
    MajorityVote,
    AdaptiveHybrid,
}

impl ComparisonArm {
    const ALL: [Self; 3] = [Self::SingleBest, Self::MajorityVote, Self::AdaptiveHybrid];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::SingleBest => "single_best",
            Self::MajorityVote => "majority_vote",
            Self::AdaptiveHybrid => "adaptive_hybrid",
        }
    }

    fn route(self) -> (Strategy, ConsensusMode) {
        match self {
            Self::SingleBest => (Strategy::SingleBest, ConsensusMode::VerifyOnly),
            Self::MajorityVote => (Strategy::AllModels, ConsensusMode::VerifyOnly),
            Self::AdaptiveHybrid => (Strategy::Adaptive, ConsensusMode::Hybrid),
        }
    }
}

/// One line of a per-arm comparison artifact (`<arm>-runs.jsonl`), pairing the
/// arm and repeat seed index with its full [`DatasetRecord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonRecord {
    pub arm: ComparisonArm,
    pub run_idx: u32,
    #[serde(flatten)]
    pub record: DatasetRecord,
}

/// Options for [`Converge::compare_strategies`] (`P2-10`, DESIGN §14.3).
#[derive(Debug, Clone)]
pub struct ComparisonOptions {
    pub limit: Option<usize>,
    pub runs: u32,
    pub budget: Option<BudgetOverrides>,
    pub resume: bool,
}

impl Default for ComparisonOptions {
    fn default() -> Self {
        Self {
            limit: None,
            runs: 3,
            budget: None,
            resume: false,
        }
    }
}

/// Aggregated statistics for one arm across `runs` repeats (`P2-10`, §14.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmComparisonSummary {
    pub arm: ComparisonArm,
    pub runs: u32,
    pub task_success_rate_mean: f64,
    pub task_success_rate_std: f64,
    pub accuracy_mean: Option<f64>,
    pub accuracy_std: Option<f64>,
    pub mean_tokens: f64,
    pub mean_latency_ms: f64,
    pub improvement_rate_vs_single_pp: f64,
}

/// Output artifact for [`Converge::compare_strategies`] (`comparison.json` / `comparison.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub tasks: usize,
    pub runs: u32,
    /// §14.3 recommends N >= 30 tasks; smaller datasets are marked exploratory.
    pub exploratory: bool,
    pub arms: Vec<ArmComparisonSummary>,
}

impl DatasetRecord {
    /// §14.2 `Task Success Rate`: the run settled or reached the round cap. A run
    /// that timed out, ran out of budget, failed or was cancelled is not a success.
    #[must_use]
    pub fn success(&self) -> bool {
        self.error.is_none()
            && matches!(
                self.termination,
                TerminationReason::Converged | TerminationReason::MaxRoundsReached
            )
    }

    fn from_result(
        task: &DatasetTask,
        result: &ConsensusResult,
        input_tokens: u64,
        output_tokens: u64,
        latency_ms: u64,
    ) -> Self {
        let expected_match = task
            .expected_output
            .as_ref()
            .map(|expected| result.answer.trim() == expected.trim());
        Self {
            task_id: task.task_id.clone(),
            run_id: result.run_id,
            answer: result.answer.clone(),
            termination: result.termination,
            quality_score: result.quality_score,
            consensus_score: result.consensus_score,
            rater_agreement: result.rater_agreement,
            rounds: result.rounds,
            flags: result.flags.clone(),
            input_tokens,
            output_tokens,
            latency_ms,
            expected_output: task.expected_output.clone(),
            expected_match,
            confidence_signal: Some(result.confidence_signal),
            error: None,
        }
    }

    fn from_error(task: &DatasetTask, err: &ConvergeError, latency_ms: u64) -> Self {
        let termination = if matches!(err, ConvergeError::Timeout) {
            TerminationReason::Timeout
        } else {
            TerminationReason::InsufficientCandidates
        };
        Self {
            task_id: task.task_id.clone(),
            run_id: Uuid::nil(),
            answer: String::new(),
            termination,
            quality_score: 0.0,
            consensus_score: 0.0,
            rater_agreement: 0.0,
            rounds: 0,
            flags: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms,
            expected_output: task.expected_output.clone(),
            expected_match: task.expected_output.as_ref().map(|_| false),
            confidence_signal: None,
            error: Some(err.to_string()),
        }
    }
}

impl Converge {
    /// Runs every dataset task through the portfolio (at most `limit`) and returns one
    /// record per task. A run's own termination is recorded, not raised: the batch only
    /// stops on an error that leaves no result behind (a config or provider failure).
    pub async fn run_dataset(
        &self,
        tasks: &[DatasetTask],
        limit: Option<usize>,
    ) -> Result<Vec<DatasetRecord>, ConvergeError> {
        self.run_dataset_with(tasks, limit, None, None).await
    }

    /// Variant of [`Converge::run_dataset`] that applies optional `strategy` and `consensus`
    /// overrides (defaulting to [`Converge::default_strategy`] and
    /// [`Converge::default_consensus_for`] per task when `None`).
    pub async fn run_dataset_with(
        &self,
        tasks: &[DatasetTask],
        limit: Option<usize>,
        strategy: Option<Strategy>,
        consensus: Option<ConsensusMode>,
    ) -> Result<Vec<DatasetRecord>, ConvergeError> {
        let mut records = Vec::new();
        for dataset_task in tasks.iter().take(limit.unwrap_or(tasks.len())) {
            let mut task = dataset_task.to_task()?;
            task.strategy = strategy.unwrap_or_else(|| self.default_strategy_for(task.task_type));
            task.consensus_mode =
                consensus.unwrap_or_else(|| self.default_consensus_for(task.task_type));
            let started = Instant::now();
            let result = self.execute(task).await?;
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (input_tokens, output_tokens) = self.run_tokens(result.run_id).await?;
            records.push(DatasetRecord::from_result(
                dataset_task,
                &result,
                input_tokens,
                output_tokens,
                latency_ms,
            ));
        }
        Ok(records)
    }

    /// Resilient dataset execution with incremental `runs.jsonl` flush, per-task error
    /// isolation, and `--resume` skipping of previously completed tasks (C4).
    pub async fn run_dataset_resilient(
        &self,
        tasks: &[DatasetTask],
        dir: impl AsRef<Path>,
        options: DatasetRunOptions,
    ) -> Result<Vec<DatasetRecord>, ConvergeError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
        let runs_path = dir.join("runs.jsonl");

        let mut ordered_keys: Vec<String> = Vec::new();
        let mut existing: HashMap<String, DatasetRecord> = HashMap::new();
        let mut completed: BTreeSet<String> = BTreeSet::new();
        if options.resume && runs_path.exists() {
            for record in load_records(&runs_path)? {
                if !existing.contains_key(&record.task_id) {
                    ordered_keys.push(record.task_id.clone());
                }
                if record.error.is_none() {
                    completed.insert(record.task_id.clone());
                } else {
                    completed.remove(&record.task_id);
                }
                existing.insert(record.task_id.clone(), record);
            }
        } else {
            fs::write(&runs_path, "").map_err(|err| {
                ConvergeError::Config(format!("output `{}`: {err}", dir.display()))
            })?;
        }

        let selected: Vec<&DatasetTask> = tasks
            .iter()
            .take(options.limit.unwrap_or(tasks.len()))
            .collect();
        for dataset_task in &selected {
            if completed.contains(&dataset_task.task_id) {
                continue;
            }
            let mut task = dataset_task.to_task()?;
            task.strategy = options
                .strategy
                .unwrap_or_else(|| self.default_strategy_for(task.task_type));
            task.consensus_mode = options
                .consensus
                .unwrap_or_else(|| self.default_consensus_for(task.task_type));
            let started = Instant::now();
            let record = match self.execute(task).await {
                Ok(result) => {
                    let latency_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let (input_tokens, output_tokens) = self.run_tokens(result.run_id).await?;
                    DatasetRecord::from_result(
                        dataset_task,
                        &result,
                        input_tokens,
                        output_tokens,
                        latency_ms,
                    )
                }
                Err(ConvergeError::Cancelled) => {
                    let partial: Vec<DatasetRecord> = ordered_keys
                        .iter()
                        .filter_map(|id| existing.get(id).cloned())
                        .collect();
                    fs::write(dir.join("report.md"), report(&partial)).map_err(|err| {
                        ConvergeError::Config(format!("output `{}`: {err}", dir.display()))
                    })?;
                    return Err(ConvergeError::Cancelled);
                }
                Err(err) => {
                    let latency_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    DatasetRecord::from_error(dataset_task, &err, latency_ms)
                }
            };
            append_record(&runs_path, &record)?;
            if !existing.contains_key(&dataset_task.task_id) {
                ordered_keys.push(dataset_task.task_id.clone());
            }
            existing.insert(dataset_task.task_id.clone(), record);
        }

        let all_records: Vec<DatasetRecord> = ordered_keys
            .iter()
            .filter_map(|id| existing.get(id).cloned())
            .collect();
        write(dir, &all_records)?;

        let final_records: Vec<DatasetRecord> = selected
            .iter()
            .filter_map(|t| existing.get(&t.task_id).cloned())
            .collect();
        Ok(final_records)
    }

    /// §14.3 (`P2-10`): compares `single_best`, `majority_vote`, and `adaptive_hybrid` under
    /// identical budget constraints across `options.runs` repeated seeds, writing
    /// `comparison.json` and `comparison.md` into `dir`.
    pub async fn compare_strategies(
        &self,
        tasks: &[DatasetTask],
        dir: impl AsRef<Path>,
        options: ComparisonOptions,
    ) -> Result<ComparisonReport, ConvergeError> {
        if options.runs == 0 {
            return Err(ConvergeError::Config(
                "strategy comparison requires runs >= 1".to_string(),
            ));
        }
        let selected: Vec<&DatasetTask> = tasks
            .iter()
            .take(options.limit.unwrap_or(tasks.len()))
            .collect();
        if selected.is_empty() {
            return Err(ConvergeError::Config(
                "strategy comparison dataset has no selected tasks".to_string(),
            ));
        }

        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;

        let base_seed = self.default_seed();
        let mut summaries = Vec::with_capacity(ComparisonArm::ALL.len());

        for arm in ComparisonArm::ALL {
            let (strategy, consensus) = arm.route();
            let arm_path = dir.join(format!("{}-runs.jsonl", arm.label()));
            let mut cached: HashMap<(u32, String), DatasetRecord> = HashMap::new();
            if options.resume && arm_path.exists() {
                let mut ordered_cached: Vec<(u32, String)> = Vec::new();
                for entry in load_jsonl::<ComparisonRecord>(&arm_path)? {
                    let key = (entry.run_idx, entry.record.task_id.clone());
                    if entry.record.error.is_none() {
                        if !cached.contains_key(&key) {
                            ordered_cached.push(key.clone());
                        }
                        cached.insert(key, entry.record);
                    }
                }
                let mut rewritten = String::new();
                for key in ordered_cached {
                    if let Some(record) = cached.get(&key) {
                        let entry = ComparisonRecord {
                            arm,
                            run_idx: key.0,
                            record: record.clone(),
                        };
                        let line = serde_json::to_string(&entry).map_err(|err| {
                            ConvergeError::Config(format!("record `{}`: {err}", key.1))
                        })?;
                        rewritten.push_str(&line);
                        rewritten.push('\n');
                    }
                }
                fs::write(&arm_path, rewritten).map_err(|err| {
                    ConvergeError::Config(format!("output `{}`: {err}", dir.display()))
                })?;
            } else {
                fs::write(&arm_path, "").map_err(|err| {
                    ConvergeError::Config(format!("output `{}`: {err}", dir.display()))
                })?;
            }

            let mut success_rates = Vec::with_capacity(options.runs as usize);
            let mut accuracies = Vec::new();
            let mut token_means = Vec::with_capacity(options.runs as usize);
            let mut latency_means = Vec::with_capacity(options.runs as usize);

            for run_idx in 0..options.runs {
                let mut records = Vec::with_capacity(selected.len());
                for dataset_task in &selected {
                    if let Some(existing) = cached.get(&(run_idx, dataset_task.task_id.clone())) {
                        records.push(existing.clone());
                        continue;
                    }
                    let task = dataset_task.to_task()?;
                    let exec_opts = ExecuteOptions {
                        strategy: Some(strategy),
                        consensus_mode: Some(consensus),
                        budget: options.budget.clone(),
                        seed: Some(base_seed.wrapping_add(u64::from(run_idx))),
                        temperature: None,
                    };
                    let started = Instant::now();
                    let record = match self.execute_with_options(task.clone(), exec_opts).await {
                        Ok(mut result) => {
                            let latency_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            if arm == ComparisonArm::MajorityVote {
                                let candidates: Vec<_> = self
                                    .run_candidates(result.run_id)
                                    .await?
                                    .into_iter()
                                    .filter(|candidate| candidate.round == result.rounds)
                                    .collect();
                                let families = self.model_families();
                                let validators = self.enabled_validators();
                                if let Some((winner, _, _)) =
                                    converge_consensus::agreement::majority_winner(
                                        &candidates,
                                        task.task_type,
                                        validators,
                                        &families,
                                    )
                                {
                                    result.answer = winner.content.clone();
                                }
                            }
                            let (input_tokens, output_tokens) =
                                self.run_tokens(result.run_id).await?;
                            DatasetRecord::from_result(
                                dataset_task,
                                &result,
                                input_tokens,
                                output_tokens,
                                latency_ms,
                            )
                        }
                        Err(ConvergeError::Cancelled) => return Err(ConvergeError::Cancelled),
                        Err(err) => {
                            let latency_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            DatasetRecord::from_error(dataset_task, &err, latency_ms)
                        }
                    };
                    let entry = ComparisonRecord {
                        arm,
                        run_idx,
                        record: record.clone(),
                    };
                    append_jsonl(&arm_path, &entry, &dataset_task.task_id)?;
                    if record.error.is_none() {
                        cached.insert((run_idx, dataset_task.task_id.clone()), record.clone());
                    }
                    records.push(record);
                }

                let successful = records.iter().filter(|r| r.success()).count();
                success_rates.push(ratio(successful, records.len()));

                let scored: Vec<&DatasetRecord> = records
                    .iter()
                    .filter(|r| r.expected_match.is_some())
                    .collect();
                if !scored.is_empty() {
                    let matched = scored
                        .iter()
                        .filter(|r| r.expected_match == Some(true))
                        .count();
                    accuracies.push(ratio(matched, scored.len()));
                }

                token_means.push(mean(
                    records
                        .iter()
                        .map(|r| (r.input_tokens + r.output_tokens) as f64),
                ));
                latency_means.push(mean(records.iter().map(|r| r.latency_ms as f64)));
            }

            let (accuracy_mean, accuracy_std) = if accuracies.is_empty() {
                (None, None)
            } else {
                (
                    Some(mean(accuracies.iter().copied())),
                    Some(dispersion(accuracies.iter().copied())),
                )
            };
            summaries.push(ArmComparisonSummary {
                arm,
                runs: options.runs,
                task_success_rate_mean: mean(success_rates.iter().copied()),
                task_success_rate_std: dispersion(success_rates.iter().copied()),
                accuracy_mean,
                accuracy_std,
                mean_tokens: mean(token_means.iter().copied()),
                mean_latency_ms: mean(latency_means.iter().copied()),
                improvement_rate_vs_single_pp: 0.0,
            });
        }

        let single_primary = summaries
            .first()
            .map_or(0.0, |s| s.accuracy_mean.unwrap_or(s.task_success_rate_mean));
        for summary in &mut summaries {
            let primary = summary
                .accuracy_mean
                .unwrap_or(summary.task_success_rate_mean);
            summary.improvement_rate_vs_single_pp = (primary - single_primary) * 100.0;
        }

        let report = ComparisonReport {
            tasks: selected.len(),
            runs: options.runs,
            exploratory: selected.len() < 30,
            arms: summaries,
        };
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| ConvergeError::Config(format!("comparison json: {err}")))?;
        fs::write(dir.join("comparison.json"), json)
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
        fs::write(dir.join("comparison.md"), comparison_markdown(&report))
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
        Ok(report)
    }
}

fn comparison_markdown(report: &ComparisonReport) -> String {
    let mut text = String::from("# Equal-budget strategy comparison (§14.3, P2-10)\n\n");
    text.push_str(&format!(
        "- tasks: {}\n- repeats (--runs): {}\n- scope: {}\n\n",
        report.tasks,
        report.runs,
        if report.exploratory {
            "exploratory (N < 30)"
        } else {
            "confirmatory (N >= 30)"
        }
    ));
    text.push_str(
        "| Arm | Task Success Rate (mean ± σ) | Accuracy (mean ± σ) | Improvement (pp) | Mean Tokens | Mean Latency (ms) |\n\
         |---|---|---|---|---|---|\n",
    );
    for arm in &report.arms {
        let acc = match (arm.accuracy_mean, arm.accuracy_std) {
            (Some(m), Some(s)) => format!("{m:.4} ± {s:.4}"),
            _ => "-".to_string(),
        };
        text.push_str(&format!(
            "| {} | {:.4} ± {:.4} | {acc} | {:+.2} pp | {:.1} | {:.1} |\n",
            arm.arm.label(),
            arm.task_success_rate_mean,
            arm.task_success_rate_std,
            arm.improvement_rate_vs_single_pp,
            arm.mean_tokens,
            arm.mean_latency_ms
        ));
    }
    text
}

fn load_records(path: &Path) -> Result<Vec<DatasetRecord>, ConvergeError> {
    load_jsonl(path)
}

fn load_jsonl<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>, ConvergeError> {
    let text = fs::read_to_string(path).map_err(|err| {
        ConvergeError::Config(format!("dataset runs `{}`: {err}", path.display()))
    })?;
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: T = serde_json::from_str(line).map_err(|err| {
            ConvergeError::Config(format!(
                "dataset runs `{}` line {}: {err}",
                path.display(),
                index + 1
            ))
        })?;
        records.push(record);
    }
    Ok(records)
}

fn append_record(path: &Path, record: &DatasetRecord) -> Result<(), ConvergeError> {
    append_jsonl(path, record, &record.task_id)
}

fn append_jsonl<T: Serialize>(path: &Path, record: &T, task_id: &str) -> Result<(), ConvergeError> {
    let line = serde_json::to_string(record)
        .map_err(|err| ConvergeError::Config(format!("record `{task_id}`: {err}")))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", path.display())))?;
    writeln!(file, "{line}")
        .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", path.display())))?;
    Ok(())
}

/// Writes `runs.jsonl` and the report rendered from those same records as
/// `report.md` into `dir` (created when missing).
pub fn write(dir: impl AsRef<Path>, records: &[DatasetRecord]) -> Result<(), ConvergeError> {
    let dir = dir.as_ref();
    fs::create_dir_all(dir)
        .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
    let mut lines = String::new();
    for record in records {
        let line = serde_json::to_string(record)
            .map_err(|err| ConvergeError::Config(format!("record `{}`: {err}", record.task_id)))?;
        lines.push_str(&line);
        lines.push('\n');
    }
    fs::write(dir.join("runs.jsonl"), lines)
        .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
    fs::write(dir.join("report.md"), report(records))
        .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
    Ok(())
}

/// The §14.2 metrics the records support, as Markdown. Metrics that need a second
/// baseline run (improvement rate) or reviewer self-reports are not invented here.
#[must_use]
pub fn report(records: &[DatasetRecord]) -> String {
    let mut text = String::from("# Dataset run report\n\n");
    let total = records.len();
    if total == 0 {
        text.push_str("No runs.\n");
        return text;
    }
    let successful = records.iter().filter(|record| record.success()).count();
    text.push_str(&format!(
        "- runs: {total}\n- task success rate: {:.2} ({successful}/{total})\n",
        ratio(successful, total)
    ));

    let scored: Vec<&DatasetRecord> = records
        .iter()
        .filter(|record| record.expected_match.is_some())
        .collect();
    if scored.is_empty() {
        text.push_str("- consensus accuracy: no tasks with golden answers\n");
    } else {
        let matched = scored
            .iter()
            .filter(|record| record.expected_match == Some(true))
            .count();
        text.push_str(&format!(
            "- consensus accuracy: {:.2} ({matched}/{})\n",
            ratio(matched, scored.len()),
            scored.len()
        ));
    }

    let agreement = mean(records.iter().map(|record| record.rater_agreement));
    let input_tokens: u64 = records.iter().map(|record| record.input_tokens).sum();
    let output_tokens: u64 = records.iter().map(|record| record.output_tokens).sum();
    let mut latencies: Vec<u64> = records.iter().map(|record| record.latency_ms).collect();
    let rejection = records
        .iter()
        .filter(|record| record.flags.contains(&Flag::SynthesisRejected))
        .count();
    let gate = records
        .iter()
        .filter(|record| record.termination == TerminationReason::QualityGateFailed)
        .count();
    text.push_str(&format!(
        "- mean rater agreement: {agreement:.2}\n\
         - token consumption: input {input_tokens}, output {output_tokens}\n\
         - latency p50/p95: {} ms / {} ms\n\
         - synthesis rejection rate: {:.2} ({rejection}/{total})\n\
         - quality gate drop rate: {:.2} ({gate}/{total})\n",
        percentile(&mut latencies, 0.50),
        percentile(&mut latencies, 0.95),
        ratio(rejection, total),
        ratio(gate, total),
    ));

    let quality_sd = dispersion(records.iter().map(|record| record.quality_score));
    let consensus_sd = dispersion(records.iter().map(|record| record.consensus_score));
    text.push_str(&format!(
        "- score dispersion: quality σ = {quality_sd:.3}, consensus σ = {consensus_sd:.3}\n"
    ));

    let error_count = records
        .iter()
        .filter(|record| record.error.is_some())
        .count();
    if error_count > 0 {
        text.push_str(&format!("- failed runs: {error_count}\n"));
    }
    let ece_samples: Vec<(f64, bool)> = records
        .iter()
        .filter_map(
            |record| match (record.confidence_signal, record.expected_match) {
                (Some(signal), Some(matched)) => Some((signal, matched)),
                _ => None,
            },
        )
        .collect();
    if let Some(ece_value) = ece(&ece_samples, 10) {
        text.push_str(&format!("- calibration error (ECE): {ece_value:.4}\n"));
    }

    let mut terminations: BTreeMap<&str, usize> = BTreeMap::new();
    for record in records {
        *terminations.entry(name(record.termination)).or_default() += 1;
    }
    text.push_str("\n## Termination distribution\n\n| Termination | Count |\n|---|---|\n");
    for (termination, count) in terminations {
        text.push_str(&format!("| {termination} | {count} |\n"));
    }
    text
}

/// Equal-width binned Expected Calibration Error (`ECE`) over `bins` buckets in `[0, 1]` (C5).
#[must_use]
pub fn ece(samples: &[(f64, bool)], bins: usize) -> Option<f64> {
    if samples.is_empty() || bins == 0 {
        return None;
    }
    let mut counts = vec![0usize; bins];
    let mut sum_conf = vec![0.0_f64; bins];
    let mut sum_acc = vec![0.0_f64; bins];
    for &(confidence, correct) in samples {
        let p = confidence.clamp(0.0, 1.0);
        let idx = ((p * bins as f64).floor() as usize).min(bins - 1);
        counts[idx] += 1;
        sum_conf[idx] += p;
        if correct {
            sum_acc[idx] += 1.0;
        }
    }
    let total = samples.len() as f64;
    let total_error: f64 = counts
        .iter()
        .enumerate()
        .filter(|(_, count)| **count > 0)
        .map(|(idx, _)| (sum_acc[idx] - sum_conf[idx]).abs() / total)
        .sum();
    Some(total_error)
}

fn ratio(part: usize, total: usize) -> f64 {
    part as f64 / total as f64
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let values: Vec<f64> = values.collect();
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Population standard deviation — the §14.2 `Score Dispersion` over the batch.
fn dispersion(values: impl Iterator<Item = f64>) -> f64 {
    let values: Vec<f64> = values.collect();
    if values.is_empty() {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / values.len() as f64;
    variance.sqrt()
}

fn percentile(values: &mut [u64], p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let last = values.len() - 1;
    values[(p * last as f64).round() as usize]
}

fn name(termination: TerminationReason) -> &'static str {
    match termination {
        TerminationReason::Converged => "converged",
        TerminationReason::MaxRoundsReached => "max_rounds_reached",
        TerminationReason::BudgetExhausted => "budget_exhausted",
        TerminationReason::Timeout => "timeout",
        TerminationReason::InsufficientCandidates => "insufficient_candidates",
        TerminationReason::QualityGateFailed => "quality_gate_failed",
        TerminationReason::CriticalDisagreement => "critical_disagreement",
        TerminationReason::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(task: &str, termination: TerminationReason) -> DatasetRecord {
        DatasetRecord {
            task_id: task.to_string(),
            run_id: Uuid::new_v4(),
            answer: "42".to_string(),
            termination,
            quality_score: 7.0,
            consensus_score: 6.0,
            rater_agreement: 0.5,
            rounds: 2,
            flags: Vec::new(),
            input_tokens: 10,
            output_tokens: 5,
            latency_ms: 100,
            expected_output: Some("42".to_string()),
            expected_match: Some(true),
            confidence_signal: None,
            error: None,
        }
    }

    #[test]
    fn a_dataset_is_read_one_task_per_line_and_rejects_a_repeated_id() {
        let path = std::env::temp_dir().join(format!(
            "converge-dataset-{}-{}.jsonl",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::write(
            &path,
            "{\"task_id\":\"a\",\"prompt\":\"one\"}\n\n\
             {\"task_id\":\"b\",\"prompt\":\"two\",\"task_type\":\"code\",\"expected_output\":\"42\"}\n",
        )
        .unwrap();
        let tasks = load(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].task_type, None);
        assert_eq!(tasks[1].task_type.as_deref(), Some("code"));

        let duplicate = std::env::temp_dir().join(format!(
            "converge-dataset-dup-{}-{}.jsonl",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::write(
            &duplicate,
            "{\"task_id\":\"a\",\"prompt\":\"one\"}\n{\"task_id\":\"a\",\"prompt\":\"two\"}\n",
        )
        .unwrap();
        assert!(load(&duplicate).is_err());
        fs::remove_file(&duplicate).unwrap();
    }

    #[test]
    fn the_report_reads_the_metrics_off_the_records() {
        let mut failed = record("b", TerminationReason::QualityGateFailed);
        failed.quality_score = 3.0;
        failed.flags = vec![Flag::SynthesisRejected];
        failed.expected_match = Some(false);
        let text = report(&[record("a", TerminationReason::Converged), failed]);
        assert!(text.contains("- runs: 2"), "{text}");
        assert!(text.contains("task success rate: 0.50 (1/2)"), "{text}");
        assert!(text.contains("consensus accuracy: 0.50 (1/2)"), "{text}");
        assert!(text.contains("input 20, output 10"), "{text}");
        assert!(
            text.contains("synthesis rejection rate: 0.50 (1/2)"),
            "{text}"
        );
        assert!(
            text.contains("quality gate drop rate: 0.50 (1/2)"),
            "{text}"
        );
        assert!(text.contains("| quality_gate_failed | 1 |"), "{text}");
    }

    #[test]
    fn writing_the_batch_leaves_one_record_per_task() {
        let dir = std::env::temp_dir().join(format!(
            "converge-dataset-out-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let records = vec![
            record("a", TerminationReason::Converged),
            record("b", TerminationReason::MaxRoundsReached),
        ];
        write(&dir, &records).unwrap();
        let lines = fs::read_to_string(dir.join("runs.jsonl")).unwrap();
        assert_eq!(lines.lines().count(), 2);
        assert_eq!(
            fs::read_to_string(dir.join("report.md")).unwrap(),
            report(&records)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn c5_ece_metric_appears_in_dataset_report() {
        let mut r1 = record("a", TerminationReason::Converged);
        r1.confidence_signal = Some(0.85);
        r1.expected_match = Some(true);
        let mut r2 = record("b", TerminationReason::Converged);
        r2.confidence_signal = Some(0.85);
        r2.expected_match = Some(false);
        // Both fall in bin 8 ([0.8, 0.9)): avg_conf = 0.85, avg_acc = 0.50 -> |0.50 - 0.85| = 0.35.
        let value = ece(&[(0.85, true), (0.85, false)], 10).unwrap();
        assert!((value - 0.35).abs() < 1e-12, "got {value}");

        let text = report(&[r1, r2]);
        assert!(text.contains("calibration error (ECE): 0.3500"), "{text}");
    }
}
