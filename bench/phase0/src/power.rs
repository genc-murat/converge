//! Power plan and frozen thresholds from `phase0.gate.toml` (§15.1.5, §15.1.6;
//! task `P0-05`).
//!
//! Every number the plan needs is read from the committed config: `target_delta_pp`
//! (which must be the *smallest* threshold, §15.1.6), `significance`, `power`,
//! `design_effect` and `min_tasks_floor`. The normal quantiles are derived from
//! `significance` and `power`, so `z_{1−α/2} = 1.9600`, `z_{0.80} = 0.8416` and
//! `z² = 7.849` are reproduced rather than hard-wired.
//!
//! Family thresholds are resolved in one place (§15.1.7): `code` reads the review
//! and multi thresholds, `generation` lets `min_gain_pp_nonverifiable` override
//! both — a key no rule reads would be a silent config error.

use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::dataset::Family;
use crate::summary::{ArtifactError, io_error};

/// The committed config itself (§15.1.6). Step 0 of §15.1.9 is defined *without*
/// `--gate`, yet its `pilot.json` carries a plan; embedding the file keeps that
/// fallback from drifting away from the thresholds that are actually frozen.
const COMMITTED: &str = include_str!("../../../phase0.gate.toml");

/// `[phase0]` block of `phase0.gate.toml` (§15.1.6). Unknown keys are rejected:
/// a threshold nothing reads must not pass as configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    pub power: f64,
    /// Size of the pilot sample (§15.1.9 step 0); the plan is not applied to it.
    pub pilot_tasks: u32,
    /// `min_tasks` is sized for the smallest threshold, never for a free number.
    pub target_delta_pp: f64,
    /// Seed replication does not multiply N (within-task correlation), so this is 1.
    pub design_effect: f64,
    pub min_tasks_floor: u32,
    /// Frozen by step 0b: the count step 1 must run. `None` means the value was
    /// never written back, which §15.1.11/7 reports as an invalid measurement.
    #[serde(default)]
    pub min_tasks: Option<u32>,
    pub seeds: u32,
    pub task_families: Vec<Family>,
    /// Blind judge (§15.1.13); it must stay outside the portfolio.
    #[serde(default)]
    pub blind_judge_model: Option<String>,
    pub min_gain_pp_review: f64,
    pub min_gain_pp_multi: f64,
    pub min_gain_pp_nonverifiable: f64,
    pub significance: f64,
    pub min_effective_votes: f64,
}

#[derive(Debug, Deserialize)]
struct GateFile {
    phase0: GateConfig,
}

/// Which G-rule asks for a threshold (§15.1.7 `Threshold(f, rule)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Review,
    Multi,
}

impl Default for GateConfig {
    /// The committed file, for the run that cannot pass `--gate` (§15.1.9 step 0).
    fn default() -> Self {
        Self::committed()
    }
}

impl GateConfig {
    /// Parses the embedded `phase0.gate.toml`; the file is committed and validated,
    /// so a failure here is a build-time mistake surfaced by the tests below.
    #[must_use]
    pub fn committed() -> Self {
        let file: GateFile = toml::from_str(COMMITTED)
            .expect("phase0.gate.toml is committed and parses (test-enforced)");
        file.phase0
            .validate()
            .expect("phase0.gate.toml satisfies §15.1.6 (test-enforced)");
        file.phase0
    }

    pub fn load(path: &Path) -> Result<Self, ArtifactError> {
        let text = fs::read_to_string(path).map_err(|source| io_error(path, source))?;
        let file: GateFile = toml::from_str(&text).map_err(|err| config_error(err.to_string()))?;
        file.phase0.validate()?;
        Ok(file.phase0)
    }

    /// §15.1.6: sizing `min_tasks` for one number and deciding on another is the
    /// dead-gate bug this rule exists to prevent.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        let smallest = self
            .min_gain_pp_review
            .min(self.min_gain_pp_multi)
            .min(self.min_gain_pp_nonverifiable);
        if self.target_delta_pp != smallest {
            return Err(config_error(format!(
                "target_delta_pp={} must equal the smallest threshold ({smallest})",
                self.target_delta_pp
            )));
        }
        if self.significance <= 0.0 || self.significance >= 1.0 || self.significance.is_nan() {
            return Err(config_error(format!(
                "significance={} must be in (0, 1)",
                self.significance
            )));
        }
        if self.power <= 0.0 || self.power >= 1.0 || self.power.is_nan() {
            return Err(config_error(format!(
                "power={} must be in (0, 1)",
                self.power
            )));
        }
        if self.min_tasks == Some(0) {
            return Err(config_error("min_tasks must be positive".to_string()));
        }
        if self.min_tasks_floor == 0 {
            return Err(config_error("min_tasks_floor must be positive".to_string()));
        }
        if self.design_effect <= 0.0 || self.design_effect.is_nan() {
            return Err(config_error(format!(
                "design_effect={} must be positive",
                self.design_effect
            )));
        }
        if self.task_families.is_empty() {
            return Err(config_error(
                "task_families must name at least one family".to_string(),
            ));
        }
        Ok(())
    }

    /// §15.1.5: `min_tasks = ceil(z²·σ̂_d²/Δ²)` (`design_effect` = 1), rounded up to
    /// ten, floored; the MDE is evaluated at the count that is actually applied.
    pub fn plan(&self, sigma_d: f64) -> Result<PowerPlan, ArtifactError> {
        self.validate()?;
        if sigma_d <= 0.0 || sigma_d.is_nan() {
            return Err(config_error(format!("sigma_d={sigma_d} must be positive")));
        }
        let z = norm_ppf(1.0 - self.significance / 2.0) + norm_ppf(self.power);
        let delta = self.target_delta_pp / 100.0;
        let computed = (self.design_effect * z * z * sigma_d * sigma_d / (delta * delta)).ceil();
        let rounded = (computed / 10.0).ceil() * 10.0;
        let effective = rounded.max(f64::from(self.min_tasks_floor));
        Ok(PowerPlan {
            sigma_d,
            z,
            min_tasks_computed: computed as u32,
            min_tasks_rounded: rounded as u32,
            min_tasks_floor: self.min_tasks_floor,
            min_tasks_effective: effective as u32,
            mde_pp: z * sigma_d / effective.sqrt() * 100.0,
        })
    }

    /// §15.1.7: `generation` overrides both rules with `min_gain_pp_nonverifiable`.
    #[must_use]
    pub fn threshold_pp(&self, family: Family, rule: Rule) -> f64 {
        match family {
            Family::Code => match rule {
                Rule::Review => self.min_gain_pp_review,
                Rule::Multi => self.min_gain_pp_multi,
            },
            Family::Generation => self.min_gain_pp_nonverifiable,
        }
    }
}

/// The applied sampling plan and the evidence for it (§15.1.10 `gate.json.power`).
#[derive(Debug, Clone, PartialEq)]
pub struct PowerPlan {
    pub sigma_d: f64,
    pub z: f64,
    pub min_tasks_computed: u32,
    pub min_tasks_rounded: u32,
    pub min_tasks_floor: u32,
    pub min_tasks_effective: u32,
    pub mde_pp: f64,
}

fn config_error(message: String) -> ArtifactError {
    ArtifactError::Config(format!("phase0.gate.toml: {message}"))
}

/// Inverse standard normal CDF (Acklam's rational approximation, error < 1.15e-9).
/// `p` outside `(0, 1)` gives `NaN`.
fn norm_ppf(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969_683_028_665_376e+01,
        2.209_460_984_245_205e+02,
        -2.759_285_104_469_687e+02,
        1.383_577_518_672_69e+02,
        -3.066_479_806_614_716e+01,
        2.506_628_277_459_239e+00,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e+01,
        1.615_858_368_580_409e+02,
        -1.556_989_798_598_866e+02,
        6.680_131_188_771_972e+01,
        -1.328_068_155_288_572e+01,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-03,
        -3.223_964_580_411_365e-01,
        -2.400_758_277_161_838e+00,
        -2.549_732_539_343_734e+00,
        4.374_664_141_464_968e+00,
        2.938_163_982_698_783e+00,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-03,
        3.224_671_290_700_398e-01,
        2.445_134_137_142_996e+00,
        3.754_408_661_907_416e+00,
    ];
    const P_LOW: f64 = 0.024_25;

    if !(0.0..=1.0).contains(&p) || p == 0.0 || p == 1.0 {
        return f64::NAN;
    }
    if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        return (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0);
    }
    if p <= 1.0 - P_LOW {
        let q = p - 0.5;
        let r = q * q;
        return (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0);
    }
    let q = (-2.0 * (1.0 - p).ln()).sqrt();
    -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
        / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// The committed config, i.e. what `--gate ./phase0.gate.toml` reads.
    fn committed() -> GateConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../phase0.gate.toml");
        GateConfig::load(&path).unwrap()
    }

    /// Reference 2.0 pp / two-family config used to cross-check §14.1 test 52 and the
    /// frozen Python oracle (`oracle/gate_proto.py`).
    fn spec_2pp_config() -> GateConfig {
        GateConfig {
            target_delta_pp: 2.0,
            task_families: vec![Family::Code, Family::Generation],
            min_gain_pp_review: 2.0,
            min_gain_pp_multi: 2.0,
            min_gain_pp_nonverifiable: 3.0,
            ..committed()
        }
    }

    #[test]
    fn the_committed_file_is_the_only_source_of_the_defaults() {
        let config = committed();
        assert_eq!(config, GateConfig::default());
        assert_eq!(config.target_delta_pp, 5.0);
        assert_eq!(config.min_tasks, Some(360));
        assert_eq!(config.min_tasks_floor, 150);
        assert_eq!(config.task_families, vec![Family::Code]);
    }

    #[test]
    fn committed_code_gate_sizes_min_tasks_to_360_from_equal_requests_pilot() {
        let config = committed();
        let plan = config.plan(0.33671751485073675).unwrap();
        assert_eq!(plan.min_tasks_computed, 356);
        assert_eq!(plan.min_tasks_rounded, 360);
        assert_eq!(plan.min_tasks_effective, 360);
    }

    #[test]
    fn normal_quantiles_reproduce_the_design_constants() {
        assert!(
            (norm_ppf(0.975) - 1.9600).abs() < 5e-5,
            "{}",
            norm_ppf(0.975)
        );
        assert!(
            (norm_ppf(0.800) - 0.8416).abs() < 5e-5,
            "{}",
            norm_ppf(0.800)
        );
        let z = norm_ppf(0.975) + norm_ppf(0.80);
        assert!((z * z - 7.849).abs() < 1e-3, "z² = {}", z * z);
        assert!(norm_ppf(0.0).is_nan());
        assert!(norm_ppf(1.0).is_nan());
    }

    /// §14.1 test 52: `--dry-run` with σ̂_d = 0.15 / 0.20 / 0.10.
    #[test]
    fn test52_sigma_sizes_min_tasks() {
        let config = spec_2pp_config();
        for (sigma, computed, effective) in [(0.15, 442, 450), (0.20, 785, 790), (0.10, 197, 200)] {
            let plan = config.plan(sigma).unwrap();
            assert_eq!(plan.min_tasks_computed, computed, "σ̂_d = {sigma}");
            assert_eq!(plan.min_tasks_rounded, effective, "σ̂_d = {sigma}");
            assert_eq!(plan.min_tasks_effective, effective, "σ̂_d = {sigma}");
            assert!(plan.mde_pp > 0.0);
        }
    }

    /// §14.1 test 52: the floor is what keeps a lucky pilot honest.
    #[test]
    fn test52_floor_applies_below_the_threshold() {
        let config = committed();
        let plan = config.plan(0.01).unwrap();
        assert!(plan.min_tasks_computed < 150, "{}", plan.min_tasks_computed);
        assert_eq!(plan.min_tasks_effective, 150);
    }

    /// §14.1 test 52: 2.5pp clears `code` and fails `generation`.
    #[test]
    fn test52_family_thresholds_override_for_generation() {
        let config = spec_2pp_config();
        let delta = 2.5;
        assert!(delta >= config.threshold_pp(Family::Code, Rule::Review));
        assert!(delta >= config.threshold_pp(Family::Code, Rule::Multi));
        assert!(delta < config.threshold_pp(Family::Generation, Rule::Review));
        assert!(delta < config.threshold_pp(Family::Generation, Rule::Multi));
    }

    /// Seeds do not multiply N, so `design_effect` must stay load-bearing: doubling
    /// it doubles the raw count (ceil(2·441.5) = 883), not the rounded 442.
    #[test]
    fn design_effect_scales_the_required_tasks() {
        let config = spec_2pp_config();
        let doubled = GateConfig {
            design_effect: 2.0,
            ..config.clone()
        };
        let base = config.plan(0.15).unwrap();
        let scaled = doubled.plan(0.15).unwrap();
        assert_eq!(base.min_tasks_computed, 442);
        assert_eq!(scaled.min_tasks_computed, 883);
        assert!(scaled.min_tasks_effective > base.min_tasks_effective);
    }

    #[test]
    fn target_delta_must_equal_the_smallest_threshold() {
        let config = GateConfig {
            target_delta_pp: 9.0,
            ..spec_2pp_config()
        };
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("smallest threshold (2)"), "{err}");
    }

    #[test]
    fn unknown_or_malformed_keys_are_config_errors() {
        let path = std::env::temp_dir().join(format!("gate-{}.toml", std::process::id()));
        fs::write(&path, "[phase0]\nmin_gain_pp_reveiw = 2.0\n").unwrap();
        let err = GateConfig::load(&path).unwrap_err().to_string();
        assert!(err.starts_with("phase0.gate.toml"), "{err}");
        let _ = fs::remove_file(&path);
    }

    /// The frozen oracle's plan must agree with ours for the same config.
    #[test]
    fn oracle_agrees_with_the_plan() {
        let python = Command::new("python3").arg("--version").output();
        if python.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return;
        }
        let config = spec_2pp_config();
        let script = r#"
import importlib.util, sys
spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
for sigma in (0.10, 0.15, 0.20):
    plan = module.power_plan(sigma, 2.0, 0.80, 0.05, 150)
    print(plan["min_tasks_computed"], plan["min_tasks_rounded"],
          plan["min_tasks_effective"], f"{plan['mde_pp']:.9f}")
"#;
        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&oracle)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        for (line, sigma) in lines.iter().zip([0.10, 0.15, 0.20]) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let plan = config.plan(sigma).unwrap();
            assert_eq!(fields[0].parse::<u32>().unwrap(), plan.min_tasks_computed);
            assert_eq!(fields[1].parse::<u32>().unwrap(), plan.min_tasks_rounded);
            assert_eq!(fields[2].parse::<u32>().unwrap(), plan.min_tasks_effective);
            assert!((fields[3].parse::<f64>().unwrap() - plan.mde_pp).abs() < 1e-6);
        }
    }
}
