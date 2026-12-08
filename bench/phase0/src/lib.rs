//! Phase 0 decision gate harness (DESIGN §15.1; tasks `PR-04`, `P0-01` … `P0-05`).
//!
//! `converge benchmark` delegates here. This is **not** a production crate: it is
//! a workspace member with `publish = false` whose job is to measure the four
//! arms and write the gate artifacts.
//!
//! Reuse boundary (§15.1.9): `converge-models` and `converge-providers` are used,
//! `converge-core` must not be. Phase 0 runs *before* Phase 2 and the arm
//! semantics of §15.1.2 are implemented here independently, so the measurement
//! reflects the arms themselves rather than the orchestration layer.
//!
//! `oracle/gate_proto.py` is the frozen numerical oracle: it takes no new
//! features, produces no product decision, and its only use is the `P0-09`
//! equivalence test. When the two disagree, DESIGN §15.1.4/§15.1.5 is the referee.

pub mod arms;
pub mod cli;
pub mod code;
pub mod dataset;
pub mod gate;
pub mod import;
pub mod judge;
pub mod matrix;
pub mod portfolio;
pub mod power;
pub mod protocol;
pub mod rng;
pub mod runs;
pub mod schema;
pub mod summary;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;

use arms::{
    ArmRunner, LlmPeerReviewer, MockPeerReviewer, MockScoreSelector, PeerReviewer, Portfolio,
    RealSelector, Selector,
};
use cli::{BenchmarkArgs, BenchmarkCommand, RunArgs};
use code::ContainerScorer;
use converge_providers::{HttpTimeouts, MockProvider, ModelProvider, OpenAiCompatibleProvider};
use dataset::{Family, Phase0Task};
use judge::{Backend, BlindJudge};
use portfolio::RealPortfolio;
use power::GateConfig;
use protocol::{Equalization, Protocol};
use runs::{Pilot, RunRecord, append_run, read_runs, write_runs};
use summary::{
    ArmCost, ArtifactError, CachedScorer, Cost, FamilySummary, MockScorer, Summary, TaskScorer,
    ensure_dir, sha256_file,
};

/// Mock portfolio size; §15.1.1 targets a portfolio of 3–5 small local models.
const PORTFOLIO_SIZE: usize = 3;

/// A command finished and wrote what it promised (§9).
pub const EXIT_OK: u8 = 0;
/// General error, including "this step is not implemented yet" (§9 code 1).
pub const EXIT_ERROR: u8 = 1;
/// Dataset or configuration violation; no arm runs and nothing is written.
pub const EXIT_INVALID: u8 = 2;

/// Entry point behind `converge benchmark`.
pub async fn execute(args: BenchmarkArgs) -> u8 {
    match args.command {
        // `run` is the default subcommand: `benchmark --dataset …` == `benchmark run …`.
        None => run_arms(args.run).await,
        Some(BenchmarkCommand::Run(run)) => run_arms(run).await,
        Some(BenchmarkCommand::Matrix(args)) => matrix_report(args),
        Some(BenchmarkCommand::Gate(args)) => gate_command(args),
        Some(BenchmarkCommand::Import(args)) => import_command(args),
    }
}

fn import_command(args: import::ImportArgs) -> u8 {
    match import::run(&args) {
        Ok(report) => {
            println!(
                "imported {} task(s) ({} skipped duplicate(s), total {} row(s)) -> {}",
                report.imported,
                report.skipped_duplicates,
                report.total_rows,
                args.output.display()
            );
            if let Some(mutants_path) = &args.emit_mutants {
                println!(
                    "updated mutants manifest ({} new entry/entries) -> {}",
                    report.mutants_added,
                    mutants_path.display()
                );
            }
            EXIT_OK
        }
        Err(err) => {
            eprintln!("error: {err}");
            EXIT_INVALID
        }
    }
}

async fn run_arms(run: RunArgs) -> u8 {
    let Some(dataset_path) = run.dataset.as_deref() else {
        eprintln!("error: --dataset is required to run the arms (§15.1.9)");
        return EXIT_INVALID;
    };
    if run.seeds == 0 {
        eprintln!("error: --seeds must be at least 1 (§15.1.3)");
        return EXIT_INVALID;
    }

    // Load the gate config before `dataset::load` so `task_families` can act as the
    // default `--families` filter when the caller omits `--families`.
    let (gate_config, gate_config_hash) = match run.gate.as_deref() {
        Some(path) => {
            let hash = match sha256_file(path) {
                Ok(hash) => hash,
                Err(err) => return fail(EXIT_INVALID, err),
            };
            match GateConfig::load(path) {
                Ok(config) => (config, Some(hash)),
                Err(err) => return fail(EXIT_INVALID, err),
            }
        }
        None => (GateConfig::default(), None),
    };

    let families = if run.families.is_empty() {
        gate_config.task_families.clone()
    } else {
        run.families.clone()
    };

    // Rules 4 and 8 (§15.1.12): a violation stops here, before any arm runs.
    let selection = match dataset::load(dataset_path, &families, run.tasks) {
        Ok(selection) => selection,
        Err(err) => {
            eprintln!("error: {}: {err}", dataset_path.display());
            return EXIT_INVALID;
        }
    };

    let arms = if run.arms.is_empty() {
        cli::ALL_ARMS.to_vec()
    } else {
        run.arms.clone()
    };

    // `--provider mock` is the CI smoke path (§15.1.9 step 6); a real run reads
    // its endpoints and its judge from a file, never from a guess (§7.3).
    let real = match run.provider {
        cli::ProviderKind::Mock => None,
        cli::ProviderKind::OpenAiCompatible => {
            let Some(path) = run.portfolio.as_deref() else {
                eprintln!("error: --provider openai-compatible requires --portfolio (§7.3)");
                return EXIT_INVALID;
            };
            match RealPortfolio::load(path) {
                Ok(real) => Some(real),
                Err(err) => return fail(EXIT_INVALID, err),
            }
        }
    };
    let portfolio = match &real {
        Some(real) => real.portfolio.clone(),
        None => Portfolio::mock(PORTFOLIO_SIZE),
    };
    // A real run's `code` accuracy comes from the §7.8 container; a mock score
    // would be published as a measurement (§15.1.12).
    if real.is_some()
        && families.contains(&Family::Code)
        && run.code_scorer == cli::CodeScorerKind::Mock
    {
        eprintln!(
            "error: --provider {} scores `code` in the §7.8 container; \
             --code-scorer mock would publish mock accuracy (§15.1.12)",
            run.provider
        );
        return EXIT_INVALID;
    }
    let models = portfolio.models().len();
    // Every model reviews the candidate set once (§15.1.2, arm D).
    let protocol =
        match Protocol::derive(run.budget_profile, &Equalization::default(), models, models) {
            Ok(protocol) => protocol,
            Err(err) => return fail(EXIT_INVALID, err),
        };

    println!("dataset: {}", dataset_path.display());
    println!("tasks: {}", selection.tasks.len());
    for (family, count) in &selection.per_family {
        println!("  {family}: {count}");
    }
    println!(
        "arms: {}",
        arms.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "seeds: {}, budget profile: {}, provider: {}",
        run.seeds, run.budget_profile, run.provider
    );
    for arm in &arms {
        println!(
            "  {arm}: {} sample(s) per task, budget {} {}",
            protocol.samples(*arm),
            protocol.budget(),
            match run.budget_profile {
                cli::BudgetProfile::EqualGenerations => "generations",
                cli::BudgetProfile::EqualRequests => "requests",
            }
        );
    }

    if run.dry_run {
        return EXIT_OK;
    }

    // §15.1.13: one judge model for the whole run, outside the portfolio. A
    // configured judge inside it is a config error; without one the mock flow
    // names a stand-in (never a measurement, §15.1.11/4). A real run must name
    // the judge, and the portfolio file must configure that model.
    let judge_model = match (&real, gate_config.blind_judge_model.clone()) {
        (_, Some(model)) => model,
        (Some(_), None) => {
            eprintln!(
                "error: --provider openai-compatible needs blind_judge_model in the gate config (§15.1.13)"
            );
            return EXIT_INVALID;
        }
        (None, None) => {
            eprintln!(
                "note: phase0.gate.toml sets no blind_judge_model; the mock judge stands in (§15.1.13)"
            );
            "mock-judge".to_string()
        }
    };
    if let Some(real) = &real {
        if judge_model != real.judge.id {
            return fail(
                EXIT_INVALID,
                format!(
                    "blind_judge_model '{judge_model}' is not the [judge] model '{}' of the portfolio file (§15.1.13)",
                    real.judge.id
                ),
            );
        }
    }
    let portfolio_ids: Vec<String> = portfolio
        .models()
        .iter()
        .map(|model| model.config.id.clone())
        .collect();
    if let Err(err) = judge::ensure_outside_portfolio(&judge_model, &portfolio_ids) {
        return fail(EXIT_INVALID, err);
    }

    // One provider for the whole run: the mock fixtures, or the endpoints the
    // portfolio file names (§8.1: a request carries the `model_name` only).
    let provider_box: Box<dyn ModelProvider> = match &real {
        Some(real) => match OpenAiCompatibleProvider::from_models_with_timeouts(
            &real.provider_models(),
            HttpTimeouts {
                connect: Duration::from_secs(10),
                request: Some(Duration::from_secs(300)),
            },
        ) {
            Ok(provider) => Box::new(provider),
            Err(err) => return fail(EXIT_ERROR, err),
        },
        None => Box::new(MockProvider::from_models(&portfolio.configs())),
    };
    let provider = provider_box.as_ref();
    // A real endpoint is probed once, before any arm spends a generation.
    if real.is_some() {
        match provider.health_check().await {
            Ok(health) if health.healthy => eprintln!(
                "note: provider {} healthy: {}",
                run.provider,
                health.message.unwrap_or_default()
            ),
            Ok(health) => {
                return fail(
                    EXIT_ERROR,
                    format!(
                        "provider {} is not healthy: {}",
                        run.provider,
                        health.message.unwrap_or_default()
                    ),
                );
            }
            Err(err) => return fail(EXIT_ERROR, err),
        }
    }
    // `--provider mock` cannot answer a review request, so the judge runs on the
    // mock backend: same prompt, same parser (§15.1.9 step 6). A real run sends
    // that prompt to the judge model through the same provider, and the request
    // carries its upstream `model_name` — the id is a config key only (§8.1).
    let judge_wire_model = match &real {
        Some(real) => real.judge.model_name.clone(),
        None => judge_model.clone(),
    };
    let judge = BlindJudge::new(
        judge_wire_model,
        match &real {
            Some(_) => Backend::Provider(provider),
            None => Backend::Mock,
        },
    );

    // §15.1.12: `code` answers run `cargo test --offline` in the §7.8 container;
    // `--code-scorer mock` keeps the mock flow free of Docker.
    let container = match run.code_scorer {
        cli::CodeScorerKind::Mock => None,
        cli::CodeScorerKind::Container => match ContainerScorer::new() {
            Ok(scorer) => Some(scorer),
            Err(err) => return fail(EXIT_ERROR, err),
        },
    };
    let mock_scorer = MockScorer;
    let raw_scorer: &dyn TaskScorer = match &container {
        Some(container) => container,
        None => &mock_scorer,
    };
    let cached_scorer = CachedScorer::new(raw_scorer);
    let scorer: &dyn TaskScorer = &cached_scorer;

    let selector_box: Box<dyn Selector> = if real.is_some() {
        Box::new(RealSelector::new(
            provider,
            scorer,
            portfolio.best_generation().config.model_name.clone(),
            protocol.arm(arms[0]).temperature,
        ))
    } else {
        Box::new(MockScoreSelector)
    };
    let reviewer_box: Box<dyn PeerReviewer> = if real.is_some() {
        Box::new(LlmPeerReviewer::new(
            provider,
            protocol.arm(arms[0]).temperature,
        ))
    } else {
        Box::new(MockPeerReviewer)
    };
    let mut runner = ArmRunner::new(
        provider,
        &portfolio,
        selector_box.as_ref(),
        reviewer_box.as_ref(),
        protocol.clone(),
    );
    if real.is_some() {
        runner = runner.with_verifier(scorer);
    }

    let mut resumed: HashMap<(String, String, u64), RunRecord> = HashMap::new();
    if let Some(dir) = run.output.as_deref() {
        if let Err(err) = ensure_dir(dir) {
            return fail(EXIT_ERROR, err);
        }
        let runs_path = dir.join("runs.jsonl");
        if run.resume && runs_path.exists() {
            match read_runs(&runs_path) {
                Ok(existing) => {
                    eprintln!(
                        "note: resuming from {} ({} existing row(s))",
                        runs_path.display(),
                        existing.len()
                    );
                    for record in existing {
                        resumed.insert(
                            (record.task_id.clone(), record.arm.clone(), record.seed),
                            record,
                        );
                    }
                }
                Err(err) => return fail(EXIT_INVALID, err),
            }
        } else if !run.resume && runs_path.exists() {
            if let Err(err) = std::fs::remove_file(&runs_path) {
                return fail(
                    EXIT_ERROR,
                    format!("cannot reset {}: {err}", runs_path.display()),
                );
            }
        }
    }

    // Task order per family is the dataset order (§15.1.12), so `scores[arm][i]`
    // is the same task for every arm.
    let mut by_family: BTreeMap<Family, Vec<&Phase0Task>> = BTreeMap::new();
    for task in &selection.tasks {
        by_family.entry(task.family).or_default().push(task);
    }

    let mut totals = vec![Totals::default(); arms.len()];
    let mut families = BTreeMap::new();
    let mut records: Vec<RunRecord> = Vec::new();
    for (family, tasks) in &by_family {
        let mut scores: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for (index, arm) in arms.iter().enumerate() {
            let arm_name = arm.to_string();
            for (task_pos, task) in tasks.iter().enumerate() {
                let task_started = Instant::now();
                let mut sum = 0.0;
                for seed in 0..u64::from(run.seeds) {
                    let record = if let Some(cached) =
                        resumed.get(&(task.task_id.clone(), arm_name.clone(), seed))
                    {
                        cached.clone()
                    } else {
                        let started = Instant::now();
                        match runner.run(*arm, task, seed).await {
                            Ok(pair) => {
                                let wall_ms = started.elapsed().as_millis() as u64;
                                let record = if task.family == Family::Generation {
                                    match judge::score_pair(&judge, task, seed, &pair).await {
                                        Ok(scored) => RunRecord::judged(
                                            task, *arm, seed, &pair, &scored, wall_ms,
                                        ),
                                        Err(err) => {
                                            return fail(
                                                EXIT_ERROR,
                                                format!("task {} seed {seed}: {err}", task.task_id),
                                            );
                                        }
                                    }
                                } else {
                                    RunRecord::new(task, *arm, seed, &pair, scorer, wall_ms)
                                };
                                if let Some(dir) = run.output.as_deref() {
                                    if let Err(err) = append_run(dir, &record) {
                                        return fail(EXIT_ERROR, err);
                                    }
                                }
                                record
                            }
                            Err(err) => {
                                eprintln!(
                                    "error: arm {arm}, task {}, seed {seed}: {err}",
                                    task.task_id
                                );
                                return EXIT_ERROR;
                            }
                        }
                    };
                    sum += record.score;
                    totals[index].add_record(&record);
                    records.push(record);
                }
                let avg = sum / f64::from(run.seeds);
                eprintln!(
                    "[{family} {arm_name} {}/{}] {} score={avg:.2} ({:.1}s)",
                    task_pos + 1,
                    tasks.len(),
                    task.task_id,
                    task_started.elapsed().as_secs_f64()
                );
                // The task-level score is the seed average (§15.1.4).
                scores.entry(arm_name.clone()).or_default().push(avg);
            }
        }
        match FamilySummary::new(*family, run.seeds, tasks.len(), scores) {
            Ok(entry) => families.insert(family.to_string(), entry),
            Err(err) => return fail(EXIT_ERROR, err),
        };
    }

    // §15.1.13: the human check. The 300 items come from the dataset and the
    // judge's visible set; the raters' labels turn into `human_agreement` when the
    // run directory carries them, and stay `null` (not measured) otherwise
    // (§15.1.11/5).
    if let (Some(tasks), Some(entry), Some(dir)) = (
        by_family.get(&Family::Generation),
        families.get_mut("generation"),
        run.output.as_deref(),
    ) {
        let labels_path = dir.join("human-labels.json");
        if labels_path.exists() {
            let labels = match judge::read_human_labels(&labels_path) {
                Ok(labels) => labels,
                Err(err) => return fail(EXIT_INVALID, err),
            };
            let items = judge_vs_human(&labels, tasks, &records);
            let comparable = items.iter().filter(|(human, _)| human.is_some()).count();
            entry.human_agreement = judge::human_agreement(&items)
                .map(|agreement| (agreement * 10_000.0).round() / 10_000.0);
            // §15.1.13: the excluded item count is reported, not hidden.
            println!(
                "human check: {} items, {} excluded by rater disagreement, human_agreement {}",
                items.len(),
                items.len() - comparable,
                entry
                    .human_agreement
                    .map_or_else(|| "null".to_string(), |agreement| format!("{agreement:.4}")),
            );
        } else {
            eprintln!(
                "note: no {}; human_agreement stays null (§15.1.13, §15.1.11/5)",
                labels_path.display()
            );
        }
    }

    println!();
    println!(
        "{:<24} {:>5} {:>11} {:>7} {:>8} {:>6} {:>12} {:>13}",
        "arm",
        "pairs",
        "generations",
        "reviews",
        "requests",
        "judge",
        "input_tokens",
        "output_tokens"
    );
    for (arm, totals) in arms.iter().zip(&totals) {
        println!(
            "{:<24} {:>5} {:>11} {:>7} {:>8} {:>6} {:>12} {:>13}",
            arm.to_string(),
            totals.pairs,
            totals.generations,
            totals.reviews,
            totals.requests,
            totals.judge_requests,
            totals.input_tokens,
            totals.output_tokens
        );
    }

    let summary = Summary::new(
        run.provider.to_string(),
        gate_config_hash,
        run.seeds,
        &protocol,
        families,
    );
    let cost = Cost::new(
        arms.iter()
            .zip(&totals)
            .map(|(arm, totals)| (arm.to_string(), totals.cost(run.seeds)))
            .collect(),
    );

    println!();
    println!(
        "protocol: {}",
        serde_json::to_string(&protocol).unwrap_or_else(|_| "{}".to_string())
    );

    let pilots = match pilot_documents(&arms, &by_family, &records, run.seeds, &gate_config) {
        Ok(pilots) => pilots,
        Err(err) => return fail(EXIT_ERROR, err),
    };

    // §15.1.10/P0-08: a document that breaks its own contract is never written.
    for pilot in pilots.iter().map(|(_, pilot)| pilot) {
        if let Err(err) = schema::check_pilot(pilot) {
            return fail(EXIT_INVALID, err);
        }
    }
    if let Err(err) = schema::check_summary(&summary, &arms) {
        return fail(EXIT_INVALID, err);
    }

    match run.output.as_deref() {
        Some(dir) => match write_artifacts(dir, &summary, &cost, &records, &pilots) {
            Ok(paths) => {
                for path in paths {
                    println!("wrote {}", path.display());
                }
            }
            Err(err) => return fail(EXIT_ERROR, err),
        },
        None => eprintln!("note: no artifact written (--output not given)"),
    }
    match (&real, container.is_some()) {
        (Some(_), true) => eprintln!(
            "note: provider {}; `code` scored in the §7.8 container, `generation` by the blind judge (§15.1.9)",
            run.provider
        ),
        (Some(_), false) => eprintln!(
            "note: provider {}; `generation` scored by the blind judge, no `code` family in this run (§15.1.9)",
            run.provider
        ),
        (None, true) => eprintln!(
            "note: mock provider and judge; `code` answers scored in the §7.8 container — still a mock run, never a measurement (§15.1.11/4)"
        ),
        (None, false) => eprintln!(
            "note: mock provider, scorer and judge — this flow check is never a measurement (§15.1.11/4)"
        ),
    }
    if arms.contains(&cli::Arm::PanelRank) {
        eprintln!(
            "note: panel-rank synthesizes on a top-rank tie, so its generations \
             exceed the planned budget by one per tied task"
        );
    }
    EXIT_OK
}

/// `benchmark matrix` (§15.1.9 step 3): `ρ̄` and `n_eff` from the arm-D ballots of
/// `runs.jsonl`. This file is what the gate's `n_eff_source` cites (§15.1.10).
fn matrix_report(args: cli::MatrixArgs) -> u8 {
    let runs_path = args.results.join("runs.jsonl");
    let records = match read_runs(&runs_path) {
        Ok(records) => records,
        Err(err) => return fail(EXIT_INVALID, err),
    };
    let families = if args.families.is_empty() {
        let present: Vec<Family> = [Family::Code, Family::Generation]
            .into_iter()
            .filter(|family| {
                let key = family.to_string();
                records.iter().any(|record| record.family == key)
            })
            .collect();
        if present.is_empty() {
            GateConfig::default().task_families
        } else {
            present
        }
    } else {
        args.families
    };

    let built = matrix::Matrix::from_runs(&records, &families);
    if let Err(err) = schema::check_matrix(&built) {
        return fail(EXIT_INVALID, err);
    }
    for (name, block) in &built.families {
        match (block.rho_bar, block.n_eff) {
            (Some(rho_bar), Some(n_eff)) => println!(
                "{name}: n_eff {n_eff} (rho_bar {rho_bar}, {} models, {} shared tasks)",
                block.models.len(),
                block.tasks_shared
            ),
            _ => println!(
                "{name}: undefined ({})",
                block
                    .undefined_reason
                    .map(|reason| reason.to_string())
                    .unwrap_or_default()
            ),
        }
    }

    let output = args
        .output
        .unwrap_or_else(|| args.results.join("matrix.json"));
    match built.write(&output) {
        Ok(path) => {
            println!("wrote {}", path.display());
            EXIT_OK
        }
        Err(err) => fail(EXIT_ERROR, err),
    }
}

/// `benchmark gate`: step 0b's plan with `--dry-run`, the decision without it.
fn gate_command(args: cli::GateArgs) -> u8 {
    if args.dry_run {
        gate_plan(args)
    } else {
        gate_evaluate(args)
    }
}

/// `benchmark gate` step 4 (§15.1.9): merge `summary.json`, `matrix.json` and the
/// frozen thresholds into one decision — the exit code *is* the result.
fn gate_evaluate(args: cli::GateArgs) -> u8 {
    let (gate, output) = match load_gate(&args) {
        Ok(loaded) => loaded,
        Err(err) => return fail(EXIT_INVALID, err),
    };

    match gate.write(&output) {
        Ok(path) => println!("wrote {}", path.display()),
        Err(err) => return fail(EXIT_ERROR, err),
    }
    println!("decision: {} (exit {})", gate.decision, gate.exit_code);
    for reason in &gate.invalid_reasons {
        println!("invalid: {reason}");
    }
    for note in &gate.notes {
        println!("note: {note}");
    }
    if let Some(report) = args.report {
        match std::fs::write(&report, gate.report()) {
            Ok(()) => println!("wrote {}", report.display()),
            Err(err) => {
                eprintln!("error: {}: {err}", report.display());
                return EXIT_ERROR;
            }
        }
    }
    gate.exit_code
}

/// Reads step 4's inputs and builds the gate (§15.1.9): the frozen thresholds,
/// both runs, the matrix and the pilot. `--output` defaults next to `gate.json`.
fn load_gate(args: &cli::GateArgs) -> Result<(gate::Gate, PathBuf), ArtifactError> {
    let (Some(results), Some(eq_results)) = (args.results.as_deref(), args.eq_results.as_deref())
    else {
        return Err(ArtifactError::Config(
            "--results and --eq-results are required for the decision (§15.1.9)".into(),
        ));
    };
    let (Some(gate_path), Some(pilot_path)) = (args.gate.as_deref(), args.pilot.as_deref()) else {
        return Err(ArtifactError::Config(
            "--gate and --pilot are required for the decision (§15.1.9)".into(),
        ));
    };
    let config = GateConfig::load(gate_path)?;
    let gate_config_hash = sha256_file(gate_path)?;
    let summary = Summary::load(results)?;
    let eq_summary = Summary::load(eq_results)?;
    let matrix = matrix::Matrix::load(&results.join("matrix.json"))?;
    let pilot = Pilot::load(pilot_path)?;

    // P0-08: the gate's inputs are validated before they can influence a decision;
    // step 2 is judged by its own two-arm expectation, step 1 by all four.
    schema::check_summary(&summary, &schema::FOUR_ARMS)?;
    schema::check_summary(&eq_summary, &schema::STEP_TWO_ARMS)?;
    schema::check_matrix(&matrix)?;
    schema::check_pilot(&pilot)?;

    let gate = gate::Gate::build(gate::Inputs {
        config: &config,
        gate_config_hash: &gate_config_hash,
        summary: &summary,
        eq_summary: &eq_summary,
        matrix: &matrix,
        pilot: &pilot,
        results_ref: format!("{}/summary.json", results.display()),
        eq_results_ref: format!("{}/summary.json", eq_results.display()),
        generated_at: Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    })?;
    // P0-08: test 51 runs on the document itself, before it can be written.
    schema::check_gate(&gate)?;
    let output = args
        .output
        .clone()
        .unwrap_or_else(|| results.join("gate.json"));
    Ok((gate, output))
}

/// `benchmark gate --dry-run` (§15.1.9 step 0b): size `min_tasks` from the pilot
/// and the committed thresholds. It prints the plan and `gate_config_hash`; it
/// takes no decision and writes nothing — step 4 writes `gate.json`.
fn gate_plan(args: cli::GateArgs) -> u8 {
    let (Some(gate_path), Some(pilot_path)) = (args.gate.as_deref(), args.pilot.as_deref()) else {
        eprintln!("error: --gate and --pilot are required for the dry-run plan (§15.1.9 step 0b)");
        return EXIT_INVALID;
    };

    let config = match GateConfig::load(gate_path) {
        Ok(config) => config,
        Err(err) => return fail(EXIT_INVALID, err),
    };
    let hash = match sha256_file(gate_path) {
        Ok(hash) => hash,
        Err(err) => return fail(EXIT_INVALID, err),
    };
    let pilot = match Pilot::load(pilot_path) {
        Ok(pilot) => pilot,
        Err(err) => return fail(EXIT_INVALID, err),
    };
    if let Err(err) = schema::check_pilot(&pilot) {
        return fail(EXIT_INVALID, err);
    }
    let plan = match config.plan(pilot.sigma_d) {
        Ok(plan) => plan,
        Err(err) => return fail(EXIT_INVALID, err),
    };

    println!("gate config: {}", gate_path.display());
    println!("  gate_config_hash: {hash}");
    println!(
        "  pilot: {} ({} tasks, family {}; committed pilot_tasks {})",
        pilot_path.display(),
        pilot.tasks,
        pilot.family,
        config.pilot_tasks
    );
    if pilot.tasks != config.pilot_tasks as usize {
        eprintln!(
            "note: the pilot used {} tasks, phase0.gate.toml commits pilot_tasks = {} (§15.1.9 step 0)",
            pilot.tasks, config.pilot_tasks
        );
    }
    println!("  sigma_d: {:.4}", plan.sigma_d);
    println!(
        "  target_delta_pp: {} (smallest threshold: review {}, multi {}, nonverifiable {})",
        config.target_delta_pp,
        config.min_gain_pp_review,
        config.min_gain_pp_multi,
        config.min_gain_pp_nonverifiable
    );
    println!(
        "  z: {:.4} (significance {}, power {})",
        plan.z, config.significance, config.power
    );
    println!(
        "  min_tasks: computed {} → rounded {} → floor {} → effective {}",
        plan.min_tasks_computed,
        plan.min_tasks_rounded,
        plan.min_tasks_floor,
        plan.min_tasks_effective
    );
    println!("  mde_pp at that count: {:.4}", plan.mde_pp);
    eprintln!(
        "note: dry run — freeze `min_tasks` in phase0.gate.toml before step 1; no decision taken"
    );
    EXIT_OK
}

#[derive(Debug, Default, Clone)]
struct Totals {
    pairs: u32,
    generations: u32,
    reviews: u32,
    requests: u32,
    judge_requests: u32,
    input_tokens: u64,
    output_tokens: u64,
    wall_ms: u64,
}

impl Totals {
    fn add_record(&mut self, record: &RunRecord) {
        self.pairs += 1;
        self.generations += record.generations;
        self.reviews += record.review_requests;
        self.requests += record.requests;
        self.judge_requests += record.judge_requests;
        self.input_tokens += record.input_tokens;
        self.output_tokens += record.output_tokens;
        self.wall_ms += record.wall_clock_ms;
    }

    /// `cost[arm]` is per task, and every pair is one task × seed (§15.1.4).
    fn cost(&self, seeds: u32) -> ArmCost {
        let per_task = |value: f64| {
            if self.pairs == 0 {
                0.0
            } else {
                value * f64::from(seeds) / f64::from(self.pairs)
            }
        };
        ArmCost {
            requests_per_task: per_task(f64::from(self.requests)),
            judge_requests_per_task: per_task(f64::from(self.judge_requests)),
            input_tokens_per_task: per_task(self.input_tokens as f64),
            output_tokens_per_task: per_task(self.output_tokens as f64),
            wall_clock_ms_per_task: per_task(self.wall_ms as f64),
        }
    }
}

/// §15.1.13: the human items and the judge's label for each, paired with the
/// raters' consensus (`None` when they disagreed or did not label the item).
fn judge_vs_human(
    labels: &BTreeMap<(String, usize), Option<bool>>,
    tasks: &[&Phase0Task],
    records: &[RunRecord],
) -> Vec<(Option<bool>, bool)> {
    let counts = judge::human_item_counts(tasks.len(), judge::HUMAN_SAMPLE);
    let mut items = Vec::new();
    for (task, count) in tasks.iter().zip(counts) {
        let Some(record) = generation_record(records, &task.task_id) else {
            continue;
        };
        for item in 0..count {
            let index = judge::human_item_index(0, &task.task_id, item, record.candidates.len());
            let human = labels.get(&(task.task_id.clone(), item)).copied().flatten();
            items.push((human, record.candidates[index].passed));
        }
    }
    items
}

/// The judge's visible set for a task: arm D's row when it ran, else any arm's.
fn generation_record<'a>(records: &'a [RunRecord], task_id: &str) -> Option<&'a RunRecord> {
    let matching = || {
        records.iter().filter(move |record| {
            record.task_id == task_id && record.family == "generation" && record.seed == 0
        })
    };
    let panel = cli::Arm::PanelRank.to_string();
    matching()
        .clone()
        .find(|record| record.arm == panel)
        .or_else(|| matching().next())
}

/// The pilot is written only for its two ends (§15.1.10 `arms` = A, D).
fn pilot_documents(
    arms: &[cli::Arm],
    families: &BTreeMap<Family, Vec<&Phase0Task>>,
    records: &[RunRecord],
    seeds: u32,
    config: &GateConfig,
) -> Result<Vec<(String, Pilot)>, ArtifactError> {
    let is_pilot_run = arms.len() == 2
        && arms.contains(&cli::Arm::SingleBestOfN)
        && arms.contains(&cli::Arm::PanelRank);
    if !is_pilot_run {
        return Ok(Vec::new());
    }

    let mut pilots = Vec::new();
    for family in families.keys() {
        let pilot = match Pilot::from_records(*family, seeds, records, config) {
            Ok(pilot) => pilot,
            // A degenerate family (too few tasks, no variance) has no σ̂_d to
            // measure; the run's other artifacts stay valid, so this is a note.
            Err(err @ (ArtifactError::TooFewTasks { .. } | ArtifactError::ZeroVariance { .. })) => {
                eprintln!("note: no pilot written: {err}");
                continue;
            }
            Err(err) => return Err(err),
        };
        // One family keeps the canonical name; two families need one file each.
        let name = if families.len() == 1 {
            "pilot.json".to_string()
        } else {
            format!("pilot-{family}.json")
        };
        pilots.push((name, pilot));
    }
    Ok(pilots)
}

fn write_artifacts(
    dir: &Path,
    summary: &Summary,
    cost: &Cost,
    records: &[RunRecord],
    pilots: &[(String, Pilot)],
) -> Result<Vec<PathBuf>, ArtifactError> {
    let mut paths = vec![write_runs(dir, records)?];
    for (name, pilot) in pilots {
        paths.push(pilot.write(dir, name)?);
    }
    paths.push(summary.write(dir)?);
    paths.push(cost.write(dir)?);
    Ok(paths)
}

fn fail(exit: u8, err: impl fmt::Display) -> u8 {
    eprintln!("error: {err}");
    exit
}
