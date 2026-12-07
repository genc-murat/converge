//! `runs.jsonl` (one record per task × seed × arm) and `pilot.json`
//! (§15.1.5, §15.1.10; task `P0-04`).
//!
//! `runs.jsonl` is the **single** record format the later steps read: `matrix`
//! takes arm D's per-candidate labels from `candidates[]`, and the pilot takes
//! the selected `score` of arms A and D from the same rows. One row per pair run
//! with one nested list of candidate outcomes — no second file, no second shape.
//!
//! The pilot measures the two inputs of §15.1.5 and nothing else: `sigma_d` is
//! the task-level standard deviation (n−1) of the matched **D−A** difference, and
//! `pi_d` is the discordant share of the same contrast in binary form. It takes
//! no decision: `min_tasks_suggested` and `mde_pp_at_suggested` are the power
//! plan's first numbers, with the constants of §15.1.5; freezing them from
//! `phase0.gate.toml` is P0-05's job.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::arms::{Candidate, PairRun};
use crate::cli::Arm;
use crate::dataset::{Family, Phase0Task};
use crate::power::GateConfig;
use crate::summary::{
    ArtifactError, SCHEMA_VERSION, TaskScorer, ensure_dir, io_error, passed, read_json, write_json,
};

/// One candidate's outcome inside a pair run — the input `matrix.json` correlates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateRecord {
    pub model_id: String,
    pub score: f64,
    pub passed: bool,
}

/// One task × seed × arm row of `runs.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub task_id: String,
    pub family: String,
    pub arm: String,
    pub seed: u64,
    pub answer: String,
    /// Stepped score of the selected answer, unrounded (§15.1.10).
    pub score: f64,
    pub passed: bool,
    pub candidates: Vec<CandidateRecord>,
    /// Counts as recorded in `cost.json`, kept per pair so `matrix`/pilot need
    /// no second pass over the arms.
    pub generations: u32,
    pub review_requests: u32,
    /// The arm's own logical requests: `generations + review_requests`.
    pub requests: u32,
    /// Calls the blind judge made for this pair (§15.1.13): run-level labelling,
    /// kept out of `requests` so §15.1.3's planned `budget` stays the arm's work.
    pub judge_requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub wall_clock_ms: u64,
}

impl RunRecord {
    /// Scores the selected answer **and** every candidate with the same scorer,
    /// so `score`/`passed` and `candidates[]` cannot come from different rules.
    pub fn new(
        task: &Phase0Task,
        arm: Arm,
        seed: u64,
        pair: &PairRun,
        scorer: &dyn TaskScorer,
        wall_clock_ms: u64,
    ) -> Self {
        let score = scorer.score(task, &pair.answer);
        let candidates = pair
            .candidates
            .iter()
            .map(|candidate: &Candidate| {
                let score = scorer.score(task, &candidate.content);
                CandidateRecord {
                    model_id: candidate.model_id.clone(),
                    score,
                    passed: passed(score),
                }
            })
            .collect();
        Self {
            task_id: task.task_id.clone(),
            family: task.family.to_string(),
            arm: arm.to_string(),
            seed,
            answer: pair.answer.clone(),
            score,
            passed: passed(score),
            candidates,
            generations: pair.generations,
            review_requests: pair.review_requests,
            requests: pair.requests(),
            judge_requests: 0,
            input_tokens: pair.input_tokens,
            output_tokens: pair.output_tokens,
            wall_clock_ms,
        }
    }

    /// Generation rows: the blind judge scored every candidate and the selected
    /// answer, and `x_i(t) = j_i ≥ j_ref` is the proxy label (§15.1.13). `score`
    /// stays the stepped score of the answer, so `accuracy` keeps its §15.1.4
    /// meaning; the label lives on `candidates[]`, where `matrix.json` reads it.
    #[must_use]
    pub fn judged(
        task: &Phase0Task,
        arm: Arm,
        seed: u64,
        pair: &PairRun,
        scored: &crate::judge::ScoredPair,
        wall_clock_ms: u64,
    ) -> Self {
        let candidates = pair
            .candidates
            .iter()
            .zip(&scored.candidates)
            .map(|(candidate, score)| CandidateRecord {
                model_id: candidate.model_id.clone(),
                score: *score,
                passed: *score >= scored.reference,
            })
            .collect();
        Self {
            task_id: task.task_id.clone(),
            family: task.family.to_string(),
            arm: arm.to_string(),
            seed,
            answer: pair.answer.clone(),
            score: scored.answer,
            passed: passed(scored.answer),
            candidates,
            generations: pair.generations,
            review_requests: pair.review_requests,
            requests: pair.requests(),
            judge_requests: scored.requests,
            input_tokens: pair.input_tokens,
            output_tokens: pair.output_tokens,
            wall_clock_ms,
        }
    }
}

/// Appends one completed `RunRecord` line to `runs.jsonl` and flushes immediately.
pub fn append_run(dir: &Path, record: &RunRecord) -> Result<(), ArtifactError> {
    ensure_dir(dir)?;
    let path = dir.join("runs.jsonl");
    let mut out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|source| io_error(&path, source))?;
    let line = serde_json::to_string(record).map_err(ArtifactError::Json)?;
    writeln!(out, "{line}").map_err(|source| io_error(&path, source))?;
    out.flush().map_err(|source| io_error(&path, source))?;
    Ok(())
}

/// Writes `runs.jsonl`: one JSON object per line, in run order.
pub fn write_runs(dir: &Path, records: &[RunRecord]) -> Result<PathBuf, ArtifactError> {
    ensure_dir(dir)?;
    let path = dir.join("runs.jsonl");
    let mut out = BufWriter::new(File::create(&path).map_err(|source| io_error(&path, source))?);
    for record in records {
        let line = serde_json::to_string(record).map_err(ArtifactError::Json)?;
        writeln!(out, "{line}").map_err(|source| io_error(&path, source))?;
    }
    out.flush().map_err(|source| io_error(&path, source))?;
    Ok(path)
}

/// Reads `runs.jsonl` back: one record per line, the shape `matrix` and the gate share.
pub fn read_runs(path: &Path) -> Result<Vec<RunRecord>, ArtifactError> {
    let text = fs::read_to_string(path).map_err(|source| io_error(path, source))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(ArtifactError::Json))
        .collect()
}

/// `pilot.json` (§15.1.10): the pilot's two ends and the power inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pilot {
    pub schema_version: u32,
    pub family: String,
    pub tasks: usize,
    pub seeds: u32,
    pub sigma_d: f64,
    pub pi_d: f64,
    /// Fixed by §15.1.10: the pilot contrasts `single-best-of-n` with `panel-rank`.
    pub arms: [String; 2],
    pub min_tasks_suggested: u32,
    pub mde_pp_at_suggested: f64,
}

impl Pilot {
    /// Task-level scores are the seed average; the contrast is D−A (§15.1.5).
    pub fn from_records(
        family: Family,
        seeds: u32,
        records: &[RunRecord],
        config: &GateConfig,
    ) -> Result<Self, ArtifactError> {
        let arms = [Arm::SingleBestOfN, Arm::PanelRank];
        let names = [arms[0].to_string(), arms[1].to_string()];
        let family_name = family.to_string();

        // task_id → (sum, count) per arm, over this family's rows only.
        let mut sums: BTreeMap<&str, [(f64, u32); 2]> = BTreeMap::new();
        let mut seen = [false; 2];
        for record in records.iter().filter(|record| record.family == family_name) {
            let index = if record.arm == names[0] {
                0
            } else if record.arm == names[1] {
                1
            } else {
                continue;
            };
            seen[index] = true;
            let entry = sums.entry(record.task_id.as_str()).or_default();
            entry[index].0 += record.score;
            entry[index].1 += 1;
        }
        for (index, arm) in arms.iter().enumerate() {
            if !seen[index] {
                return Err(ArtifactError::MissingArm {
                    artifact: "pilot.json",
                    arm: arm.to_string(),
                });
            }
        }

        let paired: Vec<(f64, f64)> = sums
            .values()
            .filter(|[single, panel]| single.1 > 0 && panel.1 > 0)
            .map(|[single, panel]| (panel.0 / f64::from(panel.1), single.0 / f64::from(single.1)))
            .collect();
        if paired.len() < 2 {
            return Err(ArtifactError::TooFewTasks {
                family: family.to_string(),
                got: paired.len(),
            });
        }

        let diffs: Vec<f64> = paired
            .iter()
            .map(|(panel, single)| panel - single)
            .collect();
        let discordant = paired
            .iter()
            .filter(|(panel, single)| passed(*panel) != passed(*single))
            .count();
        let sigma_d = sample_sd(&diffs);
        // A degenerate pilot must not be written: `min_tasks` would be zero,
        // which the schema (and the power plan) cannot express.
        if sigma_d == 0.0 {
            return Err(ArtifactError::ZeroVariance {
                family: family.to_string(),
            });
        }
        // The plan's numbers come from `phase0.gate.toml`, never from here.
        let plan = config.plan(sigma_d)?;

        Ok(Self {
            schema_version: SCHEMA_VERSION,
            family: family.to_string(),
            tasks: paired.len(),
            seeds,
            sigma_d,
            pi_d: discordant as f64 / paired.len() as f64,
            arms: names,
            min_tasks_suggested: plan.min_tasks_computed,
            mde_pp_at_suggested: plan.mde_pp,
        })
    }

    pub fn write(&self, dir: &Path, name: &str) -> Result<PathBuf, ArtifactError> {
        write_json(dir, name, self)
    }

    /// Reads a `pilot.json` back, e.g. for `benchmark gate --dry-run` (step 0b).
    pub fn load(path: &Path) -> Result<Self, ArtifactError> {
        read_json(path)
    }
}

/// Sample standard deviation (n−1), matching the oracle's `sd`; `0.0` below two.
fn sample_sd(values: &[f64]) -> f64 {
    let n = values.len();
    if n < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    variance.sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arms::Candidate;
    use crate::dataset::{DatasetTaskType, Family};
    use crate::judge::ScoredPair;
    use std::process::Command;

    fn record(task_id: &str, arm: Arm, seed: u64, score: f64) -> RunRecord {
        RunRecord {
            task_id: task_id.to_string(),
            family: "code".to_string(),
            arm: arm.to_string(),
            seed,
            answer: format!("answer for {task_id}"),
            score,
            passed: passed(score),
            candidates: vec![CandidateRecord {
                model_id: "mock-1".to_string(),
                score,
                passed: passed(score),
            }],
            generations: 6,
            review_requests: 0,
            requests: 6,
            judge_requests: 0,
            input_tokens: 126,
            output_tokens: 63,
            wall_clock_ms: 1,
        }
    }

    #[test]
    fn a_judged_row_reports_judge_requests_apart_from_the_arm() {
        // §15.1.13/§15.1.3: judge calls are labelled separately, so the arm's own
        // `requests` — and the planned `budget` equalized across arms — stay put.
        let task = Phase0Task {
            task_id: "gen-0001".to_string(),
            family: Family::Generation,
            task_type: DatasetTaskType::Generation,
            prompt: "Summarize.".to_string(),
            constraints: Vec::new(),
            expected_output: None,
            code: None,
        };
        let pair = PairRun {
            answer: "b".to_string(),
            candidates: vec![Candidate {
                model_id: "mock-1".to_string(),
                content: "a".to_string(),
            }],
            generations: 2,
            review_requests: 1,
            input_tokens: 10,
            output_tokens: 5,
        };
        let scored = ScoredPair {
            candidates: vec![0.4],
            reference: 0.5,
            answer: 0.7,
            requests: 2,
        };
        let record = RunRecord::judged(&task, Arm::PanelRank, 0, &pair, &scored, 3);
        assert_eq!(record.requests, pair.requests());
        assert_eq!(record.judge_requests, 2);
        // The field reaches `runs.jsonl` under its own name.
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"judge_requests\":2"), "{json}");
        // `passed` stays the stepped §15.1.4 label for the answer; the judge's
        // proxy label is the candidate one (`0.4 < 0.5` → false).
        assert!(!record.candidates[0].passed);
        assert!(!record.passed);
        assert_eq!(record.score, 0.7);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("converge-p0-04-{tag}-{}", std::process::id()))
    }

    /// One line per record, and the line carries the whole record back.
    #[test]
    fn runs_jsonl_round_trips_one_line_per_pair() {
        let dir = temp_dir("jsonl");
        let records: Vec<RunRecord> = (0..2)
            .flat_map(|seed| {
                [
                    record("code-0001", Arm::SingleBestOfN, seed, 1.0),
                    record("code-0001", Arm::PanelRank, seed, 0.5),
                ]
            })
            .collect();
        let path = write_runs(&dir, &records).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), records.len());
        for (line, expected) in lines.iter().zip(&records) {
            let parsed: RunRecord = serde_json::from_str(line).unwrap();
            assert_eq!(&parsed, expected);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pilot_uses_the_matched_d_minus_a_difference() {
        // Seeds are averaged per task, then D−A is taken per task (§15.1.5).
        let records = vec![
            record("code-0001", Arm::SingleBestOfN, 0, 1.0),
            record("code-0001", Arm::SingleBestOfN, 1, 0.0),
            record("code-0001", Arm::PanelRank, 0, 1.0),
            record("code-0001", Arm::PanelRank, 1, 1.0),
            record("code-0002", Arm::SingleBestOfN, 0, 0.0),
            record("code-0002", Arm::SingleBestOfN, 1, 0.0),
            record("code-0002", Arm::PanelRank, 0, 0.0),
            record("code-0002", Arm::PanelRank, 1, 0.0),
            record("code-0003", Arm::SingleBestOfN, 0, 1.0),
            record("code-0003", Arm::SingleBestOfN, 1, 1.0),
            record("code-0003", Arm::PanelRank, 0, 0.0),
            record("code-0003", Arm::PanelRank, 1, 0.0),
        ];
        let pilot = Pilot::from_records(Family::Code, 2, &records, &GateConfig::default()).unwrap();

        assert_eq!(pilot.tasks, 3);
        assert_eq!(pilot.arms, ["single-best-of-n", "panel-rank"]);
        // Task-level: A = [0.5, 0.0, 1.0], D = [1.0, 0.0, 0.0] → diffs D−A.
        let diffs = [1.0 - 0.5, 0.0 - 0.0, 0.0 - 1.0];
        assert!((pilot.sigma_d - sample_sd(&diffs)).abs() < 1e-12);
        // Discordant tasks: 1 (A fail/D pass) and 3 (A pass/D fail) → 2/3.
        assert!((pilot.pi_d - 2.0 / 3.0).abs() < 1e-12);
        assert!(pilot.min_tasks_suggested >= 1);
        assert!(pilot.mde_pp_at_suggested > 0.0);
        // The pilot schema through the production validator (P0-08).
        crate::schema::check_pilot(&pilot).unwrap();
    }

    #[test]
    fn pilot_refuses_a_missing_arm_or_a_single_task() {
        let only_single = vec![
            record("code-0001", Arm::SingleBestOfN, 0, 1.0),
            record("code-0002", Arm::SingleBestOfN, 0, 1.0),
        ];
        let err =
            Pilot::from_records(Family::Code, 1, &only_single, &GateConfig::default()).unwrap_err();
        assert!(err.to_string().contains("panel-rank"), "{err}");

        let one_task = vec![
            record("code-0001", Arm::SingleBestOfN, 0, 1.0),
            record("code-0001", Arm::PanelRank, 0, 1.0),
        ];
        let err =
            Pilot::from_records(Family::Code, 1, &one_task, &GateConfig::default()).unwrap_err();
        assert!(err.to_string().contains("at least 2"), "{err}");
    }

    /// Identical arms give σ̂_d = 0: the pilot must refuse rather than emit 0.
    #[test]
    fn pilot_refuses_a_zero_variance_contrast() {
        let records = vec![
            record("code-0001", Arm::SingleBestOfN, 0, 1.0),
            record("code-0001", Arm::PanelRank, 0, 1.0),
            record("code-0002", Arm::SingleBestOfN, 0, 1.0),
            record("code-0002", Arm::PanelRank, 0, 1.0),
        ];
        let err =
            Pilot::from_records(Family::Code, 1, &records, &GateConfig::default()).unwrap_err();
        assert!(err.to_string().contains("zero variance"), "{err}");
    }

    /// The frozen oracle must accept the pilot we write (§15.1.10 `_check_pilot`).
    #[test]
    fn oracle_accepts_the_written_pilot() {
        let python = Command::new("python3").arg("--version").output();
        if python.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return;
        }

        let records = vec![
            record("code-0001", Arm::SingleBestOfN, 0, 1.0),
            record("code-0001", Arm::PanelRank, 0, 1.0),
            record("code-0002", Arm::SingleBestOfN, 0, 0.0),
            record("code-0002", Arm::PanelRank, 0, 1.0),
        ];
        let pilot = Pilot::from_records(Family::Code, 1, &records, &GateConfig::default()).unwrap();
        let dir = temp_dir("pilot");
        let path = pilot.write(&dir, "pilot.json").unwrap();

        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        let script = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
errors = module._check_pilot(Path(sys.argv[2]))
print('\n'.join(errors))
sys.exit(1 if errors else 0)
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&oracle)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "oracle rejected pilot.json: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
