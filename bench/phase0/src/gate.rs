//! `gate.json` — the Phase 0 decision (§15.1.7 rules, §15.1.10 schema, §15.1.11
//! invalidity; task `P0-07`).
//!
//! One pass over three inputs: `summary.json` (task-level family scores),
//! `matrix.json` (`n_eff`, `ρ̄`) and `phase0.gate.toml` (thresholds and the frozen
//! `min_tasks`). Each family is decided on its own (G1–G5), the two families are
//! merged by §15.1.7's asymmetry rule (removal is a strong claim, protection a weak
//! one), and any §15.1.11 condition turns the decision into `insufficient_evidence`.
//!
//! Rounding happens on the way out, not in the rules: `pp`, `ci95` and `mde_pp` are
//! written to one decimal and `p`, `scores`, `accuracy`, `n_eff` to four, but the
//! decisions are taken on the raw numbers so a threshold can never be crossed by
//! formatting.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, Serializer};

use crate::cli::Arm;
use crate::dataset::Family;
use crate::matrix::{Matrix, Status as MatrixStatus};
use crate::power::{GateConfig, PowerPlan, Rule};
use crate::rng::Rng;
use crate::runs::Pilot;
use crate::summary::{ArtifactError, SCHEMA_VERSION, Summary, write_json_file};

/// §15.1.9 gate exit codes, kept apart from the `run` codes of §9.
pub const EXIT_KEEP: u8 = 0;
pub const EXIT_REMOVE: u8 = 10;
pub const EXIT_INSUFFICIENT: u8 = 11;

/// §15.1.11/1: a measurement on these models would not represent the target.
const FRONTIER_MODELS: [&str; 5] = ["gpt-5", "gpt-4.1", "claude-opus-4", "o3", "gemini-2.5-pro"];
/// §15.1.11/2: the four arms whose protocol must agree.
const ARMS: [Arm; 4] = [
    Arm::SingleBestOfN,
    Arm::SingleSelfConsistency,
    Arm::PanelVerifyOnly,
    Arm::PanelRank,
];
/// §15.1.10 `ci95`: task-level bootstrap resamples.
const BOOTSTRAP_N: usize = 10_000;
/// §15.1.7 G2: `n_eff` needs a defence before it is evidence (§15.1.13).
const HUMAN_AGREEMENT_FLOOR: f64 = 0.70;
/// §15.1.7 G2 soft band: below the nominal panel size, still allowed but noted.
const NOMINAL_INDEPENDENCE: f64 = 2.0;

/// §15.1.7 merged outcome (§15.1.10 `decision`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Keep,
    KeepProvisional,
    RemoveReviewLayer,
    RemoveMultiModel,
    InsufficientEvidence,
}

impl Decision {
    #[must_use]
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Keep | Self::KeepProvisional => EXIT_KEEP,
            Self::RemoveReviewLayer | Self::RemoveMultiModel => EXIT_REMOVE,
            Self::InsufficientEvidence => EXIT_INSUFFICIENT,
        }
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keep => "keep",
            Self::KeepProvisional => "keep_provisional",
            Self::RemoveReviewLayer => "remove_review_layer",
            Self::RemoveMultiModel => "remove_multi_model",
            Self::InsufficientEvidence => "insufficient_evidence",
        })
    }
}

/// §15.1.7 family status. `fail_independence` is a rule name, not a status: an
/// independence failure is recorded as `multi_not_justified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Justified,
    ReviewNotJustified,
    MultiNotJustified,
    InsufficientEvidence,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Justified => "justified",
            Self::ReviewNotJustified => "review_not_justified",
            Self::MultiNotJustified => "multi_not_justified",
            Self::InsufficientEvidence => "insufficient_evidence",
        })
    }
}

/// `gate.json` (§15.1.10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gate {
    pub schema_version: u32,
    pub decision: Decision,
    pub exit_code: u8,
    pub gate_config_hash: String,
    pub generated_at: String,
    pub scope: Scope,
    pub power: PowerBlock,
    pub families: BTreeMap<String, FamilyGate>,
    pub decision_trace: Vec<String>,
    pub notes: Vec<String>,
    pub invalid_reasons: Vec<String>,
    pub artifacts: Artifacts,
}

/// What the decision covers — "keep" claims nothing beyond this (§15.1.11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    pub portfolio: Vec<PortfolioModel>,
    pub families: Vec<String>,
    pub budget_profile: String,
    pub tasks: usize,
    pub seeds: u32,
    pub min_tasks: u32,
    pub excluded_models: Vec<ExcludedModel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioModel {
    pub model: String,
    pub family: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExcludedModel {
    pub model: String,
    pub reason: String,
}

/// Where `min_tasks` came from (§15.1.10 `power`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerBlock {
    pub sigma_d: f64,
    pub pi_d: f64,
    pub min_tasks_computed: u32,
    pub min_tasks_rounded: u32,
    pub min_tasks_floor: u32,
    pub min_tasks_effective: u32,
    #[serde(serialize_with = "round_1")]
    pub mde_pp: f64,
    pub alpha: f64,
    pub power: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FamilyGate {
    /// Whether the family produced any evidence at all (§15.1.10).
    pub applicable: bool,
    pub status: Status,
    pub tasks: usize,
    pub seeds: u32,
    pub thresholds_used: Thresholds,
    pub delta_review: Delta,
    pub delta_multi: Delta,
    pub delta_sc: Delta,
    pub scores: BTreeMap<String, f64>,
    pub accuracy: BTreeMap<String, f64>,
    pub n_eff: Option<f64>,
    pub rho_bar: Option<f64>,
    pub n_eff_source: String,
    pub human_agreement: Option<f64>,
}

/// Applied thresholds — `generation` uses `min_gain_pp_nonverifiable` for both.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    pub review_pp: f64,
    pub multi_pp: f64,
}

/// One comparison (§15.1.10 `delta`): the matched difference and both tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub treatment: String,
    pub control: String,
    pub budget_profile: String,
    pub results_ref: String,
    #[serde(serialize_with = "round_1")]
    pub pp: f64,
    #[serde(serialize_with = "round_1_pair")]
    pub ci95: [f64; 2],
    #[serde(serialize_with = "round_4")]
    pub p: f64,
    #[serde(serialize_with = "round_4_opt")]
    pub p_mcnemar: Option<f64>,
    pub n_tasks: usize,
    pub significant: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifacts {
    pub summary: String,
    pub matrix: String,
    pub cost: String,
}

/// Everything the gate reads; one struct so the CLI cannot shuffle the inputs.
pub struct Inputs<'a> {
    pub config: &'a GateConfig,
    pub gate_config_hash: &'a str,
    pub summary: &'a Summary,
    pub eq_summary: &'a Summary,
    pub matrix: &'a Matrix,
    pub pilot: &'a Pilot,
    /// Step 1 and step 2 result directories, as `results_ref` (§15.1.10).
    pub results_ref: String,
    pub eq_results_ref: String,
    pub generated_at: String,
}

impl Gate {
    /// Runs G1–G5 per family, merges them, then applies §15.1.11.
    pub fn build(input: Inputs<'_>) -> Result<Self, ArtifactError> {
        let plan = input.config.plan(input.pilot.sigma_d)?;
        let mut families = BTreeMap::new();
        let mut trace = Vec::new();
        let mut notes = Vec::new();
        for &family in &input.config.task_families {
            let verdict = evaluate_family(family, &input, &plan)?;
            trace.extend(verdict.trace);
            notes.extend(verdict.notes);
            families.insert(family.to_string(), verdict.block);
        }

        let (mut decision, merge_notes) = merge(&families);
        notes.extend(merge_notes);

        let portfolio = portfolio(input.matrix);
        let invalid = invalidity(&input, &plan, &portfolio);
        if !invalid.is_empty() {
            // §15.1.11: a single violation closes the gate.
            decision = Decision::InsufficientEvidence;
        }
        let exit_code = decision.exit_code();

        let tasks = families
            .values()
            .map(|family| family.tasks)
            .max()
            .unwrap_or(0);
        if families.values().any(|family| family.tasks != tasks) {
            notes.push(format!(
                "aileler farkli gorev sayisiyla kostu (en buyuk N={tasks}, §15.1.11/7)"
            ));
        }

        Ok(Self {
            schema_version: SCHEMA_VERSION,
            decision,
            exit_code,
            gate_config_hash: input.gate_config_hash.to_string(),
            generated_at: input.generated_at,
            scope: Scope {
                portfolio,
                families: families.keys().cloned().collect(),
                budget_profile: input.summary.provenance.budget_profile.to_string(),
                tasks,
                seeds: input.summary.provenance.seeds,
                min_tasks: plan.min_tasks_effective,
                // Nothing is dropped from the portfolio: a forbidden model voids the
                // run (§15.1.11/1) instead of leaving it quietly.
                excluded_models: Vec::new(),
            },
            power: PowerBlock {
                sigma_d: round4(input.pilot.sigma_d),
                pi_d: round4(input.pilot.pi_d),
                min_tasks_computed: plan.min_tasks_computed,
                min_tasks_rounded: plan.min_tasks_rounded,
                min_tasks_floor: plan.min_tasks_floor,
                min_tasks_effective: plan.min_tasks_effective,
                mde_pp: plan.mde_pp,
                alpha: round4(input.config.significance),
                power: round4(input.config.power),
            },
            families,
            decision_trace: trace,
            notes,
            invalid_reasons: invalid,
            artifacts: Artifacts {
                summary: "summary.json".to_string(),
                matrix: "matrix.json".to_string(),
                cost: "cost.json".to_string(),
            },
        })
    }

    pub fn write(&self, path: &Path) -> Result<PathBuf, ArtifactError> {
        write_json_file(path, self)
    }

    /// Human-readable companion of step 4 (§15.1.9 step 5).
    #[must_use]
    pub fn report(&self) -> String {
        let mut lines = vec![
            "# Phase 0 gate report".to_string(),
            String::new(),
            format!(
                "- decision: **{}** (exit {})",
                self.decision, self.exit_code
            ),
            format!(
                "- min_tasks: {} (computed {})",
                self.power.min_tasks_effective, self.power.min_tasks_computed
            ),
            format!("- gate_config_hash: `{}`", self.gate_config_hash),
            String::new(),
            "| family | status | Δ_review | p | Δ_multi | p | n_eff |".to_string(),
            "|---|---|---|---|---|---|---|".to_string(),
        ];
        for (family, block) in &self.families {
            lines.push(format!(
                "| {family} | {} | {:.1} | {:.4} | {:.1} | {:.4} | {} |",
                block.status,
                block.delta_review.pp,
                block.delta_review.p,
                block.delta_multi.pp,
                block.delta_multi.p,
                block
                    .n_eff
                    .map_or_else(|| "null".to_string(), |value| format!("{value:.4}"))
            ));
        }
        for (title, items) in [
            ("Invalidity (§15.1.11)", &self.invalid_reasons),
            ("Notes", &self.notes),
        ] {
            if !items.is_empty() {
                lines.extend([String::new(), format!("## {title}"), String::new()]);
                lines.extend(items.iter().map(|item| format!("- {item}")));
            }
        }
        lines.join("\n") + "\n"
    }
}

struct Verdict {
    block: FamilyGate,
    trace: Vec<String>,
    notes: Vec<String>,
}

impl Verdict {
    /// The block is built once, before the rules run; a rule only decides the status.
    fn finish(
        mut block: FamilyGate,
        status: Status,
        trace: Vec<String>,
        notes: Vec<String>,
    ) -> Self {
        block.status = status;
        block.applicable = status != Status::InsufficientEvidence;
        Self {
            block,
            trace,
            notes,
        }
    }
}

fn evaluate_family(
    family: Family,
    input: &Inputs<'_>,
    plan: &PowerPlan,
) -> Result<Verdict, ArtifactError> {
    let key = family.to_string();
    let config = input.config;
    let alpha = config.significance;
    let result = input.summary.families.get(&key).ok_or_else(|| {
        ArtifactError::Config(format!("summary.json has no `{key}` family (§15.1.10)"))
    })?;
    // Step 2 is what legitimizes the equal-requests comparison, so it must have
    // scored the same tasks; otherwise `Δ_multi` describes a different task set.
    let eq_result = input.eq_summary.families.get(&key).ok_or_else(|| {
        ArtifactError::Config(format!(
            "the equal-requests run has no `{key}` family (§15.1.9)"
        ))
    })?;
    if eq_result.tasks != result.tasks {
        return Err(ArtifactError::Config(format!(
            "family {key}: the equal-requests run scored {} tasks but step 1 scored {}; \
             Δ_multi would not be comparable (§15.1.9)",
            eq_result.tasks, result.tasks
        )));
    }
    let matrix_block = input.matrix.families.get(&key).ok_or_else(|| {
        ArtifactError::Config(format!("matrix.json has no `{key}` family (§15.1.10)"))
    })?;

    let review_pp = config.threshold_pp(family, Rule::Review);
    let multi_pp = config.threshold_pp(family, Rule::Multi);
    // `Δ_review` and `Δ_sc` come from step 1 (`equal-generations`), while
    // `Δ_multi` is measured directly on step 2's `equal-requests` scores (§15.1.3, §15.1.9).
    let block = FamilyGate {
        applicable: true,
        status: Status::Justified,
        tasks: result.tasks,
        seeds: result.seeds,
        thresholds_used: Thresholds {
            review_pp,
            multi_pp,
        },
        delta_review: delta(
            &result.scores,
            family,
            Arm::PanelRank,
            Arm::PanelVerifyOnly,
            "equal-generations",
            input.results_ref.clone(),
            alpha,
        )?,
        delta_multi: delta(
            &eq_result.scores,
            family,
            Arm::PanelRank,
            Arm::SingleBestOfN,
            "equal-requests",
            input.eq_results_ref.clone(),
            alpha,
        )?,
        delta_sc: delta(
            &result.scores,
            family,
            Arm::SingleSelfConsistency,
            Arm::SingleBestOfN,
            "equal-generations",
            input.results_ref.clone(),
            alpha,
        )?,
        scores: result
            .scores
            .iter()
            .map(|(arm, scores)| (arm.clone(), round4(mean(scores))))
            .collect(),
        accuracy: result
            .accuracy
            .iter()
            .map(|(arm, value)| (arm.clone(), round4(*value)))
            .collect(),
        n_eff: matrix_block.n_eff.map(round4),
        rho_bar: matrix_block.rho_bar.map(round4),
        n_eff_source: format!("matrix.json#families.{key}"),
        human_agreement: result.human_agreement.map(round4),
    };

    let mut trace = Vec::new();
    let mut notes = Vec::new();

    // G1: without enough evidence the family may not be decided at all (§15.1.7).
    let insufficient = if result.tasks < plan.min_tasks_effective as usize {
        Some(format!(
            "tasks={} < min_tasks={}",
            result.tasks, plan.min_tasks_effective
        ))
    } else if result.seeds < config.seeds {
        Some(format!("seeds={} < seeds={}", result.seeds, config.seeds))
    } else if family == Family::Generation
        && result
            .human_agreement
            .is_none_or(|agreement| agreement < HUMAN_AGREEMENT_FLOOR)
    {
        // The oracle prints the floor with two decimals ("0.70"), not its own
        // shortest form; the trace is compared byte for byte (P0-09).
        Some(format!(
            "human_agreement={} < {HUMAN_AGREEMENT_FLOOR:.2}",
            py_opt(result.human_agreement)
        ))
    } else {
        None
    };
    if let Some(reason) = &insufficient {
        trace.push(format!("G1({key}): {reason} -> insufficient_evidence"));
        return Ok(Verdict::finish(
            block,
            Status::InsufficientEvidence,
            trace,
            notes,
        ));
    }
    trace.push(format!(
        "G1({key}): tasks={} >= min_tasks={}, seeds={}",
        result.tasks, plan.min_tasks_effective, result.seeds
    ));

    // G2: the independence precondition. An undefined estimate is written as
    // `multi_not_justified` (§15.1.10 ties a null `n_eff` to that status), and a
    // family without independence evidence may not be called justified (§15.1.7).
    let Some(n_eff) = matrix_block
        .n_eff
        .filter(|_| matrix_block.status == MatrixStatus::Ok)
    else {
        // A null estimate with `status=ok` is impossible for the producer, so the
        // fallback mirrors how the oracle prints a missing reason.
        let reason = matrix_block
            .undefined_reason
            .map_or_else(|| "None".to_string(), |reason| reason.to_string());
        trace.push(format!(
            "G2({key}): n_eff=None ({reason}) -> fail_independence -> multi_not_justified"
        ));
        notes.push(format!("{key}: n_eff tanimsiz; bagimsizlik kaniti yok"));
        return Ok(Verdict::finish(
            block,
            Status::MultiNotJustified,
            trace,
            notes,
        ));
    };
    // Printed the way the oracle prints a float, so a whole threshold stays `2.0`
    // instead of `2`; `decision_trace` is compared byte for byte (P0-09).
    let min_eff = py(config.min_effective_votes);
    if n_eff < config.min_effective_votes {
        trace.push(format!(
            "G2({key}): n_eff={n_eff:.4} < {min_eff} -> fail_independence -> multi_not_justified"
        ));
        notes.push(format!(
            "{key}: n_eff={n_eff:.4} < {min_eff}; panel dejenere"
        ));
        return Ok(Verdict::finish(
            block,
            Status::MultiNotJustified,
            trace,
            notes,
        ));
    }
    if n_eff < NOMINAL_INDEPENDENCE {
        notes.push(format!("{key}: dusuk etkin bagimsizlik (n_eff={n_eff:.4})"));
        trace.push(format!(
            "G2({key}): n_eff={n_eff:.4} >= {min_eff} (yumusak bant {min_eff}-{})",
            py(NOMINAL_INDEPENDENCE)
        ));
    } else {
        trace.push(format!(
            "G2({key}): n_eff={n_eff:.4} >= {}",
            py(NOMINAL_INDEPENDENCE)
        ));
    }

    // G3/G4: the threshold and the matched t-test, both must pass; a failed G4
    // outweighs a failed G3 (§15.1.7 status priority).
    let mut status = Status::Justified;
    if block.delta_review.pp < review_pp || block.delta_review.p >= alpha {
        status = Status::ReviewNotJustified;
        trace.push(format!(
            "G3({key}): delta_review.pp={:.1} {} {}, p_review={:.4} -> review_not_justified",
            block.delta_review.pp,
            comparison(block.delta_review.pp, review_pp),
            py(review_pp),
            block.delta_review.p
        ));
    } else {
        trace.push(format!(
            "G3({key}): delta_review.pp={:.1} >= {} ve p_review={:.4} < {} -> gecti",
            block.delta_review.pp,
            py(review_pp),
            block.delta_review.p,
            py(alpha)
        ));
    }
    if block.delta_multi.pp < multi_pp || block.delta_multi.p >= alpha {
        status = Status::MultiNotJustified;
        trace.push(format!(
            "G4({key}): delta_multi.pp={:.1} {} {}, p_multi={:.4} -> multi_not_justified",
            block.delta_multi.pp,
            comparison(block.delta_multi.pp, multi_pp),
            py(multi_pp),
            block.delta_multi.p
        ));
    } else {
        trace.push(format!(
            "G4({key}): delta_multi.pp={:.1} >= {} ve p_multi={:.4} < {} -> gecti",
            block.delta_multi.pp,
            py(multi_pp),
            block.delta_multi.p,
            py(alpha)
        ));
    }
    trace.push(format!("G5({key}): {status}"));

    Ok(Verdict::finish(block, status, trace, notes))
}

/// §15.1.7 merge: removal needs every family to agree, protection needs one.
pub(crate) fn merge(families: &BTreeMap<String, FamilyGate>) -> (Decision, Vec<String>) {
    let decided: Vec<(&String, Status)> = families
        .iter()
        .filter(|(_, block)| block.status != Status::InsufficientEvidence)
        .map(|(family, block)| (family, block.status))
        .collect();
    if decided.is_empty() {
        return (Decision::InsufficientEvidence, Vec::new());
    }
    if decided
        .iter()
        .any(|(family, status)| *family == "code" && *status == Status::Justified)
    {
        return (Decision::Keep, Vec::new());
    }
    if decided
        .iter()
        .any(|(_, status)| *status == Status::Justified)
    {
        return (
            Decision::KeepProvisional,
            vec!["code ailesi dogrulanmadi".to_string()],
        );
    }
    if decided
        .iter()
        .all(|(_, status)| *status == Status::MultiNotJustified)
    {
        return (Decision::RemoveMultiModel, Vec::new());
    }
    (Decision::RemoveReviewLayer, Vec::new())
}

/// §15.1.11 conditions, in the spec's numbering. (5) and the task shortfall are
/// family-level: they surface as G1, not here.
fn invalidity(input: &Inputs<'_>, plan: &PowerPlan, portfolio: &[PortfolioModel]) -> Vec<String> {
    let mut reasons = Vec::new();

    for entry in portfolio {
        if FRONTIER_MODELS.contains(&entry.model.to_lowercase().as_str()) {
            reasons.push(format!(
                "[1] hedef portfoy disi (frontier) model: {}",
                entry.model
            ));
        }
    }

    let protocol = &input.summary.provenance.protocol;
    let missing: Vec<String> = ARMS
        .iter()
        .map(ToString::to_string)
        .filter(|arm| !protocol.contains_key(arm))
        .collect();
    if !missing.is_empty() {
        reasons.push(format!(
            "[2] esitleme kanitlanamadi: protokolu eksik kollar {missing:?}"
        ));
    } else {
        let first = &protocol[&Arm::SingleBestOfN.to_string()];
        let mut differing = Vec::new();
        for arm in ARMS {
            let entry = &protocol[&arm.to_string()];
            if entry.max_tokens != first.max_tokens
                || entry.temperature != first.temperature
                || entry.prompt_template_id != first.prompt_template_id
            {
                differing.push(arm.to_string());
            }
        }
        if !differing.is_empty() {
            reasons.push(format!(
                "[2] esitleme bozuldu: {differing:?} farkli max_tokens/sicaklik/prompt ile kostu"
            ));
        }
        if ARMS
            .iter()
            .any(|arm| protocol[&arm.to_string()].budget != first.budget)
        {
            reasons
                .push("[2] esitleme bozuldu: toplam butce kollar arasinda farkli (§15.1.3)".into());
        }
        let best_of_n = &protocol[&Arm::SingleBestOfN.to_string()];
        let consistency = &protocol[&Arm::SingleSelfConsistency.to_string()];
        if best_of_n.samples_per_task != consistency.samples_per_task {
            reasons.push(format!(
                "[2] esitleme bozuldu: A ve B farkli n ile kostu (n_A={}, n_B={})",
                best_of_n.samples_per_task, consistency.samples_per_task
            ));
        }
    }

    match input.summary.provenance.gate_config_hash.as_deref() {
        Some(recorded) if recorded == input.gate_config_hash => {}
        Some(_) => reasons
            .push("[3] esikler kosudan sonra degisti: gate_config_hash uyusmuyor".to_string()),
        None => reasons.push(
            "[3] kosu gate_config_hash kaydetmedi; esikler dogrulanamaz (§15.1.11/3)".to_string(),
        ),
    }

    if input
        .summary
        .provenance
        .provider
        .eq_ignore_ascii_case("mock")
    {
        reasons.push("[4] MockProvider ile kosuldu (yalnizca adim 6 duman testi)".to_string());
    }

    if input.summary.provenance.seeds < 2 {
        reasons.push(format!(
            "[6] tek seed (seeds={}): seed'ler arasi varyans yok, GA guvenilmez",
            input.summary.provenance.seeds
        ));
    }

    match input.config.min_tasks {
        None => reasons
            .push("[7] min_tasks dondurulmadan kosuldu (pilot -> hesapla -> dondur)".to_string()),
        Some(frozen) if frozen != plan.min_tasks_effective => reasons.push(format!(
            "[7] donmus min_tasks={frozen} != yeniden hesaplanan {}",
            plan.min_tasks_effective
        )),
        Some(_) => {}
    }

    reasons
}

/// Extracts the model family prefix from a model identifier (e.g. `gemma2-9b` → `gemma`,
/// `qwen2.5-coder:7b` → `qwen`) rather than reusing the benchmark task family.
fn infer_model_family(model_id: &str) -> String {
    let lower = model_id.trim().to_ascii_lowercase();
    let prefix = lower
        .split([':', '/', '-', '_', '.'])
        .next()
        .unwrap_or(&lower);
    let stripped = prefix.trim_end_matches(|ch: char| ch.is_ascii_digit());
    if stripped.is_empty() {
        prefix.to_string()
    } else {
        stripped.to_string()
    }
}

/// §15.1.10 `scope.portfolio`: every model the matrix voted with, in order.
fn portfolio(matrix: &Matrix) -> Vec<PortfolioModel> {
    let mut models: Vec<PortfolioModel> = Vec::new();
    for block in matrix.families.values() {
        for model in &block.models {
            if !models.iter().any(|entry| entry.model == *model) {
                models.push(PortfolioModel {
                    model: model.clone(),
                    family: infer_model_family(model),
                });
            }
        }
    }
    models
}

/// §15.1.10 `delta`: matched difference, bootstrap CI, paired t-test, McNemar.
fn delta(
    scores: &BTreeMap<String, Vec<f64>>,
    family: Family,
    treatment: Arm,
    control: Arm,
    budget_profile: &str,
    results_ref: String,
    alpha: f64,
) -> Result<Delta, ArtifactError> {
    let (treatment_name, control_name) = (treatment.to_string(), control.to_string());
    let (Some(treatment_scores), Some(control_scores)) =
        (scores.get(&treatment_name), scores.get(&control_name))
    else {
        return Err(ArtifactError::Config(format!(
            "family {family}: summary.json has no scores for {treatment_name} or {control_name}"
        )));
    };
    if treatment_scores.len() != control_scores.len() {
        return Err(ArtifactError::Config(format!(
            "family {family}: {treatment_name} scored {} tasks but {control_name} scored {}",
            treatment_scores.len(),
            control_scores.len()
        )));
    }
    let diffs: Vec<f64> = treatment_scores
        .iter()
        .zip(control_scores)
        .map(|(treatment, control)| treatment - control)
        .collect();
    let (_, p) = paired_t_test(&diffs);
    let (b, c) = discordant(treatment_scores, control_scores);
    let interval = bootstrap_ci(
        &diffs,
        &format!("delta|{family}|{treatment_name}|{control_name}"),
    );

    Ok(Delta {
        treatment: treatment_name,
        control: control_name,
        budget_profile: budget_profile.to_string(),
        results_ref,
        pp: 100.0 * mean(&diffs),
        ci95: [100.0 * interval[0], 100.0 * interval[1]],
        p,
        p_mcnemar: mcnemar_exact_p(b, c),
        n_tasks: diffs.len(),
        significant: p < alpha,
    })
}

/// Binary endpoint for McNemar: a task counts at a half score or better
/// (§15.1.4's report metric, as the oracle defines it).
fn discordant(treatment: &[f64], control: &[f64]) -> (usize, usize) {
    let mut b = 0;
    let mut c = 0;
    for (treatment, control) in treatment.iter().zip(control) {
        match (*treatment >= 0.5, *control >= 0.5) {
            (true, false) => b += 1,
            (false, true) => c += 1,
            _ => {}
        }
    }
    (b, c)
}

/// Python's `str(float)` for the magnitudes a threshold or α can take: the
/// shortest round-trip form with a decimal point, so `2.0` must not print as `2`.
/// (Rust writes `1e-7` where Python writes `1e-07`; no threshold is that small.)
/// `decision_trace` is compared byte for byte against the oracle (P0-09).
fn py(value: f64) -> String {
    format!("{value:?}")
}

/// A failed rule prints the comparison it actually made: `>=`/`<` follows `pp`
/// alone, so a p-value failure above the threshold still reads `>=`.
fn comparison(pp: f64, threshold: f64) -> &'static str {
    if pp >= threshold { ">=" } else { "<" }
}

fn py_opt(value: Option<f64>) -> String {
    value.map_or_else(|| "None".to_string(), py)
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn sample_sd(values: &[f64]) -> f64 {
    let n = values.len();
    if n < 2 {
        return 0.0;
    }
    let mean = mean(values);
    (values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / (n - 1) as f64)
        .sqrt()
}

/// Paired t-test, two-sided: `(t, p)`. The primary endpoint is the stepped score,
/// so `p` is what G3/G4 read (§15.1.7).
fn paired_t_test(diffs: &[f64]) -> (f64, f64) {
    let n = diffs.len();
    if n < 2 {
        return (0.0, 1.0);
    }
    let mean = mean(diffs);
    let sd = sample_sd(diffs);
    if sd == 0.0 {
        return if mean == 0.0 {
            (0.0, 1.0)
        } else {
            (f64::INFINITY, 0.0)
        };
    }
    let t = mean / (sd / (n as f64).sqrt());
    let df = (n - 1) as f64;
    (t, beta_inc(df / 2.0, 0.5, df / (df + t * t)))
}

/// Exact McNemar p-value; `None` when no pair is discordant (§15.1.4).
fn mcnemar_exact_p(b: usize, c: usize) -> Option<f64> {
    let n = b + c;
    if n == 0 {
        return None;
    }
    let tail: f64 = (0..=b.min(c)).map(|i| binomial(n, i)).sum::<f64>() / 2f64.powi(n as i32);
    Some((2.0 * tail).min(1.0))
}

fn binomial(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |acc, i| acc * ((n - i) as f64) / ((i + 1) as f64))
}

/// Percentile bootstrap over tasks (the correlated unit), in score units.
fn bootstrap_ci(diffs: &[f64], seed: &str) -> [f64; 2] {
    if diffs.len() < 2 {
        let mean = mean(diffs);
        return [mean, mean];
    }
    let mut rng = Rng::new(seed);
    let n = diffs.len();
    let mut means = Vec::with_capacity(BOOTSTRAP_N);
    for _ in 0..BOOTSTRAP_N {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += diffs[rng.below(n)];
        }
        means.push(sum / n as f64);
    }
    means.sort_by(f64::total_cmp);
    [
        means[(0.025 * means.len() as f64) as usize],
        means[(0.975 * means.len() as f64) as usize - 1],
    ]
}

/// Regularized incomplete beta `I_x(a, b)` (continued fraction, Numerical Recipes).
fn beta_inc(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let lbeta = ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b);
    if x < (a + 1.0) / (a + b + 2.0) {
        (lbeta + a * x.ln() + b * (-x).ln_1p()).exp() * beta_cf(a, b, x) / a
    } else {
        1.0 - (lbeta + b * (1.0 - x).ln() + a * x.ln()).exp() * beta_cf(b, a, 1.0 - x) / b
    }
}

fn beta_cf(a: f64, b: f64, x: f64) -> f64 {
    const MAX_ITER: usize = 300;
    const EPS: f64 = 3e-16;
    const TINY: f64 = 1e-300;

    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < TINY {
        d = TINY;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=MAX_ITER {
        let m = m as f64;
        let m2 = 2.0 * m;
        let numerator = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + numerator * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + numerator / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        h *= d * c;
        let numerator = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + numerator * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + numerator / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if (delta - 1.0).abs() < EPS {
            break;
        }
    }
    h
}

/// Lanczos approximation (`g = 7`, `n = 9`); arguments here are always positive.
fn ln_gamma(x: f64) -> f64 {
    const COEFFICIENTS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let x = x - 1.0;
    let mut series = COEFFICIENTS[0];
    for (index, coefficient) in COEFFICIENTS.iter().enumerate().skip(1) {
        series += coefficient / (x + index as f64);
    }
    let t = x + 7.5;
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + series.ln()
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn round_1<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(round1(*value))
}

fn round_1_pair<S: Serializer>(value: &[f64; 2], serializer: S) -> Result<S::Ok, S::Error> {
    [round1(value[0]), round1(value[1])].serialize(serializer)
}

fn round_4<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(round4(*value))
}

fn round_4_opt<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(round4).serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::BudgetProfile;
    use crate::matrix::{FamilyMatrix, LabelSource, Phi, UndefinedReason};
    use crate::protocol::{Equalization, Protocol};
    use crate::summary::{FamilySummary, Provenance};
    use std::fs;
    use std::process::Command;

    const HASH: &str = "sha256:test";

    /// Two-family test fixture matching the frozen oracle's §15.1.6 schema, with a
    /// one-task floor so small fixtures can satisfy G1.
    fn gate_config(min_tasks: Option<u32>) -> GateConfig {
        GateConfig {
            target_delta_pp: 2.0,
            min_tasks_floor: 1,
            seeds: 2,
            min_tasks,
            task_families: vec![Family::Code, Family::Generation],
            min_gain_pp_review: 2.0,
            min_gain_pp_multi: 2.0,
            min_gain_pp_nonverifiable: 3.0,
            ..GateConfig::default()
        }
    }

    fn pilot() -> Pilot {
        Pilot {
            schema_version: SCHEMA_VERSION,
            family: "code".to_string(),
            tasks: 20,
            seeds: 2,
            arms: ["single-best-of-n".to_string(), "panel-rank".to_string()],
            sigma_d: 0.01,
            pi_d: 0.5,
            min_tasks_suggested: 2,
            mde_pp_at_suggested: 2.0,
        }
    }

    fn family(
        name: &str,
        tasks: usize,
        human_agreement: Option<f64>,
        arms: &[(&str, f64)],
    ) -> FamilySummary {
        let scores: BTreeMap<String, Vec<f64>> = arms
            .iter()
            .map(|(arm, value)| ((*arm).to_string(), vec![*value; tasks]))
            .collect();
        let accuracy = scores
            .iter()
            .map(|(arm, values)| {
                let full = values.iter().filter(|value| **value == 1.0).count();
                (arm.clone(), full as f64 / values.len() as f64)
            })
            .collect();
        FamilySummary {
            family: name.to_string(),
            tasks,
            seeds: 2,
            human_agreement,
            scores,
            accuracy,
        }
    }

    fn summary(profile: BudgetProfile, provider: &str, families: Vec<FamilySummary>) -> Summary {
        Summary {
            schema_version: SCHEMA_VERSION,
            provenance: Provenance {
                provider: provider.to_string(),
                gate_config_hash: Some(HASH.to_string()),
                seeds: 2,
                budget_profile: profile,
                protocol: Protocol::derive(profile, &Equalization::default(), 3, 3)
                    .unwrap()
                    .arms,
            },
            families: families
                .into_iter()
                .map(|family| (family.family.clone(), family))
                .collect(),
        }
    }

    /// Step 1: the four-arm run, D − C = 0.2 and D − A = 0.1 on every task.
    fn treated(tasks: usize) -> Vec<FamilySummary> {
        let arms = [
            ("single-best-of-n", 0.5),
            ("single-self-consistency", 0.5),
            ("panel-verify-only", 0.4),
            ("panel-rank", 0.6),
        ];
        vec![
            family("code", tasks, None, &arms),
            family("generation", tasks, Some(0.8), &arms),
        ]
    }

    /// Step 2: A and D only, so `Δ_multi` has its own equalization (§15.1.9).
    fn eq_run(code_tasks: usize, generation_tasks: usize, panel_score: f64) -> Summary {
        summary(
            BudgetProfile::EqualRequests,
            "ollama",
            vec![
                family(
                    "code",
                    code_tasks,
                    None,
                    &[("single-best-of-n", 0.5), ("panel-rank", panel_score)],
                ),
                family(
                    "generation",
                    generation_tasks,
                    Some(0.8),
                    &[("single-best-of-n", 0.5), ("panel-rank", panel_score)],
                ),
            ],
        )
    }

    fn matrix(n_eff: Option<f64>, rho_bar: Option<f64>) -> Matrix {
        let mut families = BTreeMap::new();
        for name in ["code", "generation"] {
            families.insert(
                name.to_string(),
                FamilyMatrix {
                    label_source: LabelSource::ValidationPassed,
                    models: vec![
                        "model-a".to_string(),
                        "model-b".to_string(),
                        "model-c".to_string(),
                    ],
                    tasks_shared: 30,
                    n_eff_min_shared_tasks: 20,
                    rho_bar,
                    rho_bar_ci95: n_eff.map(|_| [0.0, 0.0]),
                    n_eff,
                    status: if n_eff.is_some() {
                        MatrixStatus::Ok
                    } else {
                        MatrixStatus::Undefined
                    },
                    undefined_reason: if n_eff.is_some() {
                        None
                    } else {
                        Some(UndefinedReason::NoValidPairs)
                    },
                    phi: Phi {
                        matrix: vec![vec![Some(1.0); 3]; 3],
                        pairs: Vec::new(),
                        excluded: Vec::new(),
                    },
                },
            );
        }
        Matrix {
            schema_version: SCHEMA_VERSION,
            families,
        }
    }

    fn build(
        config: &GateConfig,
        primary: &Summary,
        eq_summary: &Summary,
        matrix: &Matrix,
        pilot: &Pilot,
    ) -> Result<Gate, ArtifactError> {
        Gate::build(Inputs {
            config,
            gate_config_hash: HASH,
            summary: primary,
            eq_summary,
            matrix,
            pilot,
            results_ref: "results/phase0/summary.json".to_string(),
            eq_results_ref: "results/phase0-eq/summary.json".to_string(),
            generated_at: "2026-01-01T00:00:00Z".to_string(),
        })
    }

    fn oracle_errors(gate: &Gate, tag: &str) -> Vec<String> {
        let available = Command::new("python3").arg("--version").output();
        if available.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return Vec::new();
        }
        let dir = std::env::temp_dir().join(format!("converge-p0-07-{tag}-{}", std::process::id()));
        let path = dir.join("gate.json");
        gate.write(&path).unwrap();

        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        let script = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
errors = module._check_gate(Path(sys.argv[2]))
print('\n'.join(errors))
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&oracle)
            .arg(&path)
            .output()
            .unwrap();
        let errors: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(ToString::to_string)
            .collect();
        let _ = fs::remove_dir_all(&dir);
        if !out.status.success() {
            return vec![format!(
                "oracle failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )];
        }
        errors
    }

    /// §14.1 test 51: a justified panel passes the contract and the frozen oracle.
    #[test]
    fn test51_keep_satisfies_the_contract_and_the_oracle() {
        let config = gate_config(Some(10));
        let primary = summary(BudgetProfile::EqualGenerations, "ollama", treated(10));
        let gate = build(
            &config,
            &primary,
            &eq_run(10, 10, 0.6),
            &matrix(Some(3.0), Some(0.0)),
            &pilot(),
        )
        .unwrap();

        assert_eq!(gate.decision, Decision::Keep);
        assert_eq!(gate.exit_code, EXIT_KEEP);
        assert!(
            gate.invalid_reasons.is_empty(),
            "{:?}",
            gate.invalid_reasons
        );
        assert_eq!(gate.scope.min_tasks, 10);
        assert_eq!(gate.power.min_tasks_effective, 10);
        let code = &gate.families["code"];
        assert_eq!(code.status, Status::Justified);
        assert_eq!(code.delta_review.budget_profile, "equal-generations");
        assert_eq!(code.delta_multi.budget_profile, "equal-requests");
        // D − C = 0.2 and D − A = 0.1 with no spread: pp is exact, p is 0.
        assert!((code.delta_review.pp - 20.0).abs() < 1e-9);
        assert!((code.delta_multi.pp - 10.0).abs() < 1e-9);
        assert_eq!(code.delta_review.p, 0.0);
        assert!(code.delta_review.significant);

        let errors = oracle_errors(&gate, "keep");
        assert!(errors.is_empty(), "{errors:?}");

        // §14.1 test 51 through the production validator (P0-08).
        crate::schema::check_gate(&gate).unwrap();
        let mut broken = gate.clone();
        broken.exit_code = EXIT_REMOVE;
        assert!(crate::schema::check_gate(&broken).is_err());
    }

    /// The merge rule reaches all five decisions (§15.1.7).
    #[test]
    fn merge_reaches_every_decision() {
        let config = gate_config(Some(10));
        let independent = matrix(Some(3.0), Some(0.0));

        let keep = build(
            &config,
            &summary(BudgetProfile::EqualGenerations, "ollama", treated(10)),
            &eq_run(10, 10, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(keep.decision, Decision::Keep);

        // Only `generation` is justified: protection without the verifiable family.
        let mut provisional_families = treated(10);
        provisional_families[0].tasks = 5;
        for scores in provisional_families[0].scores.values_mut() {
            scores.truncate(5);
        }
        let provisional = build(
            &config,
            &summary(
                BudgetProfile::EqualGenerations,
                "ollama",
                provisional_families,
            ),
            &eq_run(5, 10, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(provisional.decision, Decision::KeepProvisional);
        assert!(provisional.notes.iter().any(|note| note.contains("code")));

        // Both families collapse on independence: the multi-model claim fails.
        let remove_multi = build(
            &config,
            &summary(BudgetProfile::EqualGenerations, "ollama", treated(10)),
            &eq_run(10, 10, 0.6),
            &matrix(Some(1.2), Some(0.75)),
            &pilot(),
        )
        .unwrap();
        assert_eq!(remove_multi.decision, Decision::RemoveMultiModel);
        assert_eq!(remove_multi.exit_code, EXIT_REMOVE);

        // Review helps, multiple models do not: the review layer goes.
        let weak_review = [
            ("single-best-of-n", 0.4),
            ("single-self-consistency", 0.4),
            ("panel-verify-only", 0.6),
            ("panel-rank", 0.61),
        ];
        let remove_review = build(
            &config,
            &summary(
                BudgetProfile::EqualGenerations,
                "ollama",
                vec![
                    family("code", 10, None, &weak_review),
                    family("generation", 10, Some(0.8), &weak_review),
                ],
            ),
            &eq_run(10, 10, 0.61),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(remove_review.decision, Decision::RemoveReviewLayer);

        // Below the frozen count nothing can be decided.
        let insufficient = build(
            &config,
            &summary(BudgetProfile::EqualGenerations, "ollama", treated(5)),
            &eq_run(5, 5, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(insufficient.decision, Decision::InsufficientEvidence);
    }

    /// §15.1.11: any violation closes the gate, whatever the deltas say.
    #[test]
    fn invalidity_closes_the_gate() {
        let config = gate_config(Some(10));
        let independent = matrix(Some(3.0), Some(0.0));

        let mocked = build(
            &config,
            &summary(BudgetProfile::EqualGenerations, "mock", treated(10)),
            &eq_run(10, 10, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(mocked.decision, Decision::InsufficientEvidence);
        assert_eq!(mocked.exit_code, EXIT_INSUFFICIENT);
        assert!(mocked.invalid_reasons.iter().any(|r| r.starts_with("[4]")));
        // The family itself was decidable; the measurement is what is void.
        assert!(mocked.families["code"].applicable);
        // The invalid branch of test 51: invalid reasons force exit 11.
        crate::schema::check_gate(&mocked).unwrap();
        let errors = oracle_errors(&mocked, "mock");
        assert!(errors.is_empty(), "{errors:?}");

        // `min_tasks` never frozen: step 1 ran before step 0b's value was written.
        let unfrozen = build(
            &gate_config(None),
            &summary(BudgetProfile::EqualGenerations, "ollama", treated(10)),
            &eq_run(10, 10, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert_eq!(unfrozen.decision, Decision::InsufficientEvidence);
        assert!(
            unfrozen
                .invalid_reasons
                .iter()
                .any(|r| r.starts_with("[7]"))
        );

        // A frontier model in the portfolio voids the measurement (§15.1.11/1).
        let mut frontier = matrix(Some(3.0), Some(0.0));
        frontier.families.get_mut("code").unwrap().models[0] = "gpt-4.1".to_string();
        let tainted = build(
            &config,
            &summary(BudgetProfile::EqualGenerations, "ollama", treated(10)),
            &eq_run(10, 10, 0.6),
            &frontier,
            &pilot(),
        )
        .unwrap();
        assert_eq!(tainted.decision, Decision::InsufficientEvidence);
        assert!(tainted.invalid_reasons.iter().any(|r| r.starts_with("[1]")));

        // A stale hash means the thresholds changed after the run.
        let mut stale = summary(BudgetProfile::EqualGenerations, "ollama", treated(10));
        stale.provenance.gate_config_hash = Some("sha256:old".to_string());
        let changed = build(
            &config,
            &stale,
            &eq_run(10, 10, 0.6),
            &independent,
            &pilot(),
        )
        .unwrap();
        assert!(changed.invalid_reasons.iter().any(|r| r.starts_with("[3]")));
    }

    /// The paired t-test must agree with the oracle's own implementation.
    #[test]
    fn paired_t_test_matches_the_oracle() {
        let available = Command::new("python3").arg("--version").output();
        if available.map(|out| !out.status.success()).unwrap_or(true) {
            eprintln!("python3 not available: oracle cross-check skipped");
            return;
        }
        let vectors: [Vec<f64>; 3] = [
            vec![0.1, 0.2, -0.1, 0.4, 0.0, 0.3, -0.2, 0.25],
            vec![0.5, 0.5, 0.5, 0.5, 0.5, 0.5],
            vec![2.0, -1.0, 0.5, 0.0, 1.5, -0.5, 0.75, -0.25, 1.0, 0.1],
        ];
        let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/gate_proto.py");
        for diffs in &vectors {
            let script = r#"
import importlib.util, sys
spec = importlib.util.spec_from_file_location('oracle', sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
diffs = [float(x) for x in sys.argv[2].split(',')]
print(f"{module.t_test_paired(diffs)[1]:.17g}")
"#;
            let list = diffs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let out = Command::new("python3")
                .arg("-c")
                .arg(script)
                .arg(&oracle)
                .arg(&list)
                .output()
                .unwrap();
            assert!(out.status.success());
            let expected: f64 = String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let (_, p) = paired_t_test(diffs);
            assert!(
                (p - expected).abs() < 1e-9,
                "p={p} != oracle {expected} for {diffs:?}"
            );
        }
    }

    /// `Δ_multi` is measured from step 2 (`equal-requests`), while `Δ_review` and
    /// `Δ_sc` stay on step 1 (`equal-generations`, §15.1.3 / §15.1.9).
    #[test]
    fn delta_multi_is_measured_from_step_two() {
        let config = gate_config(Some(10));
        let primary = summary(BudgetProfile::EqualGenerations, "ollama", treated(10));
        // Step 1 has D - A = 0.6 - 0.5 = +0.10 (+10 pp), D - C = 0.6 - 0.4 = +0.20 (+20 pp);
        // Step 2 has D - A = 0.7 - 0.5 = +0.20 (+20 pp).
        let gate = build(
            &config,
            &primary,
            &eq_run(10, 10, 0.7),
            &matrix(Some(3.0), Some(0.0)),
            &pilot(),
        )
        .unwrap();
        let code = &gate.families["code"];
        assert!((code.delta_multi.pp - 20.0).abs() < 1e-9);
        assert!((code.delta_review.pp - 20.0).abs() < 1e-9);
        assert_eq!(
            code.delta_multi.results_ref,
            "results/phase0-eq/summary.json"
        );
        assert_eq!(code.delta_review.results_ref, "results/phase0/summary.json");
        crate::schema::check_gate(&gate).unwrap();
    }

    #[test]
    fn portfolio_infers_model_families_instead_of_task_family() {
        let mut custom = matrix(Some(3.0), Some(0.0));
        for block in custom.families.values_mut() {
            block.models = vec![
                "gemma2-9b".to_string(),
                "llama3-1-8b".to_string(),
                "mistral-7b".to_string(),
            ];
        }
        let entries = portfolio(&custom);
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|entry| (entry.model.as_str(), entry.family.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("gemma2-9b", "gemma"),
                ("llama3-1-8b", "llama"),
                ("mistral-7b", "mistral"),
            ]
        );
        assert_eq!(infer_model_family("qwen2.5-coder:7b"), "qwen");
        assert_eq!(infer_model_family("model-a"), "model");
    }

    /// Task counts must match between the two runs, otherwise Δ is not comparable.
    #[test]
    fn mismatched_task_counts_are_a_config_error() {
        let config = gate_config(Some(10));
        let primary = summary(BudgetProfile::EqualGenerations, "ollama", treated(10));
        let err = build(
            &config,
            &primary,
            &eq_run(8, 8, 0.6),
            &matrix(Some(3.0), Some(0.0)),
            &pilot(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("comparable"), "{err}");
    }

    /// A `code`-only gate config evaluates only `code`, passes `schema::check_gate`,
    /// and reaches `Keep` without requiring `generation` or `human_agreement`.
    #[test]
    fn code_only_gate_reaches_keep_without_generation() {
        let mut config = GateConfig::committed();
        config.min_tasks_floor = 1;
        config.min_tasks = Some(10);
        config.seeds = 2;
        assert_eq!(config.task_families, vec![Family::Code]);

        let step1_arms = [
            ("single-best-of-n", 0.5),
            ("single-self-consistency", 0.5),
            ("panel-verify-only", 0.4),
            ("panel-rank", 0.6),
        ];
        let primary = summary(
            BudgetProfile::EqualGenerations,
            "ollama",
            vec![family("code", 10, None, &step1_arms)],
        );
        let eq = summary(
            BudgetProfile::EqualRequests,
            "ollama",
            vec![family(
                "code",
                10,
                None,
                &[("single-best-of-n", 0.5), ("panel-rank", 0.6)],
            )],
        );
        let mut mat = matrix(Some(3.0), Some(0.0));
        mat.families.remove("generation");

        let gate = build(&config, &primary, &eq, &mat, &pilot()).unwrap();
        assert_eq!(gate.decision, Decision::Keep);
        assert_eq!(gate.exit_code, EXIT_KEEP);
        assert_eq!(gate.scope.families, vec!["code"]);
        assert!(gate.families.contains_key("code"));
        assert!(!gate.families.contains_key("generation"));
        assert!(
            gate.invalid_reasons.is_empty(),
            "{:?}",
            gate.invalid_reasons
        );
        crate::schema::check_gate(&gate).unwrap();
    }
}
