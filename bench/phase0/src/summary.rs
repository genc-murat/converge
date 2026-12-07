//! `summary.json` and `cost.json` writers — `converge benchmark run` artifacts
//! (§15.1.10, task `P0-03`).
//!
//! `summary.json` is the only place §15.1.11 reads run evidence from, so the
//! schema is written out field by field and never widened: `families.<f>` carries
//! exactly `family`, `tasks`, `seeds`, `human_agreement`, `scores`, `accuracy`,
//! and `provenance.protocol` carries all four arms.
//!
//! `scores`/`accuracy` carry the arms that actually ran: §14.1 test 54 is checked
//! on the four-arm run of §15.1.9 step 1, while a subset run (e.g. the
//! equal-requests run of step 2) supplies only the arms its `Δ` compares.
//!
//! Task-level scores stay raw (§15.1.10): rounding them would distort the
//! matched-difference variance the gate depends on. `accuracy` is derived here —
//! the share of tasks that reached a full score — so it can never disagree with
//! the `scores` it came from.
//!
//! Scoring itself is a seam, not a decision: `TaskScorer` is implemented by the
//! sandboxed test runner (`code`, PR-03) and the blind judge (`generation`,
//! PR-02). `MockScorer` only exercises the wiring for `--provider mock`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::cli::BudgetProfile;
use crate::dataset::{Family, Phase0Task};
use crate::protocol::{ArmProtocol, Protocol};

/// §15.1.10 `schema_version`, shared by every Phase 0 artifact.
pub const SCHEMA_VERSION: u32 = 1;

/// Stepped task score in `[0, 1]` (§15.1.4). PR-02 and PR-03 provide the real
/// implementations; averaging over seeds is done by the caller.
pub trait TaskScorer: Send + Sync {
    fn score(&self, task: &Phase0Task, answer: &str) -> f64;
}

/// Deterministic stand-in scorer for `--provider mock`: three buckets
/// (0.0 / 0.5 / 1.0) keyed by task and answer. Never a measurement.
#[derive(Debug)]
pub struct MockScorer;

impl TaskScorer for MockScorer {
    fn score(&self, task: &Phase0Task, answer: &str) -> f64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in task.task_id.bytes().chain(answer.bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        match hash % 3 {
            0 => 0.0,
            1 => 0.5,
            _ => 1.0,
        }
    }
}

/// Memoizes `(task_id, answer)` scores so `RealSelector` and `RunRecord::new` do not
/// re-run identical Docker `cargo test --offline` checks.
pub struct CachedScorer<'a> {
    inner: &'a dyn TaskScorer,
    cache: Mutex<HashMap<(String, String), f64>>,
}

impl<'a> CachedScorer<'a> {
    pub fn new(inner: &'a dyn TaskScorer) -> Self {
        Self {
            inner,
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl TaskScorer for CachedScorer<'_> {
    fn score(&self, task: &Phase0Task, answer: &str) -> f64 {
        let key = (task.task_id.clone(), answer.to_string());
        if let Some(cached) = self.cache.lock().expect("scorer cache lock").get(&key) {
            return *cached;
        }
        let value = self.inner.score(task, answer);
        self.cache
            .lock()
            .expect("scorer cache lock")
            .insert(key, value);
        value
    }
}

/// `provenance` — run evidence only, no decision (§15.1.10, §15.1.11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    /// `"mock"` makes the measurement invalid by itself (§15.1.11/4).
    pub provider: String,
    /// SHA-256 of the `phase0.gate.toml` used, `None` when no gate config was
    /// given: the thresholds then cannot be pinned afterwards (§15.1.11/3).
    pub gate_config_hash: Option<String>,
    pub seeds: u32,
    pub budget_profile: BudgetProfile,
    /// Arm name → equalization parameters; all four arms, always.
    pub protocol: BTreeMap<String, ArmProtocol>,
}

/// `families.<f>` — raw results for one family (§15.1.10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FamilySummary {
    pub family: String,
    /// Number of tasks; every `scores[arm]` has exactly this many entries.
    pub tasks: usize,
    pub seeds: u32,
    /// Only `generation` can measure this (§15.1.13); `None` = not measured,
    /// which §15.1.11/5 turns into `insufficient_evidence` for that family.
    pub human_agreement: Option<f64>,
    /// Task-ordered, seed-averaged, unrounded scores per arm.
    pub scores: BTreeMap<String, Vec<f64>>,
    /// Share of tasks that reached a full score, per arm.
    pub accuracy: BTreeMap<String, f64>,
}

impl FamilySummary {
    /// Rejects ragged `scores`: test 54 requires every arm to cover every task.
    pub fn new(
        family: Family,
        seeds: u32,
        tasks: usize,
        scores: BTreeMap<String, Vec<f64>>,
    ) -> Result<Self, ArtifactError> {
        if let Some((arm, scores)) = scores.iter().find(|(_, scores)| scores.len() != tasks) {
            return Err(ArtifactError::RaggedScores {
                family: family.to_string(),
                arm: arm.clone(),
                tasks,
                got: scores.len(),
            });
        }
        let accuracy = scores
            .iter()
            .map(|(arm, scores)| (arm.clone(), full_score_share(scores)))
            .collect();
        Ok(Self {
            family: family.to_string(),
            tasks,
            seeds,
            human_agreement: None,
            scores,
            accuracy,
        })
    }
}

/// `summary.json` (§15.1.10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub schema_version: u32,
    pub provenance: Provenance,
    pub families: BTreeMap<String, FamilySummary>,
}

impl Summary {
    #[must_use]
    pub fn new(
        provider: String,
        gate_config_hash: Option<String>,
        seeds: u32,
        protocol: &Protocol,
        families: BTreeMap<String, FamilySummary>,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            provenance: Provenance {
                provider,
                gate_config_hash,
                seeds,
                budget_profile: protocol.budget_profile,
                protocol: protocol.arms.clone(),
            },
            families,
        }
    }

    pub fn write(&self, dir: &Path) -> Result<PathBuf, ArtifactError> {
        write_json(dir, "summary.json", self)
    }

    /// Reads `<dir>/summary.json` back; the gate's input (step 4).
    pub fn load(dir: &Path) -> Result<Self, ArtifactError> {
        read_json(&dir.join("summary.json"))
    }
}

/// `cost[arm]` — requests, tokens and wall clock **per task** (§15.1.4).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArmCost {
    /// The arm's own requests: what §15.1.3's planned `budget` equalizes.
    pub requests_per_task: f64,
    /// Blind-judge `review` requests per task (§15.1.13): run-level labelling cost,
    /// reported here so it stops being invisible rather than folded into the arm.
    pub judge_requests_per_task: f64,
    pub input_tokens_per_task: f64,
    pub output_tokens_per_task: f64,
    pub wall_clock_ms_per_task: f64,
}

/// `cost.json` (§15.1.10 `gate.json.artifacts.cost`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cost {
    pub schema_version: u32,
    pub cost: BTreeMap<String, ArmCost>,
}

impl Cost {
    #[must_use]
    pub fn new(cost: BTreeMap<String, ArmCost>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            cost,
        }
    }

    pub fn write(&self, dir: &Path) -> Result<PathBuf, ArtifactError> {
        write_json(dir, "cost.json", self)
    }
}

/// `sha256:<hex>` of a file's bytes — the format `gate.json` records (§15.1.10).
pub fn sha256_file(path: &Path) -> Result<String, ArtifactError> {
    let bytes = fs::read(path).map_err(|source| io_error(path, source))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

/// The one binary rule of the harness: a task counts as passed only at a full
/// score (§15.1.4 `accuracy`). `runs.jsonl` and `pilot.json` use the same rule.
#[must_use]
pub fn passed(score: f64) -> bool {
    score == 1.0
}

fn full_score_share(scores: &[f64]) -> f64 {
    if scores.is_empty() {
        return 0.0;
    }
    let full = scores.iter().filter(|score| passed(**score)).count();
    full as f64 / scores.len() as f64
}

pub(crate) fn write_json<T: Serialize>(
    dir: &Path,
    name: &str,
    value: &T,
) -> Result<PathBuf, ArtifactError> {
    write_json_file(&dir.join(name), value)
}

/// Reads a JSON artifact; the writers above and the gate's readers share one path.
pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, ArtifactError> {
    let text = fs::read_to_string(path).map_err(|source| io_error(path, source))?;
    serde_json::from_str(&text).map_err(ArtifactError::Json)
}

/// A JSON artifact at an explicit path (`matrix.json` is named by `--output`).
pub(crate) fn write_json_file<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<PathBuf, ArtifactError> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ensure_dir(parent)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(ArtifactError::Json)?;
    fs::write(path, text + "\n").map_err(|source| io_error(path, source))?;
    Ok(path.to_path_buf())
}

/// Every writer creates its output directory the same way.
pub(crate) fn ensure_dir(dir: &Path) -> Result<(), ArtifactError> {
    fs::create_dir_all(dir).map_err(|source| io_error(dir, source))
}

/// The one place an I/O failure gets its path attached.
pub(crate) fn io_error(path: &Path, source: io::Error) -> ArtifactError {
    ArtifactError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug)]
pub enum ArtifactError {
    /// Test 54: `scores[arm]` must cover every task of its family.
    RaggedScores {
        family: String,
        arm: String,
        tasks: usize,
        got: usize,
    },
    /// A run artifact is missing one of the arms it needs (`pilot.json` needs A and D).
    MissingArm {
        artifact: &'static str,
        arm: String,
    },
    /// The pilot's matched contrast needs at least two tasks (§15.1.5).
    TooFewTasks {
        family: String,
        got: usize,
    },
    /// A zero-variance D−A contrast cannot size `min_tasks`.
    ZeroVariance {
        family: String,
    },
    /// `phase0.gate.toml` is missing, malformed or violates §15.1.6.
    Config(String),
    /// §15.1.10 violation in an artifact (`P0-08`): the document is refused.
    Schema {
        artifact: &'static str,
        problems: Vec<String>,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Json(serde_json::Error),
}

impl fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RaggedScores {
                family,
                arm,
                tasks,
                got,
            } => write!(
                f,
                "family {family}: scores[{arm}] has {got} entries, expected {tasks}"
            ),
            Self::MissingArm { artifact, arm } => {
                write!(f, "{artifact} needs arm {arm}, which did not run")
            }
            Self::TooFewTasks { family, got } => write!(
                f,
                "family {family}: {got} matched task(s), the pilot needs at least 2"
            ),
            Self::ZeroVariance { family } => write!(
                f,
                "family {family}: the D−A contrast has zero variance, so min_tasks cannot be sized"
            ),
            Self::Config(message) => f.write_str(message),
            Self::Schema { artifact, problems } => {
                write!(f, "{artifact} violates §15.1.10: {}", problems.join("; "))
            }
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Json(err) => write!(f, "cannot serialize artifact: {err}"),
        }
    }
}

impl std::error::Error for ArtifactError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Arm;
    use std::process::Command;

    fn task(id: &str) -> Phase0Task {
        Phase0Task {
            task_id: id.to_string(),
            family: Family::Generation,
            task_type: crate::dataset::DatasetTaskType::Generation,
            prompt: "Summarize the text.".to_string(),
            constraints: Vec::new(),
            expected_output: None,
            code: None,
        }
    }

    /// A full four-arm document with two tasks, shaped like a real run.
    fn demo() -> Summary {
        let protocol =
            Protocol::derive(BudgetProfile::EqualGenerations, &Default::default(), 3, 3).unwrap();
        let mut families = BTreeMap::new();
        for family in [Family::Code, Family::Generation] {
            let scores = crate::cli::ALL_ARMS
                .iter()
                .map(|arm| {
                    let per_arm = match arm {
                        Arm::SingleBestOfN => vec![1.0, 0.5],
                        Arm::SingleSelfConsistency => vec![1.0, 1.0],
                        Arm::PanelVerifyOnly => vec![0.5, 0.5],
                        Arm::PanelRank => vec![1.0, 1.0],
                    };
                    (arm.to_string(), per_arm)
                })
                .collect();
            families.insert(
                family.to_string(),
                FamilySummary::new(family, 3, 2, scores).unwrap(),
            );
        }
        Summary::new(
            "mock".to_string(),
            Some("sha256:".to_string() + &"0".repeat(64)),
            3,
            &protocol,
            families,
        )
    }

    #[test]
    fn test54_protocol_covers_four_arms_with_equalized_controls() {
        let summary = demo();
        // Test 54 through the production validator (P0-08).
        crate::schema::check_summary(&summary, &crate::cli::ALL_ARMS).unwrap();
        let proto = &summary.provenance.protocol;
        assert_eq!(proto.len(), 4);
        for arm in crate::cli::ALL_ARMS {
            assert!(proto.contains_key(&arm.to_string()), "missing {arm}");
        }
        let first = &proto["single-best-of-n"];
        for entry in proto.values() {
            assert_eq!(entry.max_tokens, first.max_tokens);
            assert_eq!(entry.temperature, first.temperature);
            assert_eq!(entry.prompt_template_id, first.prompt_template_id);
            assert_eq!(entry.budget, first.budget);
        }
        assert_eq!(
            proto["single-best-of-n"].samples_per_task,
            proto["single-self-consistency"].samples_per_task
        );
        assert_eq!(
            summary.provenance.budget_profile,
            BudgetProfile::EqualGenerations
        );
        assert_eq!(summary.provenance.seeds, 3);
        assert_eq!(summary.provenance.provider, "mock");
    }

    #[test]
    fn test54_every_family_has_one_score_per_task_for_every_arm() {
        let summary = demo();
        for (name, family) in &summary.families {
            assert_eq!(family.family, *name);
            assert!(family.tasks > 0);
            assert_eq!(family.scores.len(), 4);
            for (arm, scores) in &family.scores {
                assert_eq!(scores.len(), family.tasks, "family {name} arm {arm}");
            }
        }
        // accuracy is derived from scores, never independent of them.
        let code = &summary.families["code"];
        assert_eq!(code.accuracy["single-best-of-n"], 0.5);
        assert_eq!(code.accuracy["panel-rank"], 1.0);
        assert_eq!(code.accuracy["panel-verify-only"], 0.0);
    }

    #[test]
    fn family_summary_matches_the_schema_field_set() {
        let json = serde_json::to_value(demo()).unwrap();
        let family = json["families"]["code"].as_object().unwrap();
        let mut keys: Vec<&str> = family.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "accuracy",
                "family",
                "human_agreement",
                "scores",
                "seeds",
                "tasks"
            ]
        );
        assert_eq!(json["schema_version"], 1);
        assert!(json["families"]["generation"]["human_agreement"].is_null());
    }

    #[test]
    fn ragged_scores_are_rejected() {
        let mut scores: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        scores.insert("single-best-of-n".to_string(), vec![1.0, 0.0]);
        scores.insert("panel-rank".to_string(), vec![1.0]);
        let err = FamilySummary::new(Family::Code, 3, 2, scores).unwrap_err();
        assert!(err.to_string().contains("scores[panel-rank]"), "{err}");
        assert!(err.to_string().contains("expected 2"), "{err}");
    }

    #[test]
    fn writes_both_artifacts_with_the_expected_names() {
        let dir = std::env::temp_dir().join(format!("converge-p0-03-{}", std::process::id()));
        let summary_path = demo().write(&dir).unwrap();
        assert_eq!(summary_path.file_name().unwrap(), "summary.json");

        let mut cost = BTreeMap::new();
        cost.insert(
            Arm::PanelRank.to_string(),
            ArmCost {
                requests_per_task: 10.0,
                judge_requests_per_task: 1.0,
                input_tokens_per_task: 161.0,
                output_tokens_per_task: 77.0,
                wall_clock_ms_per_task: 2.0,
            },
        );
        let cost_path = Cost::new(cost).write(&dir).unwrap();
        assert_eq!(cost_path.file_name().unwrap(), "cost.json");

        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary_path).unwrap()).unwrap();
        assert_eq!(written["schema_version"], 1);
        assert_eq!(written["provenance"]["seeds"], 3);
        let cost_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cost_path).unwrap()).unwrap();
        assert_eq!(cost_json["cost"]["panel-rank"]["requests_per_task"], 10.0);
        assert_eq!(
            cost_json["cost"]["panel-rank"]["judge_requests_per_task"],
            1.0
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_matches_the_oracle_format() {
        let dir = std::env::temp_dir().join(format!("converge-p0-03-hash-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("phase0.gate.toml");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The frozen oracle must accept the document we write (§14.1 test 54).
    #[test]
    fn oracle_accepts_the_written_summary() {
        let python = Command::new("python3").arg("--version").output();
        if python.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return;
        }

        let dir =
            std::env::temp_dir().join(format!("converge-p0-03-oracle-{}", std::process::id()));
        let path = demo().write(&dir).unwrap();
        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        let script = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
errors = module._check_test54(Path(sys.argv[2]))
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
            "oracle rejected summary.json: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mock_scorer_is_deterministic_and_bounded() {
        let task = task("gen-0001");
        let score = MockScorer.score(&task, "an answer");
        assert_eq!(score, MockScorer.score(&task, "an answer"));
        assert!((0.0..=1.0).contains(&score), "{score}");
    }

    #[test]
    fn cached_scorer_memoizes_by_task_and_answer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingScorer(AtomicUsize);
        impl TaskScorer for CountingScorer {
            fn score(&self, task: &Phase0Task, answer: &str) -> f64 {
                self.0.fetch_add(1, Ordering::SeqCst);
                if task.task_id == "code-1" && answer == "ok" {
                    1.0
                } else {
                    0.0
                }
            }
        }
        let inner = CountingScorer(AtomicUsize::new(0));
        let cached = CachedScorer::new(&inner);
        let t1 = task("code-1");
        let t2 = task("code-2");
        assert_eq!(cached.score(&t1, "ok"), 1.0);
        assert_eq!(cached.score(&t1, "ok"), 1.0);
        assert_eq!(cached.score(&t2, "ok"), 0.0);
        assert_eq!(inner.0.load(Ordering::SeqCst), 2);
    }
}
