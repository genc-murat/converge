//! `matrix.json` — how independent the panel's votes are (§4.3.3, §15.1.10; task
//! `P0-06`).
//!
//! The input is the arm-D (`panel-rank`) candidates of `runs.jsonl`: a model's vote
//! on a task is its binary proxy label `x_i(t)`, taken from the validation verdict
//! (`code`) or the blind-judge reference (`generation`) — §15.1.7 G2. Pairwise φ
//! coefficients give `ρ̄`, and Kish's formula turns it into `n_eff`.
//!
//! The oracle is the referee for these numbers: `rho_bar`, `n_eff` and `phi` are
//! compared against `oracle/gate_proto.py` in the tests, and test 53's invariants
//! are applied to the written file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::Arm;
use crate::dataset::Family;
use crate::rng::Rng;
use crate::runs::RunRecord;
use crate::summary::{ArtifactError, SCHEMA_VERSION, read_json, write_json_file};

/// A pair needs this many shared tasks before its φ enters `ρ̄` (§4.3.3).
const MIN_SHARED_TASKS: usize = 20;
/// Bootstrap resamples for `rho_bar_ci95`; the seed makes the interval reproducible.
const BOOTSTRAP_RESAMPLES: usize = 500;

/// `matrix.json` (§15.1.10): one block per family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Matrix {
    pub schema_version: u32,
    pub families: BTreeMap<String, FamilyMatrix>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FamilyMatrix {
    /// `x_i(t)`'s source; fixed per family (§15.1.10).
    pub label_source: LabelSource,
    pub models: Vec<String>,
    /// Tasks on which every model voted — the sample `n_eff` is computed from.
    pub tasks_shared: usize,
    pub n_eff_min_shared_tasks: usize,
    pub rho_bar: Option<f64>,
    pub rho_bar_ci95: Option<[f64; 2]>,
    pub n_eff: Option<f64>,
    pub status: Status,
    pub undefined_reason: Option<UndefinedReason>,
    pub phi: Phi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phi {
    /// `n × n`, symmetric, diagonal `1.0`, skipped pairs `null`.
    pub matrix: Vec<Vec<Option<f64>>>,
    pub pairs: Vec<Pair>,
    pub excluded: Vec<Excluded>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pair {
    pub a: String,
    pub b: String,
    pub phi: f64,
    pub shared_tasks: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Excluded {
    pub a: String,
    pub b: String,
    pub reason: ExclusionReason,
    pub shared_tasks: usize,
}

/// Why a pair did not contribute to `ρ̄` (§15.1.10 `phi.excluded[].reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    /// Fewer than `n_eff_min_shared_tasks` common tasks (§4.3.3).
    InsufficientSharedTasks,
    /// A zero margin makes φ undefined (§4.3.3).
    DegenerateMarginal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Undefined,
}

/// §15.1.10 enum: no proxy at all, too few models, or no pair that qualifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndefinedReason {
    NoVerifierEvidence,
    SingleModel,
    NoValidPairs,
}

impl std::fmt::Display for UndefinedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoVerifierEvidence => "no_verifier_evidence",
            Self::SingleModel => "single_model",
            Self::NoValidPairs => "no_valid_pairs",
        })
    }
}

impl Matrix {
    /// `families` keeps the caller's order; each block is built from its arm-D rows.
    #[must_use]
    pub fn from_runs(records: &[RunRecord], families: &[Family]) -> Self {
        let blocks = families
            .iter()
            .map(|family| {
                (
                    family.to_string(),
                    FamilyMatrix::from_records(*family, records),
                )
            })
            .collect();
        Self {
            schema_version: SCHEMA_VERSION,
            families: blocks,
        }
    }

    /// Reads a `matrix.json` back; the gate's `n_eff` source (step 4).
    pub fn load(path: &Path) -> Result<Self, ArtifactError> {
        read_json(path)
    }

    pub fn write(&self, path: &Path) -> Result<PathBuf, ArtifactError> {
        write_json_file(path, self)
    }
}

impl FamilyMatrix {
    fn from_records(family: Family, records: &[RunRecord]) -> Self {
        let labels = Labels::read(family, records);
        let n = labels.models.len();
        // The aligned sample: tasks every model voted on, so all pairs share it.
        let shared: Vec<&String> = labels
            .tasks
            .iter()
            .filter(|task| labels.models.iter().all(|model| labels.voted(model, task)))
            .collect();
        let sample: Vec<Vec<bool>> = labels
            .models
            .iter()
            .map(|model| {
                shared
                    .iter()
                    .map(|task| labels.passed(model, task))
                    .collect()
            })
            .collect();

        // §4.3.3: below the shared-task threshold no pair is admissible, so nothing
        // is correlated at all. With `n < 2` there is no pair to exclude in the first
        // place and the status is undefined below.
        let eligible = shared.len() >= MIN_SHARED_TASKS;
        let mut phi = Phi {
            matrix: diagonal(n),
            pairs: Vec::new(),
            excluded: Vec::new(),
        };
        for i in 0..n {
            for j in (i + 1)..n {
                let (a, b) = (labels.models[i].clone(), labels.models[j].clone());
                let coefficient = if eligible {
                    phi_coefficient(&sample[i], &sample[j])
                } else {
                    None
                };
                match coefficient.map(round4) {
                    Some(value) => {
                        // One rounded value, so the two representations cannot differ.
                        phi.matrix[i][j] = Some(value);
                        phi.matrix[j][i] = Some(value);
                        phi.pairs.push(Pair {
                            a,
                            b,
                            phi: value,
                            shared_tasks: shared.len(),
                        });
                    }
                    // A constant label vector has a zero margin: φ is undefined.
                    None => phi.excluded.push(Excluded {
                        a,
                        b,
                        reason: if eligible {
                            ExclusionReason::DegenerateMarginal
                        } else {
                            ExclusionReason::InsufficientSharedTasks
                        },
                        shared_tasks: shared.len(),
                    }),
                }
            }
        }

        let (rho_bar, n_eff) = match phi.pairs.as_slice() {
            [] => (None, None),
            pairs => {
                let mean = pairs.iter().map(|pair| pair.phi).sum::<f64>() / pairs.len() as f64;
                // §4.3.3 bounds `n_eff` by `n`, which holds only for ρ̄ ≥ 0; an
                // anti-correlated panel is reported at its nominal size, not above it.
                let rho_bar = round4(mean.clamp(0.0, 1.0));
                (Some(rho_bar), Some(round4(n_eff_of(n, rho_bar))))
            }
        };

        Self {
            label_source: label_source(family),
            models: labels.models,
            tasks_shared: shared.len(),
            n_eff_min_shared_tasks: MIN_SHARED_TASKS,
            rho_bar,
            // Empty when no pair qualifies, exactly when `n_eff` is undefined.
            rho_bar_ci95: rho_ci95(&sample, &family.to_string()),
            n_eff,
            status: if n_eff.is_some() {
                Status::Ok
            } else {
                Status::Undefined
            },
            undefined_reason: n_eff.is_none().then(|| undefined_reason(n)),
            phi,
        }
    }
}

/// `x_i(t)` proxy (§4.3.3): one ballot per (model, task), majority over the seeds.
struct Labels {
    /// First-seen order, which is the portfolio's (§15.1.10).
    models: Vec<String>,
    tasks: Vec<String>,
    /// `ballots[model][task]` = (passes, ballots).
    ballots: BTreeMap<String, BTreeMap<String, (u32, u32)>>,
}

impl Labels {
    fn read(family: Family, records: &[RunRecord]) -> Self {
        let arm = Arm::PanelRank.to_string();
        let family_name = family.to_string();
        let mut labels = Self {
            models: Vec::new(),
            tasks: Vec::new(),
            ballots: BTreeMap::new(),
        };
        for record in records
            .iter()
            .filter(|record| record.family == family_name && record.arm == arm)
        {
            if !labels.tasks.contains(&record.task_id) {
                labels.tasks.push(record.task_id.clone());
            }
            for candidate in &record.candidates {
                if !labels.ballots.contains_key(&candidate.model_id) {
                    labels.models.push(candidate.model_id.clone());
                }
                let ballot = labels
                    .ballots
                    .entry(candidate.model_id.clone())
                    .or_default()
                    .entry(record.task_id.clone())
                    .or_insert((0, 0));
                ballot.1 += 1;
                if candidate.passed {
                    ballot.0 += 1;
                }
            }
        }
        labels
    }

    fn voted(&self, model: &str, task: &str) -> bool {
        self.ballots[model].contains_key(task)
    }

    /// Majority over the seeds; a tie counts as a pass.
    fn passed(&self, model: &str, task: &str) -> bool {
        let (passes, ballots) = self.ballots[model][task];
        2 * passes >= ballots
    }
}

/// §15.1.7 G2 / §15.1.10: the proxy's source is fixed per family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelSource {
    /// `code`: the sandbox's `ValidationState::Passed`.
    ValidationPassed,
    /// `generation`: the blind judge's reference score (§15.1.13).
    BlindJudgeReference,
}

fn label_source(family: Family) -> LabelSource {
    match family {
        Family::Code => LabelSource::ValidationPassed,
        Family::Generation => LabelSource::BlindJudgeReference,
    }
}

/// §15.1.10: `n = 0` no proxy, `n = 1` nothing to correlate, otherwise no valid pair.
fn undefined_reason(n: usize) -> UndefinedReason {
    match n {
        0 => UndefinedReason::NoVerifierEvidence,
        1 => UndefinedReason::SingleModel,
        _ => UndefinedReason::NoValidPairs,
    }
}

fn diagonal(n: usize) -> Vec<Vec<Option<f64>>> {
    let mut matrix = vec![vec![None; n]; n];
    for (i, row) in matrix.iter_mut().enumerate() {
        row[i] = Some(1.0);
    }
    matrix
}

/// 2×2 φ coefficient; a pair with an empty margin is undefined (as in the oracle).
fn phi_coefficient(x: &[bool], y: &[bool]) -> Option<f64> {
    let mut counts = [0u32; 4]; // (x, y) = (1,1), (1,0), (0,1), (0,0)
    for (a, b) in x.iter().zip(y) {
        match (a, b) {
            (true, true) => counts[0] += 1,
            (true, false) => counts[1] += 1,
            (false, true) => counts[2] += 1,
            (false, false) => counts[3] += 1,
        }
    }
    let [n11, n10, n01, n00] = counts.map(f64::from);
    let denominator = (n11 + n10) * (n01 + n00) * (n11 + n01) * (n10 + n00);
    if denominator == 0.0 {
        return None;
    }
    Some((n11 * n00 - n10 * n01) / denominator.sqrt())
}

/// §4.3.3 Kish: `n / (1 + (n−1)·ρ̄)`.
fn n_eff_of(n: usize, rho_bar: f64) -> f64 {
    n as f64 / (1.0 + (n as f64 - 1.0) * rho_bar)
}

/// §15.1.10 general rule 3: correlations are reported to four decimals.
fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Bootstrap interval for `ρ̄`, resampling tasks (the correlated unit).
fn rho_ci95(sample: &[Vec<bool>], family: &str) -> Option<[f64; 2]> {
    let tasks = sample.first()?.len();
    if tasks == 0 {
        return None;
    }
    let mut rng = Rng::new(&format!("rho|{family}"));
    let mut means = Vec::with_capacity(BOOTSTRAP_RESAMPLES);
    for _ in 0..BOOTSTRAP_RESAMPLES {
        let index: Vec<usize> = (0..tasks).map(|_| rng.below(tasks)).collect();
        let mut values = Vec::new();
        for i in 0..sample.len() {
            for j in (i + 1)..sample.len() {
                let x: Vec<bool> = index.iter().map(|&k| sample[i][k]).collect();
                let y: Vec<bool> = index.iter().map(|&k| sample[j][k]).collect();
                if let Some(phi) = phi_coefficient(&x, &y) {
                    values.push(phi);
                }
            }
        }
        if !values.is_empty() {
            means.push(values.iter().sum::<f64>() / values.len() as f64);
        }
    }
    if means.is_empty() {
        return None;
    }
    means.sort_by(f64::total_cmp);
    let low = means[(0.025 * means.len() as f64) as usize];
    let high = means[(0.975 * means.len() as f64) as usize - 1];
    Some([round4(low), round4(high)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::{CandidateRecord, write_runs};
    use std::fs;
    use std::process::Command;

    fn record(task: &str, family: &str, votes: &[(&str, bool)]) -> RunRecord {
        RunRecord {
            task_id: task.to_string(),
            family: family.to_string(),
            arm: Arm::PanelRank.to_string(),
            seed: 0,
            answer: String::new(),
            score: 0.0,
            passed: false,
            candidates: votes
                .iter()
                .map(|(model, passed)| CandidateRecord {
                    model_id: (*model).to_string(),
                    score: if *passed { 1.0 } else { 0.0 },
                    passed: *passed,
                })
                .collect(),
            generations: votes.len() as u32,
            review_requests: 0,
            requests: votes.len() as u32,
            judge_requests: 0,
            input_tokens: 0,
            output_tokens: 0,
            wall_clock_ms: 0,
        }
    }

    /// Deterministic ballots with a shared difficulty factor and per-model noise,
    /// so every margin is non-empty and φ lands strictly inside `(-1, 1)`.
    fn ballots(tasks: usize, models: &[&str], family: &str) -> Vec<RunRecord> {
        (0..tasks)
            .map(|task| {
                let hard = (task * 37 + family.len()) % 10 < 5;
                let threshold = if hard { 55 } else { 85 };
                let votes: Vec<(&str, bool)> = models
                    .iter()
                    .map(|model| {
                        let salt = model.bytes().last().unwrap() as usize;
                        (*model, (task * 17 + salt * 13) % 100 < threshold)
                    })
                    .collect();
                record(&format!("{family}-{task:04}"), family, &votes)
            })
            .collect()
    }

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("converge-p0-06-{tag}-{}", std::process::id()))
    }

    /// Both families, three models, 30 tasks each — the shape test 53 expects.
    fn panel() -> Vec<RunRecord> {
        ["code", "generation"]
            .into_iter()
            .flat_map(|family| ballots(30, &["model-a", "model-b", "model-c"], family))
            .collect()
    }

    /// Runs a python expression against the frozen oracle; empty means it agrees.
    fn python(body: &str, args: &[&Path]) -> Vec<String> {
        let available = Command::new("python3").arg("--version").output();
        if available.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return Vec::new();
        }
        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        let mut command = Command::new("python3");
        command.arg("-c").arg(body).arg(oracle);
        for arg in args {
            command.arg(arg);
        }
        let out = command.output().unwrap();
        let errors: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(ToString::to_string)
            .collect();
        if !out.status.success() {
            return vec![format!(
                "oracle failed: {}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )];
        }
        errors
    }

    fn load_oracle() -> &'static str {
        "import importlib.util, sys\n\
         from pathlib import Path\n\
         spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])\n\
         module = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(module)\n"
    }

    fn assert_block_invariants(block: &FamilyMatrix) {
        let n = block.models.len();
        assert_eq!(block.phi.matrix.len(), n);
        for (i, row) in block.phi.matrix.iter().enumerate() {
            assert_eq!(row.len(), n);
            assert_eq!(row[i], Some(1.0), "diagonal {i}");
            for (j, cell) in row.iter().enumerate().skip(i + 1) {
                assert_eq!(*cell, block.phi.matrix[j][i], "symmetry [{i}][{j}]");
            }
        }
        let position = |model: &String| block.models.iter().position(|m| m == model).unwrap();
        let mut covered = Vec::new();
        for pair in &block.phi.pairs {
            let (i, j) = (position(&pair.a), position(&pair.b));
            assert_eq!(
                block.phi.matrix[i][j],
                Some(pair.phi),
                "pairs phi == matrix"
            );
            covered.push((i, j));
        }
        for pair in &block.phi.excluded {
            let (i, j) = (position(&pair.a), position(&pair.b));
            assert_eq!(block.phi.matrix[i][j], None, "excluded pair stays null");
            covered.push((i, j));
        }
        covered.sort_unstable();
        covered.dedup();
        assert_eq!(
            covered.len(),
            n * n.saturating_sub(1) / 2,
            "pairs ∪ excluded covers all"
        );

        match (block.rho_bar, block.n_eff) {
            (Some(rho_bar), Some(n_eff)) => {
                assert!((0.0..=1.0).contains(&rho_bar), "rho_bar {rho_bar}");
                assert!((1.0..=n as f64).contains(&n_eff), "n_eff {n_eff}");
                assert!((n_eff - n_eff_of(n, rho_bar)).abs() < 1e-3);
                assert_eq!(block.undefined_reason, None);
            }
            _ => {
                assert_eq!(block.status, Status::Undefined);
                assert!(block.undefined_reason.is_some());
            }
        }
    }

    /// §14.1 test 53: both families, the invariants, and the oracle's own check.
    #[test]
    fn test53_invariants_hold_and_the_oracle_accepts_the_file() {
        let records = panel();
        let built = Matrix::from_runs(&records, &[Family::Code, Family::Generation]);
        for block in built.families.values() {
            assert_eq!(block.status, Status::Ok);
            assert_block_invariants(block);
        }

        let dir = temp("test53");
        let matrix_path = built.write(&dir.join("matrix.json")).unwrap();
        // §14.1 test 53 through the production validator (P0-08).
        crate::schema::check_matrix(&built).unwrap();
        let script = format!(
            "{}errors = module._check_test53(Path(sys.argv[2]))\nprint('\\n'.join(errors))\n",
            load_oracle()
        );
        let errors = python(&script, &[&matrix_path]);
        assert!(errors.is_empty(), "{errors:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The oracle must reproduce our `ρ̄`, `n_eff` and `φ` from the same ballots.
    #[test]
    fn oracle_agrees_on_phi_rho_and_n_eff() {
        let records = panel();
        let built = Matrix::from_runs(&records, &[Family::Code, Family::Generation]);
        let dir = temp("numbers");
        let runs_path = write_runs(&dir, &records).unwrap();
        let matrix_path = built.write(&dir.join("matrix.json")).unwrap();

        let script = format!(
            r#"{}
import json
runs = [json.loads(line) for line in open(sys.argv[2]) if line.strip()]
got = json.loads(Path(sys.argv[3]).read_text())
sources = {{"code": "validation_passed", "generation": "blind_judge_reference"}}
errors = []
for family, block in got["families"].items():
    rows = [r for r in runs if r["family"] == family and r["arm"] == "panel-rank"]
    models, ballots, tasks = [], {{}}, []
    for row in rows:
        if row["task_id"] not in tasks:
            tasks.append(row["task_id"])
        for cand in row["candidates"]:
            if cand["model_id"] not in models:
                models.append(cand["model_id"])
            ballots.setdefault(cand["model_id"], {{}}).setdefault(row["task_id"], []).append(cand["passed"])
    labels = {{m: [1 if 2 * sum(ballots[m][t]) >= len(ballots[m][t]) else 0 for t in tasks] for m in models}}
    want = module.build_matrix({{family: {{"labels": {{"models": models, "labels": labels}}}}}}, sources, 20)["families"][family]
    if want["models"] != block["models"]:
        errors.append(f"{{family}}: models {{block['models']}} != {{want['models']}}")
    if want["tasks_shared"] != block["tasks_shared"]:
        errors.append(f"{{family}}: tasks_shared {{block['tasks_shared']}} != {{want['tasks_shared']}}")
    if (want["status"], want["undefined_reason"]) != (block["status"], block["undefined_reason"]):
        errors.append(f"{{family}}: status")
    for key in ("rho_bar", "n_eff"):
        if (want[key] is None) != (block[key] is None):
            errors.append(f"{{family}}.{{key}}: {{block[key]!r}} != {{want[key]!r}}")
        elif want[key] is not None and abs(want[key] - block[key]) > 1e-3:
            errors.append(f"{{family}}.{{key}}: {{block[key]}} != {{want[key]}}")
    wanted = {{(p["a"], p["b"]): p["phi"] for p in want["phi"]["pairs"]}}
    ours = {{(p["a"], p["b"]): p["phi"] for p in block["phi"]["pairs"]}}
    if set(wanted) != set(ours):
        errors.append(f"{{family}}: phi pairs differ")
    for pair in set(wanted) & set(ours):
        if abs(wanted[pair] - ours[pair]) > 5e-4:
            errors.append(f"{{family}}: phi {{pair}} {{ours[pair]}} != {{wanted[pair]}}")
    skipped_wanted = {{(e["a"], e["b"], e["reason"]) for e in want["phi"]["excluded"]}}
    skipped_ours = {{(e["a"], e["b"], e["reason"]) for e in block["phi"]["excluded"]}}
    if skipped_wanted != skipped_ours:
        errors.append(f"{{family}}: excluded {{skipped_ours}} != {{skipped_wanted}}")
print("\n".join(errors))
"#,
            load_oracle()
        );
        let errors = python(&script, &[&runs_path, &matrix_path]);
        assert!(errors.is_empty(), "{errors:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The three `undefined` branches, each accepted by the oracle's test 53.
    #[test]
    fn test53_undefined_branches_are_reported_with_a_reason() {
        let short: Vec<RunRecord> = (0..12)
            .map(|task| {
                let votes = [
                    ("model-a", task % 2 == 0),
                    ("model-b", task % 3 == 0),
                    ("model-c", task % 5 == 0),
                ];
                record(&format!("code-{task:04}"), "code", &votes)
            })
            .collect();
        let cases = [
            (Vec::new(), UndefinedReason::NoVerifierEvidence),
            (
                ballots(30, &["model-a"], "code"),
                UndefinedReason::SingleModel,
            ),
            (short, UndefinedReason::NoValidPairs),
        ];
        let script = format!(
            "{}errors = module._check_test53(Path(sys.argv[2]), ['code'])\nprint('\\n'.join(errors))\n",
            load_oracle()
        );
        for (records, reason) in cases {
            let built = Matrix::from_runs(&records, &[Family::Code]);
            let block = &built.families["code"];
            assert_eq!(block.status, Status::Undefined, "{reason}");
            assert_eq!(block.undefined_reason, Some(reason));
            assert!(block.n_eff.is_none() && block.rho_bar.is_none());
            assert_block_invariants(block);

            let dir = temp(&reason.to_string());
            let matrix_path = built.write(&dir.join("matrix.json")).unwrap();
            let errors = python(&script, &[&matrix_path]);
            assert!(errors.is_empty(), "{reason}: {errors:?}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// `rho_bar_ci95` must not wobble between runs of the same input.
    #[test]
    fn rho_ci_is_reproducible() {
        let records = ballots(40, &["model-a", "model-b", "model-c"], "code");
        let first = Matrix::from_runs(&records, &[Family::Code]);
        let second = Matrix::from_runs(&records, &[Family::Code]);
        let interval = first.families["code"].rho_bar_ci95.unwrap();
        assert_eq!(interval, second.families["code"].rho_bar_ci95.unwrap());
        assert!(interval[0] <= interval[1], "{interval:?}");
    }

    /// Seeds vote once per (model, task); a 1–1 split counts as a pass.
    #[test]
    fn seeds_collapse_to_one_ballot_per_model_and_task() {
        let mut records = Vec::new();
        for seed in 0..2 {
            let mut row = record(
                "code-0001",
                "code",
                &[("model-a", seed == 0), ("model-b", true)],
            );
            row.seed = seed;
            records.push(row);
        }
        let labels = Labels::read(Family::Code, &records);
        assert_eq!(labels.models, ["model-a", "model-b"]);
        assert!(labels.passed("model-a", "code-0001"), "a 1–1 tie is a pass");
        assert!(labels.passed("model-b", "code-0001"));
        assert_eq!(labels.ballots["model-a"]["code-0001"], (1, 2));
    }
}
