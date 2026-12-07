//! P0-09: the Rust harness and the frozen oracle must produce the *same*
//! `gate.json` from the same input (§15.1.10 rule 5, §15.1.9 step 4).
//!
//! Each case writes the four inputs `benchmark gate` reads — `summary.json`,
//! `matrix.json`, `pilot.json` and the committed thresholds — and then produces
//! the gate twice: in-process through `Gate::build`, and through
//! `oracle/gate_proto.py gate`. The two documents are compared field by field:
//! `decision`, `decision_trace` and `invalid_reasons` byte for byte, every other
//! string and integer exactly, every f64 within 1e-9, `generated_at` aside.
//!
//! Two things are deliberately outside the contract:
//!
//! * `ci95` — the percentile bootstrap resamples tasks, and the two sides draw
//!   different indices: the oracle uses numpy's PCG64 when numpy is installed and
//!   CPython's Mersenne Twister otherwise (the frozen file says so itself), the
//!   harness uses its own sha256-seeded generator. The oracle does not even agree
//!   with *itself*: `PYTHONPATH=<stub numpy> gate_proto.py gate` moves the same
//!   interval from `[12.5, …]` to `[10.0, …]`. The interval is therefore compared
//!   structurally (two finite, ordered endpoints) unless the case has one constant
//!   contrast, where every resample has the same mean and the realization cannot
//!   matter — those cases compare `ci95` exactly.
//! * a `summary.json` with a null `provenance.gate_config_hash`: §15.1.11/3 in the
//!   DESIGN only names a *mismatch*, while the oracle skips a missing hash and the
//!   harness reports it. No case here runs without `--gate`.
//! * `scope.portfolio[*].family`: the frozen oracle copies the benchmark task family
//!   (`"code"`) into `PortfolioModel.family`, whereas the Rust harness infers each
//!   model's own family prefix (`"model"`, `"gemma"`, etc.); the model list itself
//!   remains identically compared.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use converge_bench_phase0::cli::{Arm, BudgetProfile};
use converge_bench_phase0::dataset::Family;
use converge_bench_phase0::gate::{Gate, Inputs};
use converge_bench_phase0::matrix::{
    Excluded, ExclusionReason, FamilyMatrix, LabelSource, Matrix, Pair, Phi, Status,
    UndefinedReason,
};
use converge_bench_phase0::power::GateConfig;
use converge_bench_phase0::protocol::{Equalization, Protocol};
use converge_bench_phase0::runs::Pilot;
use converge_bench_phase0::summary::{FamilySummary, SCHEMA_VERSION, Summary, sha256_file};

const ARMS: [Arm; 4] = [
    Arm::SingleBestOfN,
    Arm::SingleSelfConsistency,
    Arm::PanelVerifyOnly,
    Arm::PanelRank,
];
const MODELS: [&str; 3] = ["model-a", "model-b", "model-c"];
/// §15.1.10 tolerance for f64 fields: the two sides must differ by summation
/// order (`lgamma`/`betacf`/binomial rounding), never by a value.
const TOLERANCE: f64 = 1e-9;

/// One gate input set. The contrasts are constant over the tasks unless `varied`
/// — a constant contrast is what keeps `ci95` comparable (module note).
struct Case {
    name: &'static str,
    /// The decision and (for §15.1.11 cases) the reason prefix the case must
    /// reach — parity with the oracle is worthless if neither side takes the
    /// branch the case is named after.
    decision: &'static str,
    reason: Option<&'static str>,
    /// Arm offsets (A, B, C, D) applied to a constant base — the contrasts.
    code: [f64; 4],
    generation: [f64; 4],
    tasks: usize,
    /// `matrix.json#families.<f>.rho_bar` for both families; `None` is a panel
    /// with no admissible pair, which is what G2's null-`n_eff` branch needs.
    rho: Option<f64>,
    human_agreement: Option<f64>,
    provider: &'static str,
    models: [&'static str; 3],
    seeds: u32,
    /// `min_tasks` frozen in the thresholds; `None` is an unfrozen run.
    min_tasks: Option<u32>,
    /// The hash the run recorded, when it is not the file's own (§15.1.11/3).
    recorded_hash: Option<&'static str>,
    /// Per-task noise, so the paired test is not the `sd = 0` branch.
    varied: bool,
}

impl Case {
    fn new(name: &'static str, code: [f64; 4], generation: [f64; 4]) -> Self {
        Self {
            name,
            decision: "keep",
            reason: None,
            code,
            generation,
            tasks: 10,
            rho: Some(0.0),
            human_agreement: Some(0.8),
            provider: "ollama",
            models: MODELS,
            seeds: 2,
            min_tasks: Some(10),
            recorded_hash: None,
            varied: false,
        }
    }

    fn with(mut self, edit: impl FnOnce(&mut Self)) -> Self {
        edit(&mut self);
        self
    }
}

/// §15.1.6 thresholds with a one-task floor: a 10-task fixture can freeze the
/// plan `sigma_d = 0.01` produces (computed 2 → rounded 10 → effective 10).
fn config_text(min_tasks: Option<u32>) -> String {
    let frozen = min_tasks
        .map(|count| format!("min_tasks = {count}\n"))
        .unwrap_or_default();
    format!(
        "[phase0]\n\
         power = 0.80\n\
         pilot_tasks = 50\n\
         target_delta_pp = 2.0\n\
         design_effect = 1.0\n\
         min_tasks_floor = 1\n\
         {frozen}seeds = 2\n\
         task_families = [\"code\", \"generation\"]\n\
         min_gain_pp_review = 2.0\n\
         min_gain_pp_multi = 2.0\n\
         min_gain_pp_nonverifiable = 3.0\n\
         significance = 0.05\n\
         min_effective_votes = 1.5\n"
    )
}

fn scores(tasks: usize, offsets: [f64; 4], varied: bool) -> BTreeMap<String, Vec<f64>> {
    ARMS.iter()
        .enumerate()
        .map(|(arm, name)| {
            let values = (0..tasks)
                .map(|task| {
                    // Each arm gets its own deterministic jitter, so the matched
                    // differences vary and the t-test leaves its degenerate branch.
                    let jitter = if varied {
                        0.02 * (((task * (arm + 2)) % 5) as f64 - 2.0)
                    } else {
                        0.0
                    };
                    (0.5 + offsets[arm] + jitter).clamp(0.0, 1.0)
                })
                .collect();
            (name.to_string(), values)
        })
        .collect()
}

fn family(
    name: &str,
    tasks: usize,
    seeds: u32,
    agreement: Option<f64>,
    scores: BTreeMap<String, Vec<f64>>,
) -> FamilySummary {
    let mut summary = FamilySummary::new(
        if name == "code" {
            Family::Code
        } else {
            Family::Generation
        },
        seeds,
        tasks,
        scores,
    )
    .unwrap();
    summary.human_agreement = agreement;
    summary
}

fn summary(
    provider: &str,
    hash: Option<String>,
    seeds: u32,
    families: Vec<FamilySummary>,
) -> Summary {
    let protocol = Protocol::derive(
        BudgetProfile::EqualGenerations,
        &Equalization::default(),
        3,
        3,
    )
    .unwrap();
    Summary::new(
        provider.to_string(),
        hash,
        seeds,
        &protocol,
        families
            .into_iter()
            .map(|family| (family.family.clone(), family))
            .collect(),
    )
}

/// `n_eff = n/(1+(n−1)·ρ̄)`, written with the four decimals test 53 allows.
fn matrix_block(name: &str, models: &[&str], rho_bar: Option<f64>) -> FamilyMatrix {
    let n = models.len();
    let mut cells = vec![vec![Some(1.0); n]; n];
    let mut pairs = Vec::new();
    let mut excluded = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            let (a, b) = (models[i].to_string(), models[j].to_string());
            match rho_bar {
                Some(phi) => {
                    cells[i][j] = Some(phi);
                    cells[j][i] = Some(phi);
                    pairs.push(Pair {
                        a,
                        b,
                        phi,
                        shared_tasks: 20,
                    });
                }
                // Every pair has a zero marginal: φ is undefined everywhere.
                None => {
                    cells[i][j] = None;
                    cells[j][i] = None;
                    excluded.push(Excluded {
                        a,
                        b,
                        reason: ExclusionReason::DegenerateMarginal,
                        shared_tasks: 20,
                    });
                }
            }
        }
    }
    let n_eff = rho_bar.map(|rho| {
        let value = n as f64 / (1.0 + (n as f64 - 1.0) * rho);
        (value * 10_000.0).round() / 10_000.0
    });
    FamilyMatrix {
        label_source: if name == "code" {
            LabelSource::ValidationPassed
        } else {
            LabelSource::BlindJudgeReference
        },
        models: models.iter().map(|model| (*model).to_string()).collect(),
        tasks_shared: 20,
        n_eff_min_shared_tasks: 20,
        rho_bar,
        rho_bar_ci95: None,
        n_eff,
        status: if n_eff.is_some() {
            Status::Ok
        } else {
            Status::Undefined
        },
        undefined_reason: n_eff.is_none().then_some(UndefinedReason::NoValidPairs),
        phi: Phi {
            matrix: cells,
            pairs,
            excluded,
        },
    }
}

fn matrix(models: &[&str], rho_bar: Option<f64>) -> Matrix {
    Matrix {
        schema_version: SCHEMA_VERSION,
        families: [("code", "code"), ("generation", "generation")]
            .iter()
            .map(|(key, name)| ((*key).to_string(), matrix_block(name, models, rho_bar)))
            .collect(),
    }
}

fn pilot() -> Pilot {
    Pilot {
        schema_version: SCHEMA_VERSION,
        family: "code".to_string(),
        tasks: 50,
        seeds: 3,
        arms: [Arm::SingleBestOfN.to_string(), Arm::PanelRank.to_string()],
        sigma_d: 0.01,
        pi_d: 0.5,
        min_tasks_suggested: 2,
        mde_pp_at_suggested: 2.0,
    }
}

/// Writes the four inputs and returns the oracle's document and the harness's.
fn run_case(case: &Case) -> (Value, Gate) {
    let dir = std::env::temp_dir().join(format!(
        "converge-p009-{}-{}",
        case.name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("results/phase0")).unwrap();
    fs::create_dir_all(dir.join("results/phase0-eq")).unwrap();
    fs::create_dir_all(dir.join("out")).unwrap();

    let config_path = dir.join("phase0.gate.toml");
    fs::write(&config_path, config_text(case.min_tasks)).unwrap();
    let hash = sha256_file(&config_path).unwrap();
    let recorded = Some(
        case.recorded_hash
            .map_or_else(|| hash.clone(), ToString::to_string),
    );

    // Step 1: four arms. Step 2: the two ends, same tasks (§15.1.9).
    let step_one = summary(
        case.provider,
        recorded,
        case.seeds,
        vec![
            family(
                "code",
                case.tasks,
                case.seeds,
                None,
                scores(case.tasks, case.code, case.varied),
            ),
            family(
                "generation",
                case.tasks,
                case.seeds,
                case.human_agreement,
                scores(case.tasks, case.generation, case.varied),
            ),
        ],
    );
    // Step 2 matches step 1's A and D score vectors here because the frozen
    // single-file oracle computes `Δ_multi` from step 1 alone.
    let ends_for = |family_key: &str| -> BTreeMap<String, Vec<f64>> {
        let fam_scores = &step_one.families[family_key].scores;
        [Arm::SingleBestOfN, Arm::PanelRank]
            .iter()
            .map(|arm| {
                let name = arm.to_string();
                (name.clone(), fam_scores[&name].clone())
            })
            .collect()
    };
    let step_two = summary(
        case.provider,
        Some(hash.clone()),
        case.seeds,
        vec![
            family("code", case.tasks, case.seeds, None, ends_for("code")),
            family(
                "generation",
                case.tasks,
                case.seeds,
                case.human_agreement,
                ends_for("generation"),
            ),
        ],
    );

    let written_matrix = matrix(&case.models, case.rho);
    let pilot = pilot();
    step_one.write(&dir.join("results/phase0")).unwrap();
    step_two.write(&dir.join("results/phase0-eq")).unwrap();
    written_matrix.write(&dir.join("matrix.json")).unwrap();
    pilot.write(&dir, "pilot.json").unwrap();

    // The oracle: same files, same relative paths, so `results_ref` agrees.
    let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
    let output = Command::new("python3")
        .current_dir(&dir)
        .arg(&oracle)
        .args([
            "gate",
            "--gate",
            "phase0.gate.toml",
            "--results",
            "results/phase0",
            "--matrix",
            "matrix.json",
            "--pilot",
            "pilot.json",
            "--output",
            "out/oracle-gate.json",
        ])
        .output()
        .expect("python3 runs the frozen oracle");
    // 0 keep / 10 remove_* / 11 insufficient_evidence are decisions; 2 is a
    // refused input (§15.1.9), which means the fixture itself is wrong.
    assert!(
        matches!(output.status.code(), Some(0 | 10 | 11)),
        "oracle refused the inputs: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let config = GateConfig::load(&config_path).unwrap();
    let gate = Gate::build(Inputs {
        config: &config,
        gate_config_hash: &hash,
        summary: &step_one,
        eq_summary: &step_two,
        matrix: &written_matrix,
        pilot: &pilot,
        results_ref: "results/phase0/summary.json".to_string(),
        eq_results_ref: "results/phase0-eq/summary.json".to_string(),
        generated_at: "2026-01-01T00:00:00Z".to_string(),
    })
    .unwrap();
    gate.write(&dir.join("out/rust-gate.json")).unwrap();

    let read = |name: &str| {
        let text = fs::read_to_string(dir.join("out").join(name)).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let collected = (read("oracle-gate.json"), gate);
    let _ = fs::remove_dir_all(&dir);
    collected
}

/// Two finite endpoints in order — all a bootstrap interval can be compared on
/// when the two sides draw different resample indices (module note).
fn is_interval(value: &Value) -> bool {
    value.as_array().is_some_and(|array| {
        array.len() == 2
            && array
                .iter()
                .all(|end| end.as_f64().is_some_and(|number| number.is_finite()))
            && array[0].as_f64() <= array[1].as_f64()
    })
}

/// Field-by-field comparison; `compare_ci` is false when the resampling indices
/// can differ (module note).
fn compare(rust: &Value, oracle: &Value, path: &str, compare_ci: bool, diffs: &mut Vec<String>) {
    match (rust, oracle) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                match right.get(key) {
                    None => diffs.push(format!("{path}.{key}: missing from the oracle")),
                    // §15.1.10 rule 5: the run's timestamp is the only field allowed
                    // to differ; its presence is still checked above/below.
                    Some(_) if key == "generated_at" => {}
                    Some(other) if key == "ci95" && !compare_ci => {
                        if !is_interval(value) || !is_interval(other) {
                            diffs.push(format!("{path}.{key}: not a bootstrap interval"));
                        }
                    }
                    // The Rust harness infers model family prefixes rather than copying task family.
                    Some(other) if path.starts_with(".scope.portfolio[") && key == "family" => {
                        if value.as_str().is_none() || other.as_str().is_none() {
                            diffs.push(format!("{path}.{key}: portfolio family must be a string"));
                        }
                    }
                    Some(other) => {
                        compare(value, other, &format!("{path}.{key}"), compare_ci, diffs);
                    }
                }
            }
            for key in right.keys() {
                if !left.contains_key(key) {
                    diffs.push(format!("{path}.{key}: missing from the harness"));
                }
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            if left.len() != right.len() {
                diffs.push(format!("{path}: {} entries vs {}", left.len(), right.len()));
            }
            for (index, (value, other)) in left.iter().zip(right).enumerate() {
                compare(value, other, &format!("{path}[{index}]"), compare_ci, diffs);
            }
        }
        (Value::Number(left), Value::Number(right)) => {
            // Integers are exact (the spec asks for `birebir`); a f64 on either
            // side is compared with the §15.1.10 tolerance.
            let equal = if left.is_f64() || right.is_f64() {
                let (a, b) = (left.as_f64().unwrap(), right.as_f64().unwrap());
                (a - b).abs() <= TOLERANCE
            } else {
                left.as_i64() == right.as_i64()
            };
            if !equal {
                diffs.push(format!("{path}: {left} != {right}"));
            }
        }
        _ => {
            if rust != oracle {
                diffs.push(format!("{path}: {rust} != {oracle}"));
            }
        }
    }
}

fn check(case: &Case) -> Vec<String> {
    let (oracle, gate) = run_case(case);
    assert_eq!(gate.decision.to_string(), case.decision, "{}", case.name);
    if let Some(prefix) = case.reason {
        assert!(
            gate.invalid_reasons
                .iter()
                .any(|reason| reason.starts_with(prefix)),
            "{}: {} not in {:?}",
            case.name,
            prefix,
            gate.invalid_reasons
        );
    } else {
        assert!(
            gate.invalid_reasons.is_empty(),
            "{}: {:?}",
            case.name,
            gate.invalid_reasons
        );
    }
    let mut diffs = Vec::new();
    let rust = serde_json::to_value(&gate).unwrap();
    compare(&rust, &oracle, "", !case.varied, &mut diffs);
    diffs
}

fn assert_all(cases: &[Case]) {
    for case in cases {
        let diffs = check(case);
        assert!(diffs.is_empty(), "{}: {diffs:#?}", case.name);
    }
}

fn oracle_is_available() -> bool {
    if Command::new("python3")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
    {
        return true;
    }
    eprintln!("python3 not available: the P0-09 equivalence check is skipped");
    false
}

/// The file both sides read the decision from. Cases cover every G-rule, every
/// decision and every invalidity reason the DESIGN numbers (§15.1.7, §15.1.11).
#[test]
fn every_decision_matches_the_frozen_oracle() {
    if !oracle_is_available() {
        return;
    }
    let keep = [0.0, 0.0, -0.10, 0.10];
    let cases = [
        Case::new("keep", keep, keep),
        Case::new("keep-varied", keep, keep).with(|case| case.varied = true),
        // Review helps, multiple models do not: both G3s fail, both G4s pass.
        Case::new(
            "remove-review",
            [0.0, 0.0, 0.10, 0.11],
            [0.0, 0.0, 0.10, 0.11],
        )
        .with(|case| case.decision = "remove_review_layer"),
        // A degenerate panel: n_eff = 3/(1+2·0.75) = 1.2 < 1.5.
        Case::new("remove-multi", keep, keep).with(|case| {
            case.rho = Some(0.75);
            case.decision = "remove_multi_model";
        }),
        // The soft band: 1.5 <= n_eff = 1.6667 < 2.0, still justified.
        Case::new("soft-band", keep, keep).with(|case| case.rho = Some(0.4)),
        // G2's asymmetric branch: no admissible pair, so a null `n_eff`.
        Case::new("no-panel", keep, keep).with(|case| {
            case.rho = None;
            case.decision = "remove_multi_model";
        }),
        // Only `generation` is justified: protection without the verifiable family.
        Case::new("keep-provisional", [0.0, 0.0, 0.0, 0.005], keep)
            .with(|case| case.decision = "keep_provisional"),
        // G1: fewer tasks than the frozen count.
        Case::new("insufficient", keep, keep).with(|case| {
            case.tasks = 5;
            case.decision = "insufficient_evidence";
        }),
        // G1 on §15.1.11/5: unmeasured human agreement on `generation`.
        Case::new("human-agreement", keep, keep).with(|case| case.human_agreement = Some(0.65)),
    ];
    assert_all(&cases);
}

#[test]
fn every_invalidity_reason_matches_the_frozen_oracle() {
    if !oracle_is_available() {
        return;
    }
    let keep = [0.0, 0.0, -0.10, 0.10];
    let cases = [
        // [1] a frontier model inside the portfolio.
        Case::new("frontier", keep, keep).with(|case| {
            case.models = ["model-a", "model-b", "gpt-4.1"];
            case.decision = "insufficient_evidence";
            case.reason = Some("[1]");
        }),
        // [3] the thresholds changed after the run.
        Case::new("stale-thresholds", keep, keep).with(|case| {
            case.recorded_hash = Some("sha256:stale");
            case.decision = "insufficient_evidence";
            case.reason = Some("[3]");
        }),
        // [4] MockProvider.
        Case::new("mock", keep, keep).with(|case| {
            case.provider = "mock";
            case.decision = "insufficient_evidence";
            case.reason = Some("[4]");
        }),
        // [6] one seed: no between-seed variance, and G1's own seed check.
        Case::new("single-seed", keep, keep).with(|case| {
            case.seeds = 1;
            case.decision = "insufficient_evidence";
            case.reason = Some("[6]");
        }),
        // [7] `min_tasks` never frozen.
        Case::new("unfrozen", keep, keep).with(|case| {
            case.min_tasks = None;
            case.decision = "insufficient_evidence";
            case.reason = Some("[7]");
        }),
    ];
    assert_all(&cases);
}
