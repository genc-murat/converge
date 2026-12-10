//! `converge` binary: the §9 command tree.
//!
//! `benchmark` is the Phase 0 gate (§15.1) and is wired to the gate crate so CI runs the
//! same binary. `run`, `replay` and `runs cancel` go through the §13 library surface,
//! `runs list`/`runs show` read the §11.1 records directly (history spends no request, so no
//! provider is built), `validate` checks §10 rules, and `runs resume` continues an
//! interrupted run from `runs.current_round`.

mod doctor;
mod init;
mod models;
mod observability;
mod report;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
#[cfg(feature = "benchmark")]
use converge_bench_phase0::cli::BenchmarkArgs;
use converge_core::models::{
    BudgetOverrides, ConsensusResult, ConvergeError, ExitCode as ConvergeExit, Task,
};
use converge_core::{
    Config, Converge, ExecuteOptions, parse_consensus_mode, parse_strategy, parse_task_type,
    storage,
};
use serde::Serialize;
use uuid::Uuid;

/// §9: the config every command reads when neither `--config` nor `CONVERGE_CONFIG` names one.
const CONFIG_PATH: &str = "converge.toml";

/// The config path this invocation resolved (`--config`, `CONVERGE_CONFIG`, or the default),
/// set once in `main` before any command runs.
static CONFIG: OnceLock<PathBuf> = OnceLock::new();

fn config_path() -> &'static Path {
    CONFIG.get_or_init(|| PathBuf::from(CONFIG_PATH))
}

#[derive(Debug, Parser)]
#[command(name = "converge", version, about = "Multi-model consensus runner")]
struct Cli {
    /// Config file to read (default: `converge.toml` in the working directory).
    #[arg(long, global = true, env = "CONVERGE_CONFIG", value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run one task through the portfolio.
    Run(RunArgs),
    /// Recompute a finished run's decisions from its snapshots (§11.5).
    Replay {
        run_id: String,
        /// Write the recomputed result here instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Also print the fields that differ from the recorded result.
        #[arg(long)]
        diff: bool,
    },
    /// Inspect or stop recorded runs (§11.4).
    Runs {
        #[command(subcommand)]
        command: RunsCommand,
    },
    /// Validate a TOML config file against the §10 rules.
    Validate {
        /// Defaults to `--config` (or the standard config path).
        path: Option<PathBuf>,
    },
    /// Generate a starter `converge.toml` portfolio (`local`, `mixed`, or `cloud`).
    Init(init::InitArgs),
    /// Inspect configured portfolio models and optional `/models` endpoint health.
    Models(models::ModelsArgs),
    /// Run pre-flight checks for config, API keys, endpoints, sandbox, and storage.
    Doctor(doctor::DoctorArgs),
    /// Phase 0 decision gate (§15.1): run arms, build matrix.json, evaluate gate.
    #[cfg(feature = "benchmark")]
    Benchmark(Box<BenchmarkArgs>),
    /// Run a general JSONL dataset and write its report (§15.1.9).
    Dataset(DatasetRunArgs),
    /// Seed model profiles from golden-task artifacts (§3.1, PROFILE-SEEDING.md).
    Profile(ProfileSeedArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Json,
    Text,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("input").required(true).args(["task", "file"])))]
struct RunArgs {
    /// Task prompt.
    #[arg(long)]
    task: Option<String>,
    /// TOML task file (§9) instead of `--task`.
    #[arg(long)]
    file: Option<PathBuf>,
    /// JSON Schema file passed as `expected_output` (used by `json-schema` validator).
    #[arg(long, value_name = "PATH")]
    schema: Option<PathBuf>,
    /// Output format written to stdout or `--output`.
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    format: OutputFormat,
    /// Write the result here instead of stdout.
    #[arg(long)]
    output: Option<PathBuf>,
    #[arg(long, value_name = "TYPE")]
    task_type: Option<String>,
    #[arg(long, value_name = "STRATEGY")]
    strategy: Option<String>,
    #[arg(long, value_name = "MODE")]
    consensus: Option<String>,
    #[arg(long)]
    max_rounds: Option<u8>,
    /// Stream round/phase progress events to stderr while executing.
    #[arg(long)]
    progress: bool,
}

#[derive(Debug, Subcommand)]
enum RunsCommand {
    /// Recorded runs, newest first.
    List {
        /// How many rows to print.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// One run's record as JSON (§11.1, §14.2).
    Show { run_id: String },
    /// Recorded lifecycle events for one run (§11.2).
    Events {
        run_id: String,
        /// Filter events by exact `kind` (e.g. `context_overflow`, `retry_attempted`).
        #[arg(long)]
        kind: Option<String>,
        /// Filter events by round number.
        #[arg(long)]
        round: Option<u8>,
        /// Emit matching events as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Continue an interrupted run.
    Resume { run_id: String },
    /// Mark a run cancelled (§11.4).
    Cancel { run_id: String },
}

#[derive(Debug, Args)]
struct DatasetRunArgs {
    /// JSONL dataset: one `{task_id, prompt, task_type?, expected_output?}` per line.
    #[arg(long)]
    dataset: PathBuf,
    /// Output directory for `runs.jsonl` and `report.md`.
    #[arg(long)]
    output: PathBuf,
    /// Run at most this many tasks, in file order.
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long, value_name = "STRATEGY")]
    strategy: Option<String>,
    #[arg(long, value_name = "MODE")]
    consensus: Option<String>,
    /// Resume an interrupted batch from existing `runs.jsonl` in `--output` (C4).
    #[arg(long)]
    resume: bool,
    /// Run equal-budget 3-strategy comparison (`single_best`, `majority_vote`, `adaptive_hybrid`) (§14.3, P2-10).
    #[arg(long, conflicts_with_all = ["strategy", "consensus"])]
    compare: bool,
    /// Number of repeats per strategy arm when `--compare` is enabled.
    #[arg(long, default_value_t = 3)]
    runs: u32,
}

#[derive(Debug, Args)]
struct ProfileSeedArgs {
    /// The gate's `runs.jsonl`: one row per task × seed × arm with candidate scores.
    #[arg(long)]
    runs: PathBuf,
    /// Output directory for `profiles.json`.
    #[arg(long)]
    output: PathBuf,
    /// Arm to seed from (PROFILE-SEEDING.md §4).
    #[arg(long, default_value = converge_core::seeding::BASELINE_ARM)]
    arm: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    observability::init_tracing();

    let cli = Cli::parse();
    if let Some(path) = cli.config {
        let _ = CONFIG.set(path);
    }
    match cli.command {
        #[cfg(feature = "benchmark")]
        Command::Benchmark(args) => ExitCode::from(converge_bench_phase0::execute(*args).await),
        Command::Dataset(args) => match dataset_run(args).await {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Profile(args) => match profile_seed(args) {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Run(args) => match run(args).await {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Replay {
            run_id,
            output,
            diff,
        } => match replay(run_id, output, diff).await {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Runs { command } => match command {
            RunsCommand::Cancel { run_id } => match cancel(run_id).await {
                Ok(code) => code,
                Err(error) => report::fail(&error),
            },
            RunsCommand::List { limit } => match runs_list(limit).await {
                Ok(code) => code,
                Err(error) => report::fail(&error),
            },
            RunsCommand::Show { run_id } => match runs_show(run_id).await {
                Ok(code) => code,
                Err(error) => report::fail(&error),
            },
            RunsCommand::Events {
                run_id,
                kind,
                round,
                json,
            } => match runs_events(run_id, kind, round, json).await {
                Ok(code) => code,
                Err(error) => report::fail(&error),
            },
            RunsCommand::Resume { run_id } => match resume(run_id).await {
                Ok(code) => code,
                Err(error) => report::fail(&error),
            },
        },
        Command::Validate { path } => {
            let path = path.unwrap_or_else(|| config_path().to_path_buf());
            match Config::from_file(&path) {
                Ok(config) => {
                    println!(
                        "ok: {} ({} models, {} enabled)",
                        path.display(),
                        config.models.len(),
                        config.enabled_models().count()
                    );
                    ExitCode::SUCCESS
                }
                Err(error) => report::fail(&error),
            }
        }
        Command::Init(args) => match init::run(config_path(), args) {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Models(args) => match models::run(config_path(), args).await {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
        Command::Doctor(args) => match doctor::run(config_path(), args).await {
            Ok(code) => code,
            Err(error) => report::fail(&error),
        },
    }
}

/// §9 `run`: the task from `--task` or `--file`, the config from the standard path, and the
/// result written to stdout or `--output`. The exit code is the termination's (§9 table),
/// so a quality-gate veto still writes its result and exits 4.
async fn run(args: RunArgs) -> Result<ExitCode, ConvergeError> {
    let schema_json = args.schema.as_deref().map(load_schema_file).transpose()?;
    let task_type_override = args.task_type.as_deref().map(parse_task_type).transpose()?;
    let converge = Arc::new(Converge::from_file(config_path()).await?);
    let mut task = match (&args.task, &args.file) {
        (Some(prompt), _) => {
            let mut task = Task::new(prompt.clone());
            if let Some(tt) = task_type_override {
                task.task_type = tt;
            }
            task.strategy = converge.default_strategy_for(task.task_type);
            task.consensus_mode = converge.default_consensus_for(task.task_type);
            task
        }
        (None, Some(path)) => converge.load_task_file_with_type(path, task_type_override)?,
        (None, None) => {
            return Err(ConvergeError::Config(
                "one of --task or --file is required".to_string(),
            ));
        }
    };
    if let Some(schema) = schema_json {
        if !converge
            .enabled_validators()
            .iter()
            .any(|name| name == "json-schema")
        {
            eprintln!(
                "warning: --schema was provided, but `json-schema` is not enabled in [validators].enabled"
            );
        }
        task.expected_output = Some(schema);
    }
    if let Some(name) = &args.strategy {
        task.strategy = parse_strategy(name)?;
    }
    if let Some(name) = &args.consensus {
        task.consensus_mode = parse_consensus_mode(name)?;
    }
    if let Some(rounds) = args.max_rounds {
        // §7.2: the CLI value wins over the task file, field by field.
        task.budget = Some(BudgetOverrides {
            max_rounds: Some(rounds),
            ..task.budget.take().unwrap_or_default()
        });
    }

    install_shutdown(&converge);
    let result = if args.progress {
        let mut stream = converge.execute_stream(task, ExecuteOptions::default());
        while let Some(event) = stream.next_event().await {
            match event.round {
                Some(round) => eprintln!("[round {round}] {}: {}", event.kind, event.payload),
                None => eprintln!("[run {}] {}: {}", event.run_id, event.kind, event.payload),
            }
        }
        stream.finish().await?
    } else {
        converge.execute(task).await?
    };
    let rendered = match args.format {
        OutputFormat::Json => serde_json::to_string_pretty(&result)
            .map_err(|err| ConvergeError::Storage(format!("cannot write the result: {err}")))?,
        OutputFormat::Text => format_text(&result),
    };
    match &args.output {
        Some(path) => std::fs::write(path, format!("{rendered}\n")).map_err(|err| {
            ConvergeError::Storage(format!("cannot write {}: {err}", path.display()))
        })?,
        None => println!("{rendered}"),
    }
    Ok(ExitCode::from(result.termination.exit_code().as_i32() as u8))
}

fn load_schema_file(path: &Path) -> Result<String, ConvergeError> {
    const SCHEMA_KEYWORDS: &[&str] = &[
        "$schema",
        "type",
        "properties",
        "required",
        "items",
        "additionalProperties",
        "enum",
        "const",
        "anyOf",
        "oneOf",
        "allOf",
        "$defs",
        "definitions",
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "pattern",
        "minItems",
        "maxItems",
        "uniqueItems",
    ];
    let raw = std::fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("schema `{}`: {err}", path.display())))?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
        ConvergeError::Config(format!(
            "schema `{}` is not valid JSON: {err}",
            path.display()
        ))
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(ConvergeError::Config(format!(
            "schema `{}` must be a JSON object",
            path.display()
        )));
    };
    if !SCHEMA_KEYWORDS.iter().any(|key| obj.contains_key(*key)) {
        return Err(ConvergeError::Config(format!(
            "schema `{}` does not contain any recognized JSON Schema keyword",
            path.display()
        )));
    }
    Ok(raw)
}

fn format_text(result: &ConsensusResult) -> String {
    let flags = if result.flags.is_empty() {
        "-".to_string()
    } else {
        result.flags.iter().map(name).collect::<Vec<_>>().join(", ")
    };
    format!(
        "{}\n\n---\nrun_id: {}\ntermination: {}\nrounds: {}\nsource: {}\nvalidation: {}\nquality: {:.2}\nconsensus: {:.2}\nagreement: {:.2}\nflags: {}",
        result.answer,
        result.run_id,
        name(&result.termination),
        result.rounds,
        name(&result.final_source),
        name(&result.validation.status),
        result.quality_score,
        result.consensus_score,
        result.rater_agreement,
        flags,
    )
}

/// §15.1.9: the general dataset path — every task once, then `runs.jsonl` and
/// `report.md`. A run's own termination is part of the report, so the batch exits 0
/// unless it could not run at all.
async fn dataset_run(args: DatasetRunArgs) -> Result<ExitCode, ConvergeError> {
    let tasks = converge_core::dataset::load(&args.dataset)?;
    let converge = Arc::new(Converge::from_file(config_path()).await?);
    install_shutdown(&converge);
    if args.compare {
        let options = converge_core::dataset::ComparisonOptions {
            limit: args.limit,
            runs: args.runs,
            budget: None,
            resume: args.resume,
        };
        let report = converge
            .compare_strategies(&tasks, &args.output, options)
            .await?;
        println!(
            "ok: {} tasks x {} runs, {} arms compared, output {}",
            report.tasks,
            report.runs,
            report.arms.len(),
            args.output.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let strategy = args.strategy.as_deref().map(parse_strategy).transpose()?;
    let consensus = args
        .consensus
        .as_deref()
        .map(parse_consensus_mode)
        .transpose()?;
    let options = converge_core::dataset::DatasetRunOptions {
        limit: args.limit,
        strategy,
        consensus,
        resume: args.resume,
    };
    let records = converge
        .run_dataset_resilient(&tasks, &args.output, options)
        .await?;
    let successful = records.iter().filter(|record| record.success()).count();
    println!(
        "ok: {} runs, {} succeeded, output {}",
        records.len(),
        successful,
        args.output.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// §3.1 / PROFILE-SEEDING.md: the artifacts are the only source and seeding spends
/// no request — it needs no provider, so it never builds one.
fn profile_seed(args: ProfileSeedArgs) -> Result<ExitCode, ConvergeError> {
    let seeding = converge_core::seeding::seed_from_runs(&args.runs, &args.arm)?;
    seeding.write(&args.output)?;
    println!(
        "ok: {} models, {} observations, {} duplicates skipped, output {}",
        seeding.profiles.len(),
        seeding.observations,
        seeding.skipped_duplicates,
        args.output.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// §9/§12.1 `runs resume`: the round loop continues from `runs.current_round` over the rows the
/// interrupted run already wrote. A completed run answers from its recorded result, a cancelled
/// one is refused — both without spending a request.
async fn resume(run_id: String) -> Result<ExitCode, ConvergeError> {
    let run_id = parse_run_id(&run_id)?;
    let converge = Arc::new(Converge::from_file(config_path()).await?);
    install_shutdown(&converge);
    let result = converge.resume(run_id).await?;
    let json = serde_json::to_string_pretty(&result)
        .map_err(|err| ConvergeError::Storage(format!("cannot write the result: {err}")))?;
    println!("{json}");
    Ok(ExitCode::from(result.termination.exit_code().as_i32() as u8))
}

/// §12.4: Ctrl-C asks the engine to stop at its next phase transition, so the run keeps a
/// checkpoint `runs resume` can continue from instead of dying mid-round.
fn install_shutdown(converge: &Arc<Converge>) {
    let converge = Arc::clone(converge);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "interrupted: stopping after the current phase (resume with `converge runs resume`)"
            );
            converge.shutdown();
        }
    });
}

/// §9 `replay`: the result recomputed from the run's snapshots and recorded replies. The
/// recorded result is compared field by field, so a mismatch is exit 8 and `--diff` writes
/// the differing fields instead of the JSON error envelope.
async fn replay(
    run_id: String,
    output: Option<PathBuf>,
    diff: bool,
) -> Result<ExitCode, ConvergeError> {
    let run_id = parse_run_id(&run_id)?;
    let config = Config::from_file(config_path())?;
    let result = match Converge::replay_at(config, run_id).await {
        Ok(result) => result,
        Err(ConvergeError::ReplayMismatch(message)) if diff => {
            println!("{message}");
            return Ok(ExitCode::from(ConvergeExit::ReplayMismatch.as_i32() as u8));
        }
        Err(error) => return Err(error),
    };
    let json = serde_json::to_string_pretty(&result)
        .map_err(|err| ConvergeError::Storage(format!("cannot write the result: {err}")))?;
    match &output {
        Some(path) => std::fs::write(path, format!("{json}\n")).map_err(|err| {
            ConvergeError::Storage(format!("cannot write {}: {err}", path.display()))
        })?,
        None => println!("{json}"),
    }
    Ok(ExitCode::SUCCESS)
}

/// §9 `runs list`: the §11.1 history, newest first. Reading it spends no request, so the
/// provider is never built — only the database is opened.
async fn runs_list(limit: u32) -> Result<ExitCode, ConvergeError> {
    let pool = storage::open(history_database()?).await?;
    let runs = storage::recent_runs(&pool, i64::from(limit)).await?;
    if runs.is_empty() {
        println!("no runs recorded");
    }
    for run in runs {
        println!(
            "{}  {:<10}  {}  {:<18}  {}",
            run.id,
            name(&run.status),
            run.started_at.to_rfc3339(),
            run.termination.as_ref().map_or("-".to_string(), name),
            prompt_line(&run.prompt),
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// §9 `runs show`: the run's record as JSON. The `results` row carries `answer`,
/// `final_candidate_id`, `selected_candidates` and `unresolved_issues` (§14.2's inputs); a run
/// that produced no result (cancelled, failed) has `null` there.
async fn runs_show(run_id: String) -> Result<ExitCode, ConvergeError> {
    let run_id = parse_run_id(&run_id)?;
    let pool = storage::open(history_database()?).await?;
    let Some(run) = storage::load_summary(&pool, run_id).await? else {
        return Err(ConvergeError::Storage(format!("run {run_id} not found")));
    };
    let result = storage::load_result(&pool, run_id).await?;
    let record = serde_json::json!({
        "run_id": run.id,
        "status": run.status,
        "current_round": run.current_round,
        "started_at": run.started_at,
        "termination": run.termination,
        "task": { "id": run.task_id, "prompt": run.prompt },
        "result": result,
    });
    let json = serde_json::to_string_pretty(&record)
        .map_err(|err| ConvergeError::Storage(format!("cannot write the run: {err}")))?;
    println!("{json}");
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct EventJsonRow {
    id: i64,
    round: Option<u8>,
    kind: String,
    payload: serde_json::Value,
    created_at: String,
}

/// §9 `runs events`: prints stored `run_events` rows in chronological order.
async fn runs_events(
    run_id: String,
    kind: Option<String>,
    round: Option<u8>,
    as_json: bool,
) -> Result<ExitCode, ConvergeError> {
    let run_id = parse_run_id(&run_id)?;
    let pool = storage::open(history_database()?).await?;
    if storage::load_summary(&pool, run_id).await?.is_none() {
        return Err(ConvergeError::Storage(format!("run {run_id} not found")));
    }
    let rows: Vec<_> = storage::load_event_log(&pool, run_id)
        .await?
        .into_iter()
        .filter(|event| kind.as_deref().is_none_or(|k| event.kind == k))
        .filter(|event| round.is_none_or(|r| event.round == Some(r)))
        .collect();
    if as_json {
        let json_rows: Vec<EventJsonRow> = rows
            .into_iter()
            .map(|event| EventJsonRow {
                id: event.id,
                round: event.round,
                kind: event.kind,
                payload: match serde_json::from_str(&event.payload) {
                    Ok(value) => value,
                    Err(_) => serde_json::Value::String(event.payload),
                },
                created_at: event.created_at.to_rfc3339(),
            })
            .collect();
        let out = serde_json::to_string_pretty(&serde_json::json!({
            "run_id": run_id,
            "events": json_rows,
        }))
        .map_err(|err| ConvergeError::Storage(format!("cannot format events: {err}")))?;
        println!("{out}");
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        if kind.is_some() || round.is_some() {
            println!("no matching events");
        } else {
            println!("no events recorded");
        }
        return Ok(ExitCode::SUCCESS);
    }
    for event in rows {
        let round_col = event
            .round
            .map_or_else(|| "-".to_string(), |r| format!("r{r}"));
        println!(
            "{}  {:<4}  {:<22}  {}",
            event.created_at.to_rfc3339(),
            round_col,
            event.kind,
            event.payload
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// §10 rule 20: the history lives in the `general.database` file; with persistence off
/// nothing is recorded, so there is nothing to list.
fn history_database() -> Result<std::path::PathBuf, ConvergeError> {
    let config = Config::from_file(config_path())?;
    config.general.database.ok_or_else(|| {
        ConvergeError::Storage(
            "`runs` needs a database; with persistence off nothing is recorded".to_string(),
        )
    })
}

/// §7.1: the snake_case name the database and the JSON forms carry.
fn name(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "?".to_string(),
    }
}

/// The prompt on one line: the history is a table, not the task text.
fn prompt_line(prompt: &str) -> String {
    let line = prompt.replace('\n', " ");
    if line.chars().count() <= 60 {
        return line;
    }
    format!("{}…", line.chars().take(60).collect::<String>())
}

/// §9 `runs cancel`: one write of `runs.status`; no signal reaches the other process, which
/// polls that column at a phase transition. Without a database (§10 rule 20) there is no run
/// record to flip, so the command refuses instead of opening a throwaway one.
async fn cancel(run_id: String) -> Result<ExitCode, ConvergeError> {
    let run_id = parse_run_id(&run_id)?;
    let config = Config::from_file(config_path())?;
    if !Converge::cancel_at(config, run_id).await? {
        return Err(ConvergeError::Storage(format!(
            "run {run_id} is not running (already finished or unknown)"
        )));
    }
    println!("cancelled {run_id}");
    Ok(ExitCode::SUCCESS)
}

/// The run id as typed on the command line.
fn parse_run_id(run_id: &str) -> Result<Uuid, ConvergeError> {
    Uuid::parse_str(run_id)
        .map_err(|err| ConvergeError::Config(format!("`{run_id}` is not a run id: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--config` is global: it parses before or after the subcommand, and is optional.
    #[test]
    fn config_flag_is_global_and_optional() {
        let before = Cli::try_parse_from(["converge", "--config", "a.toml", "runs", "list"])
            .expect("flag before the subcommand");
        assert_eq!(before.config, Some(PathBuf::from("a.toml")));

        let after = Cli::try_parse_from(["converge", "validate", "--config", "b.toml"])
            .expect("flag after the subcommand");
        assert_eq!(after.config, Some(PathBuf::from("b.toml")));
        assert!(matches!(after.command, Command::Validate { path: None }));

        let absent = Cli::try_parse_from(["converge", "runs", "show", "x"]).expect("no flag");
        assert!(absent.config.is_none() || std::env::var_os("CONVERGE_CONFIG").is_some());
    }

    #[test]
    fn parses_doctor_and_run_schema_and_format_flags() {
        let doc = Cli::try_parse_from(["converge", "doctor", "--json", "--skip-network"])
            .expect("doctor flags");
        match doc.command {
            Command::Doctor(args) => {
                assert!(args.json);
                assert!(args.skip_network);
            }
            other => panic!("expected Doctor, got {other:?}"),
        }

        let run = Cli::try_parse_from([
            "converge",
            "run",
            "--task",
            "hello",
            "--schema",
            "schema.json",
            "--format",
            "text",
        ])
        .expect("run flags");
        match run.command {
            Command::Run(args) => {
                assert_eq!(args.schema, Some(PathBuf::from("schema.json")));
                assert_eq!(args.format, OutputFormat::Text);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn load_schema_file_requires_json_object() {
        let dir = std::env::temp_dir().join(format!("converge-cli-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.json");
        std::fs::write(&good, r#"{"type":"object"}"#).unwrap();
        assert_eq!(load_schema_file(&good).unwrap(), r#"{"type":"object"}"#);

        let bad = dir.join("bad.json");
        std::fs::write(&bad, "[1, 2, 3]").unwrap();
        assert!(load_schema_file(&bad).is_err());

        let no_kw = dir.join("empty-obj.json");
        std::fs::write(&no_kw, r#"{"hello":"world"}"#).unwrap();
        assert!(load_schema_file(&no_kw).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dataset_compare_conflicts_with_strategy_and_consensus() {
        assert!(
            Cli::try_parse_from([
                "converge",
                "dataset",
                "--dataset",
                "d.jsonl",
                "--output",
                "out",
                "--compare",
                "--strategy",
                "adaptive",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "converge",
                "dataset",
                "--dataset",
                "d.jsonl",
                "--output",
                "out",
                "--compare",
                "--consensus",
                "hybrid",
            ])
            .is_err()
        );
    }

    #[test]
    fn format_text_renders_answer_and_metadata_footer() {
        use converge_core::models::{
            ConfidenceBand, ConsensusResult, FinalSource, Flag, TerminationReason, ValidationState,
            ValidationStatus,
        };
        let result = ConsensusResult {
            run_id: Uuid::nil(),
            answer: "final answer".to_string(),
            final_candidate_id: Uuid::nil(),
            final_source: FinalSource::BestCandidate,
            confidence_band: ConfidenceBand::High,
            confidence_signal: 0.9,
            consensus_score: 0.88,
            quality_score: 8.5,
            rater_agreement: 0.91,
            answer_agreement: 0.85,
            rounds: 2,
            selected_candidates: vec![Uuid::nil()],
            unresolved_issues: Vec::new(),
            flags: vec![Flag::ValidationFailed],
            termination: TerminationReason::Converged,
            validation: ValidationStatus {
                status: ValidationState::Passed,
                checks: Vec::new(),
            },
        };
        let rendered = format_text(&result);
        assert!(rendered.starts_with("final answer\n\n---\n"), "{rendered}");
        assert!(rendered.contains("termination: converged"), "{rendered}");
        assert!(rendered.contains("flags: validation_failed"), "{rendered}");
    }

    #[test]
    fn parses_init_models_and_runs_events_commands() {
        let init_cmd =
            Cli::try_parse_from(["converge", "init", "--preset", "mixed", "--force"]).unwrap();
        assert!(matches!(
            init_cmd.command,
            Command::Init(init::InitArgs {
                preset: init::InitPreset::Mixed,
                output: None,
                force: true,
            })
        ));

        let models_cmd =
            Cli::try_parse_from(["converge", "models", "--json", "--enabled-only"]).unwrap();
        assert!(matches!(
            models_cmd.command,
            Command::Models(models::ModelsArgs {
                json: true,
                enabled_only: true,
                check: false,
            })
        ));

        let events_cmd = Cli::try_parse_from([
            "converge",
            "runs",
            "events",
            "00000000-0000-0000-0000-000000000000",
            "--kind",
            "context_overflow",
            "--round",
            "2",
            "--json",
        ])
        .unwrap();
        match events_cmd.command {
            Command::Runs {
                command:
                    RunsCommand::Events {
                        run_id,
                        kind,
                        round,
                        json,
                    },
            } => {
                assert_eq!(run_id, "00000000-0000-0000-0000-000000000000");
                assert_eq!(kind.as_deref(), Some("context_overflow"));
                assert_eq!(round, Some(2));
                assert!(json);
            }
            other => panic!("expected RunsCommand::Events, got {other:?}"),
        }
    }
}
