//! Golden-task seeding from the gate's artifacts (DESIGN §3.1, PROFILE-SEEDING.md).
//!
//! The input is `runs.jsonl` of the **baseline arm** (PROFILE-SEEDING.md §4 step 2):
//! one row per task × seed × arm, with the per-candidate scores the arm scored. Each
//! `(model, task, seed)` pair moves `generation_quality` once and only once — the
//! duplicate key of §4.4 lives here so the counts cannot drift with the artifact's
//! row order. `code` scores are binary (§15.1.4); `generation` keeps the blind
//! judge's point. `review_quality` is untouched: the artifacts carry no review
//! scores, and PROFILE-SEEDING.md §1 forbids moving it from anything else.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use converge_models::profile::PROFILE_PRIOR;
use converge_models::{ConvergeError, ModelProfile, QualityField};

/// PROFILE-SEEDING.md §4 step 2: the golden tasks run on the single-model baseline.
pub const BASELINE_ARM: &str = "single-best-of-n";

/// One row of the gate's `runs.jsonl`, as far as seeding reads it.
#[derive(Debug, Deserialize)]
struct ArtifactRow {
    task_id: String,
    family: String,
    arm: String,
    seed: u64,
    candidates: Vec<ArtifactCandidate>,
}

#[derive(Debug, Deserialize)]
struct ArtifactCandidate {
    model_id: String,
    score: f64,
}

/// The seeded profiles and the provenance that makes the seeding reproducible
/// (PROFILE-SEEDING.md §2, §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seeding {
    pub arm: String,
    /// Observations applied, i.e. distinct `(model, task, seed)` pairs.
    pub observations: u64,
    /// Pairs dropped because the same key had already been counted.
    pub skipped_duplicates: u64,
    pub profiles: BTreeMap<String, ModelProfile>,
}

impl Seeding {
    /// Writes `profiles.json` into `dir` (created when missing).
    pub fn write(&self, dir: impl AsRef<Path>) -> Result<(), ConvergeError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| ConvergeError::Config(format!("seeding: {err}")))?;
        fs::write(dir.join("profiles.json"), json)
            .map_err(|err| ConvergeError::Config(format!("output `{}`: {err}", dir.display())))?;
        Ok(())
    }
}

/// Reads the `profiles.json` [`Seeding::write`] wrote (§3.1) for a run's
/// `profile_snapshot`. `latency`/`cost` are not carried into a run — both are run-internal
/// and recomputed from that run's observations, so the file's values become the cold-start
/// prior. A missing file, a malformed body or a quality outside `[0, 1]` is a config
/// error: a run must not start colder, or more confident, than the file says.
pub fn load_profiles(
    path: impl AsRef<Path>,
) -> Result<BTreeMap<String, ModelProfile>, ConvergeError> {
    let path = path.as_ref();
    let text = fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("profiles `{}`: {err}", path.display())))?;
    let mut seeding: Seeding = serde_json::from_str(&text)
        .map_err(|err| ConvergeError::Config(format!("profiles `{}`: {err}", path.display())))?;
    for profile in seeding.profiles.values_mut() {
        let qualities = [
            profile.generation_quality,
            profile.review_quality,
            profile.reasoning_quality,
        ];
        if let Some(quality) = qualities
            .iter()
            .find(|quality| !(0.0..=1.0).contains(*quality))
        {
            return Err(ConvergeError::Config(format!(
                "profiles `{}`: model `{}` has quality {quality}, outside [0, 1]",
                path.display(),
                profile.model_id
            )));
        }
        profile.latency = PROFILE_PRIOR;
        profile.cost = PROFILE_PRIOR;
    }
    Ok(seeding.profiles)
}

/// Persists online-updated `profiles` to `path` in [`Seeding`] JSON format (`profiles.json`, C2).
/// If `path` already exists and parses as [`Seeding`], its `arm` and `skipped_duplicates`
/// provenance are preserved while `profiles` and `observations` are updated.
pub fn save_profiles(
    path: impl AsRef<Path>,
    profiles: &BTreeMap<String, ModelProfile>,
) -> Result<(), ConvergeError> {
    let path = path.as_ref();
    let observations: u64 = profiles
        .values()
        .map(|profile| u64::from(profile.observations.generation + profile.observations.review))
        .sum();
    let seeding = match fs::read_to_string(path) {
        Ok(existing) => match serde_json::from_str::<Seeding>(&existing) {
            Ok(mut prev) => {
                prev.profiles = profiles.clone();
                prev.observations = observations;
                prev
            }
            Err(_) => Seeding {
                arm: "online".to_string(),
                observations,
                skipped_duplicates: 0,
                profiles: profiles.clone(),
            },
        },
        Err(_) => Seeding {
            arm: "online".to_string(),
            observations,
            skipped_duplicates: 0,
            profiles: profiles.clone(),
        },
    };
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                ConvergeError::Config(format!("profiles `{}`: {err}", path.display()))
            })?;
        }
    }
    let json = serde_json::to_string_pretty(&seeding)
        .map_err(|err| ConvergeError::Config(format!("profiles `{}`: {err}", path.display())))?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, json)
        .map_err(|err| ConvergeError::Config(format!("profiles `{}`: {err}", path.display())))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(ConvergeError::Config(format!(
            "profiles `{}`: {err}",
            path.display()
        )));
    }
    Ok(())
}

/// Seeds one profile per model from the artifact's `arm` rows. A malformed row, an
/// unknown family or an out-of-range score is a config error: a partially applied
/// seeding would leave counters that no artifact can reproduce.
pub fn seed_from_runs(path: impl AsRef<Path>, arm: &str) -> Result<Seeding, ConvergeError> {
    let path = path.as_ref();
    let text = fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("artifact `{}`: {err}", path.display())))?;
    let mut profiles: BTreeMap<String, ModelProfile> = BTreeMap::new();
    let mut seen: BTreeSet<(String, String, u64)> = BTreeSet::new();
    let mut observations = 0;
    let mut skipped_duplicates = 0;

    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: ArtifactRow = serde_json::from_str(line).map_err(|err| {
            ConvergeError::Config(format!(
                "artifact `{}` line {}: {err}",
                path.display(),
                index + 1
            ))
        })?;
        if row.arm != arm {
            continue;
        }
        let binary = match row.family.as_str() {
            "code" => true,
            "generation" => false,
            other => {
                return Err(ConvergeError::Config(format!(
                    "artifact `{}` line {}: family `{other}` is not a golden-task family",
                    path.display(),
                    index + 1
                )));
            }
        };
        for candidate in row.candidates {
            let key = (candidate.model_id.clone(), row.task_id.clone(), row.seed);
            if !seen.insert(key) {
                skipped_duplicates += 1;
                continue;
            }
            // §15.1.4: a code task is passed or not; a generation task carries the
            // blind judge's point. Both live in [0, 1].
            let observation = if binary {
                if candidate.score >= 1.0 { 1.0 } else { 0.0 }
            } else {
                candidate.score
            };
            let profile = profiles
                .entry(candidate.model_id.clone())
                .or_insert_with(|| ModelProfile::cold_start(candidate.model_id.clone()));
            profile
                .observe(QualityField::Generation, observation)
                .map_err(|err| {
                    ConvergeError::Config(format!(
                        "artifact `{}` line {}: model `{}`: {err}",
                        path.display(),
                        index + 1,
                        candidate.model_id
                    ))
                })?;
            observations += 1;
        }
    }

    Ok(Seeding {
        arm: arm.to_string(),
        observations,
        skipped_duplicates,
        profiles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(rows: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "converge-seeding-{}-{}.jsonl",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::write(&path, rows).unwrap();
        path
    }

    fn row(task: &str, family: &str, arm: &str, seed: u64, score: f64) -> String {
        format!(
            "{{\"task_id\":\"{task}\",\"family\":\"{family}\",\"arm\":\"{arm}\",\"seed\":{seed},\
             \"answer\":\"x\",\"score\":{score},\"passed\":true,\
             \"candidates\":[{{\"model_id\":\"qwen\",\"score\":{score},\"passed\":true}}]}}\n"
        )
    }

    #[test]
    fn one_observation_per_model_task_and_seed() {
        let path = artifact(&format!(
            "{}{}{}",
            row("t1", "code", BASELINE_ARM, 7, 1.0),
            row("t1", "code", BASELINE_ARM, 7, 1.0),
            row("t1", "code", BASELINE_ARM, 8, 0.0)
        ));
        let seeding = seed_from_runs(&path, BASELINE_ARM).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(seeding.observations, 2, "the repeated pair is dropped");
        assert_eq!(seeding.skipped_duplicates, 1);
        let profile = &seeding.profiles["qwen"];
        assert_eq!(profile.observations.generation, 2);
        // 0.5 · 3 prior observations, then 1.0 and 0.0.
        assert!((profile.generation_quality - 0.5).abs() < 1e-12);
        assert_eq!(profile.observations.review, 0, "review is never seeded");
    }

    #[test]
    fn a_code_score_is_binary_while_a_generation_score_is_kept() {
        let path = artifact(&format!(
            "{}{}",
            row("t1", "code", BASELINE_ARM, 7, 0.75),
            row("t2", "generation", BASELINE_ARM, 7, 0.75)
        ));
        let seeding = seed_from_runs(&path, BASELINE_ARM).unwrap();
        fs::remove_file(&path).unwrap();
        // (3·0.5 + 0) / 4 = 0.375 for the zeroed code score, then (4·0.375 + 0.75) / 5.
        assert!((seeding.profiles["qwen"].generation_quality - 0.45).abs() < 1e-12);
    }

    #[test]
    fn a_loaded_profile_keeps_its_quality_but_not_latency_or_cost() {
        let mut profile = ModelProfile::cold_start("qwen");
        profile.observe(QualityField::Generation, 1.0).unwrap();
        profile.latency = 0.9;
        profile.cost = 0.1;
        let seeded = Seeding {
            arm: BASELINE_ARM.to_string(),
            observations: 1,
            skipped_duplicates: 0,
            profiles: BTreeMap::from([("qwen".to_string(), profile)]),
        };
        let dir = std::env::temp_dir().join(format!(
            "converge-load-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        seeded.write(&dir).unwrap();
        let loaded = load_profiles(dir.join("profiles.json")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let profile = &loaded["qwen"];
        assert!((profile.generation_quality - 0.625).abs() < 1e-12);
        assert_eq!(profile.observations.generation, 1);
        assert_eq!(profile.latency, PROFILE_PRIOR, "latency is not carried");
        assert_eq!(profile.cost, PROFILE_PRIOR, "cost is not carried");

        let broken = std::env::temp_dir().join(format!(
            "converge-load-broken-{}-{}.json",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::write(&broken, "{}").unwrap();
        assert!(
            load_profiles(&broken).is_err(),
            "no provenance, no profiles"
        );
        fs::remove_file(&broken).unwrap();
    }

    #[test]
    fn other_arms_are_ignored_and_bad_input_is_refused() {
        let path = artifact(&row("t1", "code", "adaptive", 7, 1.0));
        let seeding = seed_from_runs(&path, BASELINE_ARM).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(seeding.observations, 0);
        assert!(seeding.profiles.is_empty());

        let out_of_range = artifact(&row("t1", "generation", BASELINE_ARM, 7, 1.5));
        assert!(seed_from_runs(&out_of_range, BASELINE_ARM).is_err());
        fs::remove_file(&out_of_range).unwrap();

        let unknown = artifact(&row("t1", "analysis", BASELINE_ARM, 7, 1.0));
        assert!(seed_from_runs(&unknown, BASELINE_ARM).is_err());
        fs::remove_file(&unknown).unwrap();
    }

    #[test]
    fn save_and_load_profiles_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "converge-save-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("nested").join("profiles.json");
        let mut qwen = ModelProfile::cold_start("qwen");
        qwen.observe(QualityField::Generation, 1.0).unwrap();
        let profiles = BTreeMap::from([("qwen".to_string(), qwen.clone())]);

        save_profiles(&path, &profiles).unwrap();
        let loaded = load_profiles(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(loaded["qwen"].observations.generation, 1);
        assert!((loaded["qwen"].generation_quality - qwen.generation_quality).abs() < 1e-12);
    }
}
