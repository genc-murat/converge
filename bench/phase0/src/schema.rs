//! §15.1.10 artifact contract — one validator for every Phase 0 document
//! (task `P0-08`; §14.1 tests 51/53/54 and the pilot schema).
//!
//! A Rust field set already fixes the *shape*; what it cannot fix are the
//! cross-field invariants a hand-edited file breaks: `pp` against `scores`,
//! `n_eff` against `ρ̄`, `exit_code` against `decision`, φ pair coverage, the
//! equalization of the four arms. Those live here, in one module, and run on
//! every document the harness writes **and** on every document it reads back:
//! a broken `summary.json` or `matrix.json` is an input error (exit 2) and never
//! reaches a decision.
//!
//! Rounding is not re-checked: the writers are the only producers and round on
//! the way out (§15.1.10 rule 3), so what can still be wrong is a value, not its
//! decimal count. Numeric checks therefore allow the writer's rounding step.

use std::collections::BTreeSet;

use crate::cli::Arm;
use crate::gate::{Decision, FamilyGate, Gate, Status as GateStatus, merge};
use crate::matrix::{
    ExclusionReason, FamilyMatrix, LabelSource, Matrix, Status as MatrixStatus, UndefinedReason,
};
use crate::runs::Pilot;
use crate::summary::{ArtifactError, SCHEMA_VERSION, Summary};

/// §15.1.10: every step-1 protocol and score block carries these four arms.
pub const FOUR_ARMS: [Arm; 4] = [
    Arm::SingleBestOfN,
    Arm::SingleSelfConsistency,
    Arm::PanelVerifyOnly,
    Arm::PanelRank,
];
/// Step 2 runs the two ends of the comparison it reports (§15.1.9).
pub const STEP_TWO_ARMS: [Arm; 2] = [Arm::SingleBestOfN, Arm::PanelRank];

const FAMILIES: [&str; 2] = ["code", "generation"];
/// The oracle bounds the portfolio at 50 models; nothing larger is a panel.
const MAX_PORTFOLIO: usize = 50;
/// `matrix.json` derives `n_eff` from the *written* `ρ̄`, so only `n_eff`'s own
/// four-decimal rounding is left (`gate_proto.py` test 53 allows 5e-5).
const NEFF_TOLERANCE: f64 = 5e-5;
/// `gate.json` drops the portfolio size, so `n_eff` can only be matched against
/// every admissible size; the oracle allows 2e-3 for that (§14.1 test 51).
const GATE_NEFF_TOLERANCE: f64 = 2e-3;
/// `pp` is written with one decimal (§15.1.10 rule 3), so 100·Δscores misses it.
const PP_TOLERANCE: f64 = 0.1;
/// `ci95` endpoints are rounded the same way and can tie with `pp`.
const CI_TOLERANCE: f64 = 0.05;
/// Exactly at `α`, rounding `p` may honestly flip `significant`.
const ALPHA_TOLERANCE: f64 = 1e-4;

/// Collects every violation of one document, so a call reports all of them.
struct Problems {
    artifact: &'static str,
    items: Vec<String>,
}

impl Problems {
    fn new(artifact: &'static str) -> Self {
        Self {
            artifact,
            items: Vec::new(),
        }
    }

    fn check(&mut self, ok: bool, problem: impl FnOnce() -> String) {
        if !ok {
            self.items.push(problem());
        }
    }

    fn push(&mut self, problem: impl Into<String>) {
        self.items.push(problem.into());
    }

    fn finish(self) -> Result<(), ArtifactError> {
        if self.items.is_empty() {
            Ok(())
        } else {
            Err(ArtifactError::Schema {
                artifact: self.artifact,
                problems: self.items,
            })
        }
    }
}

/// `pilot.json`: the power plan's only input must be measurable and decision-free.
pub fn check_pilot(pilot: &Pilot) -> Result<(), ArtifactError> {
    let mut p = Problems::new("pilot.json");
    p.check(pilot.schema_version == SCHEMA_VERSION, || {
        format!(
            "schema_version={} != {SCHEMA_VERSION}",
            pilot.schema_version
        )
    });
    p.check(FAMILIES.contains(&pilot.family.as_str()), || {
        format!("unknown family {:?}", pilot.family)
    });
    p.check(pilot.tasks >= 2, || {
        format!("tasks={} < 2, σ̂_d needs two matched tasks", pilot.tasks)
    });
    p.check(pilot.seeds >= 1, || format!("seeds={} < 1", pilot.seeds));
    p.check(pilot.sigma_d.is_finite() && pilot.sigma_d > 0.0, || {
        format!("sigma_d={:?} must be finite and > 0", pilot.sigma_d)
    });
    p.check((0.0..=1.0).contains(&pilot.pi_d), || {
        format!("pi_d={:?} outside [0, 1]", pilot.pi_d)
    });
    p.check(
        pilot.arms == [FOUR_ARMS[0].to_string(), FOUR_ARMS[3].to_string()],
        || {
            format!(
                "arms={:?}, expected [single-best-of-n, panel-rank]",
                pilot.arms
            )
        },
    );
    p.check(pilot.min_tasks_suggested >= 1, || {
        format!("min_tasks_suggested={} < 1", pilot.min_tasks_suggested)
    });
    p.check(
        pilot.mde_pp_at_suggested.is_finite() && pilot.mde_pp_at_suggested > 0.0,
        || {
            format!(
                "mde_pp_at_suggested={:?} must be finite and > 0",
                pilot.mde_pp_at_suggested
            )
        },
    );
    p.finish()
}

/// `summary.json` (test 54): the arms that ran, the equalization and the scores
/// must agree with each other; §15.1.11 reads run evidence from here alone.
pub fn check_summary(summary: &Summary, expected: &[Arm]) -> Result<(), ArtifactError> {
    let mut p = Problems::new("summary.json");
    p.check(summary.schema_version == SCHEMA_VERSION, || {
        format!(
            "schema_version={} != {SCHEMA_VERSION}",
            summary.schema_version
        )
    });

    let provenance = &summary.provenance;
    p.check(!provenance.provider.is_empty(), || {
        "provenance.provider is empty".to_string()
    });
    p.check(provenance.seeds >= 1, || {
        format!("provenance.seeds={} < 1", provenance.seeds)
    });
    p.check(
        provenance
            .gate_config_hash
            .as_deref()
            .is_none_or(|hash| hash.starts_with("sha256:")),
        || {
            format!(
                "provenance.gate_config_hash={:?} is not 'sha256:…'",
                provenance.gate_config_hash
            )
        },
    );

    let protocol = &provenance.protocol;
    check_arm_set(&mut p, "provenance.protocol", protocol.keys(), &FOUR_ARMS);
    for arm in FOUR_ARMS {
        let Some(entry) = protocol.get(&arm.to_string()) else {
            continue;
        };
        p.check(entry.max_tokens > 0, || {
            format!("provenance.protocol.{arm}.max_tokens={}", entry.max_tokens)
        });
        p.check(entry.samples_per_task >= 1, || {
            format!(
                "provenance.protocol.{arm}.samples_per_task={}",
                entry.samples_per_task
            )
        });
        p.check(entry.budget >= 1, || {
            format!("provenance.protocol.{arm}.budget={}", entry.budget)
        });
        p.check(!entry.prompt_template_id.is_empty(), || {
            format!("provenance.protocol.{arm}.prompt_template_id is empty")
        });
        p.check(entry.temperature >= 0.0, || {
            format!(
                "provenance.protocol.{arm}.temperature={}",
                entry.temperature
            )
        });
    }
    if let Some(reference) = protocol.get(&FOUR_ARMS[0].to_string()) {
        for arm in FOUR_ARMS {
            let Some(entry) = protocol.get(&arm.to_string()) else {
                continue;
            };
            p.check(
                entry.max_tokens == reference.max_tokens
                    && entry.temperature == reference.temperature
                    && entry.prompt_template_id == reference.prompt_template_id,
                || format!("arm {arm} broke the equalized controls (§15.1.2)"),
            );
            p.check(entry.budget == reference.budget, || {
                format!("arm {arm} ran with a different total budget (§15.1.3)")
            });
        }
    }
    if let (Some(best_of_n), Some(consistency)) = (
        protocol.get(&FOUR_ARMS[0].to_string()),
        protocol.get(&FOUR_ARMS[1].to_string()),
    ) {
        p.check(
            best_of_n.samples_per_task == consistency.samples_per_task,
            || {
                format!(
                    "A/B ran with different n ({} vs {})",
                    best_of_n.samples_per_task, consistency.samples_per_task
                )
            },
        );
    }

    p.check(!summary.families.is_empty(), || {
        "families is empty".to_string()
    });
    for (key, family) in &summary.families {
        p.check(FAMILIES.contains(&key.as_str()), || {
            format!("unknown family {key:?}")
        });
        p.check(family.family == *key, || {
            format!("families.{key}.family={:?}", family.family)
        });
        p.check(family.tasks >= 1, || {
            format!("families.{key}.tasks={} < 1", family.tasks)
        });
        p.check(family.seeds >= 1, || {
            format!("families.{key}.seeds={} < 1", family.seeds)
        });
        if let Some(agreement) = family.human_agreement {
            p.check((0.0..=1.0).contains(&agreement), || {
                format!("families.{key}.human_agreement={agreement} outside [0, 1]")
            });
        }
        check_arm_set(
            &mut p,
            &format!("families.{key}.scores"),
            family.scores.keys(),
            expected,
        );
        // `accuracy` is derived from `scores`, so it cannot describe other arms.
        p.check(family.accuracy.keys().eq(family.scores.keys()), || {
            format!("families.{key}.accuracy covers different arms than scores")
        });
        for (arm, scores) in &family.scores {
            p.check(scores.len() == family.tasks, || {
                format!(
                    "families.{key}.scores[{arm}] has {} entries, tasks={}",
                    scores.len(),
                    family.tasks
                )
            });
            if let Some(bad) = scores.iter().find(|score| !(0.0..=1.0).contains(*score)) {
                p.push(format!(
                    "families.{key}.scores[{arm}] has {bad} outside [0, 1]"
                ));
            }
            if let Some(value) = family.accuracy.get(arm) {
                p.check((0.0..=1.0).contains(value), || {
                    format!("families.{key}.accuracy[{arm}]={value} outside [0, 1]")
                });
            }
        }
    }
    p.finish()
}

/// `matrix.json` (test 53): φ, `ρ̄` and `n_eff` must describe one panel.
pub fn check_matrix(matrix: &Matrix) -> Result<(), ArtifactError> {
    let mut p = Problems::new("matrix.json");
    p.check(matrix.schema_version == SCHEMA_VERSION, || {
        format!(
            "schema_version={} != {SCHEMA_VERSION}",
            matrix.schema_version
        )
    });
    p.check(!matrix.families.is_empty(), || {
        "families is empty".to_string()
    });
    for (key, block) in &matrix.families {
        p.check(FAMILIES.contains(&key.as_str()), || {
            format!("unknown family {key:?}")
        });
        check_family_matrix(&mut p, key, block);
    }
    p.finish()
}

fn check_family_matrix(p: &mut Problems, key: &str, block: &FamilyMatrix) {
    let n = block.models.len();
    let unique: BTreeSet<&String> = block.models.iter().collect();
    p.check(unique.len() == n, || {
        format!("families.{key}.models repeats a model")
    });
    let expected_label = match key {
        "code" => LabelSource::ValidationPassed,
        _ => LabelSource::BlindJudgeReference,
    };
    p.check(block.label_source == expected_label, || {
        format!(
            "families.{key}.label_source={:?}, expected {expected_label:?} (§15.1.7 G2)",
            block.label_source
        )
    });
    p.check(block.n_eff_min_shared_tasks >= 1, || {
        format!(
            "families.{key}.n_eff_min_shared_tasks={}",
            block.n_eff_min_shared_tasks
        )
    });

    let phi = &block.phi;
    p.check(phi.matrix.len() == n, || {
        format!(
            "families.{key}.phi.matrix has {} rows, models={n}",
            phi.matrix.len()
        )
    });
    for (i, row) in phi.matrix.iter().enumerate() {
        p.check(row.len() == n, || {
            format!(
                "families.{key}.phi.matrix[{i}] has {} cells, models={n}",
                row.len()
            )
        });
        p.check(row.get(i) == Some(&Some(1.0)), || {
            format!("families.{key}.phi.matrix[{i}][{i}] is not 1.0")
        });
        for (j, cell) in row.iter().enumerate() {
            if let Some(mirror) = phi.matrix.get(j).and_then(|row| row.get(i)) {
                p.check(cell == mirror, || {
                    format!("families.{key}.phi.matrix is not symmetric at [{i}][{j}]")
                });
            }
        }
    }

    let mut covered: BTreeSet<(usize, usize)> = BTreeSet::new();
    for pair in &phi.pairs {
        let Some((i, j)) = indices(&block.models, &pair.a, &pair.b) else {
            p.push(format!(
                "families.{key}.phi.pairs {}–{} names a model outside `models`",
                pair.a, pair.b
            ));
            continue;
        };
        let cell = phi
            .matrix
            .get(i)
            .and_then(|row| row.get(j))
            .copied()
            .flatten();
        p.check(cell == Some(pair.phi), || {
            format!(
                "families.{key}.phi.pairs {}–{} φ={} but matrix[{i}][{j}]={cell:?}",
                pair.a, pair.b, pair.phi
            )
        });
        p.check((-1.0..=1.0).contains(&pair.phi), || {
            format!(
                "families.{key}.phi.pairs {}–{} φ outside [−1, 1]",
                pair.a, pair.b
            )
        });
        p.check(pair.shared_tasks >= 1, || {
            format!(
                "families.{key}.phi.pairs {}–{} shared_tasks={}",
                pair.a, pair.b, pair.shared_tasks
            )
        });
        p.check(covered.insert((i, j)), || {
            format!(
                "families.{key}.phi lists the pair {}–{} twice",
                pair.a, pair.b
            )
        });
    }
    for excluded in &phi.excluded {
        let Some((i, j)) = indices(&block.models, &excluded.a, &excluded.b) else {
            p.push(format!(
                "families.{key}.phi.excluded {}–{} names a model outside `models`",
                excluded.a, excluded.b
            ));
            continue;
        };
        let cell = phi
            .matrix
            .get(i)
            .and_then(|row| row.get(j))
            .copied()
            .flatten();
        p.check(cell.is_none(), || {
            format!(
                "families.{key}.phi.excluded {}–{} is skipped but the matrix has a value",
                excluded.a, excluded.b
            )
        });
        // Every pair votes on the same aligned sample (§4.3.3), so the reason is
        // the count's own consequence: below the threshold nothing is admissible.
        p.check(
            (excluded.shared_tasks < block.n_eff_min_shared_tasks)
                == matches!(excluded.reason, ExclusionReason::InsufficientSharedTasks),
            || {
                format!(
                    "families.{key}.phi.excluded {}–{}: {} shared tasks against threshold {} — \
                     `insufficient_shared_tasks` below it, `degenerate_marginal` at or above",
                    excluded.a, excluded.b, excluded.shared_tasks, block.n_eff_min_shared_tasks
                )
            },
        );
        p.check(covered.insert((i, j)), || {
            format!(
                "families.{key}.phi lists the pair {}–{} twice",
                excluded.a, excluded.b
            )
        });
    }
    for i in 0..n {
        for j in (i + 1)..n {
            p.check(covered.contains(&(i, j)), || {
                format!(
                    "families.{key}.phi does not account for the pair {}–{}",
                    block.models[i], block.models[j]
                )
            });
        }
    }

    match block.status {
        MatrixStatus::Undefined => {
            p.check(
                block.n_eff.is_none() && block.rho_bar.is_none() && block.rho_bar_ci95.is_none(),
                || format!("families.{key}: status=undefined with a computed n_eff/rho_bar"),
            );
            let expected = match n {
                0 => UndefinedReason::NoVerifierEvidence,
                1 => UndefinedReason::SingleModel,
                _ => UndefinedReason::NoValidPairs,
            };
            p.check(block.undefined_reason == Some(expected), || {
                format!(
                    "families.{key}.undefined_reason={:?}, expected {expected:?} for {n} model(s)",
                    block.undefined_reason
                )
            });
        }
        MatrixStatus::Ok => {
            p.check(block.undefined_reason.is_none(), || {
                format!(
                    "families.{key}.undefined_reason set while status=ok ({:?})",
                    block.undefined_reason
                )
            });
            match (block.n_eff, block.rho_bar) {
                (Some(n_eff), Some(rho_bar)) => {
                    p.check((1.0..=n as f64).contains(&n_eff), || {
                        format!("families.{key}.n_eff={n_eff} outside [1, {n}]")
                    });
                    p.check((-1.0..=1.0).contains(&rho_bar), || {
                        format!("families.{key}.rho_bar={rho_bar} outside [−1, 1]")
                    });
                    if n >= 2 {
                        let expected = n as f64 / (1.0 + (n as f64 - 1.0) * rho_bar);
                        p.check((expected - n_eff).abs() <= NEFF_TOLERANCE, || {
                            format!("families.{key}.n_eff={n_eff} != n/(1+(n−1)·ρ̄)={expected:.4}")
                        });
                    }
                }
                _ => p.push(format!(
                    "families.{key}: status=ok needs both n_eff and rho_bar"
                )),
            }
        }
    }
}

/// `gate.json` (test 51): the decision's single source of truth.
pub fn check_gate(gate: &Gate) -> Result<(), ArtifactError> {
    let mut p = Problems::new("gate.json");
    p.check(gate.schema_version == SCHEMA_VERSION, || {
        format!("schema_version={} != {SCHEMA_VERSION}", gate.schema_version)
    });
    p.check(gate.exit_code == gate.decision.exit_code(), || {
        format!(
            "exit_code={} != {} for decision={}",
            gate.exit_code,
            gate.decision.exit_code(),
            gate.decision
        )
    });
    p.check(gate.gate_config_hash.starts_with("sha256:"), || {
        format!(
            "gate_config_hash={:?} is not 'sha256:…'",
            gate.gate_config_hash
        )
    });

    let scope = &gate.scope;
    p.check(scope.tasks >= 1, || format!("scope.tasks={}", scope.tasks));
    p.check(scope.seeds >= 1, || format!("scope.seeds={}", scope.seeds));
    p.check(scope.min_tasks == gate.power.min_tasks_effective, || {
        format!(
            "scope.min_tasks={} != power.min_tasks_effective={}",
            scope.min_tasks, gate.power.min_tasks_effective
        )
    });
    p.check(
        scope.families.iter().cloned().collect::<BTreeSet<_>>()
            == gate.families.keys().cloned().collect::<BTreeSet<_>>(),
        || {
            format!(
                "scope.families={:?} != families keys {:?}",
                scope.families,
                gate.families.keys().collect::<Vec<_>>()
            )
        },
    );

    let power = &gate.power;
    p.check(
        power.min_tasks_effective == power.min_tasks_rounded.max(power.min_tasks_floor),
        || {
            format!(
                "min_tasks_effective={} != max(rounded={}, floor={})",
                power.min_tasks_effective, power.min_tasks_rounded, power.min_tasks_floor
            )
        },
    );
    p.check(power.min_tasks_rounded >= power.min_tasks_computed, || {
        format!(
            "min_tasks_rounded={} < computed={}",
            power.min_tasks_rounded, power.min_tasks_computed
        )
    });
    p.check(power.min_tasks_floor >= 1, || {
        format!("min_tasks_floor={}", power.min_tasks_floor)
    });
    p.check(power.sigma_d.is_finite() && power.sigma_d > 0.0, || {
        format!("power.sigma_d={:?} must be finite and > 0", power.sigma_d)
    });
    p.check((0.0..=1.0).contains(&power.pi_d), || {
        format!("power.pi_d={:?} outside [0, 1]", power.pi_d)
    });
    p.check(power.mde_pp.is_finite() && power.mde_pp > 0.0, || {
        format!("power.mde_pp={:?} must be finite and > 0", power.mde_pp)
    });
    p.check(power.alpha > 0.0 && power.alpha < 1.0, || {
        format!("power.alpha={}", power.alpha)
    });
    p.check(power.power > 0.0 && power.power < 1.0, || {
        format!("power.power={}", power.power)
    });

    p.check(!gate.families.is_empty(), || {
        "families is empty".to_string()
    });
    for (key, block) in &gate.families {
        p.check(FAMILIES.contains(&key.as_str()), || {
            format!("unknown family {key:?}")
        });
        check_family_gate(&mut p, key, block, power.alpha);
    }

    if gate.invalid_reasons.is_empty() {
        let (expected, _) = merge(&gate.families);
        p.check(gate.decision == expected, || {
            format!(
                "decision={} but the §15.1.7 merge gives {expected}",
                gate.decision
            )
        });
    } else {
        p.check(gate.decision == Decision::InsufficientEvidence, || {
            format!(
                "invalid_reasons is not empty but decision={} (must be insufficient_evidence)",
                gate.decision
            )
        });
    }
    p.finish()
}

fn check_family_gate(p: &mut Problems, key: &str, block: &FamilyGate, alpha: f64) {
    p.check(
        block.applicable == (block.status != GateStatus::InsufficientEvidence),
        || format!("families.{key}.applicable does not follow status"),
    );
    p.check(
        block.n_eff_source == format!("matrix.json#families.{key}"),
        || format!("families.{key}.n_eff_source={:?}", block.n_eff_source),
    );
    p.check(block.tasks >= 1, || {
        format!("families.{key}.tasks={}", block.tasks)
    });
    p.check(block.seeds >= 1, || {
        format!("families.{key}.seeds={}", block.seeds)
    });
    if key == "generation" {
        p.check(
            block.thresholds_used.review_pp == block.thresholds_used.multi_pp,
            || {
                format!(
                    "families.{key}.thresholds_used differ ({} vs {}); min_gain_pp_nonverifiable \
                     overrides both",
                    block.thresholds_used.review_pp, block.thresholds_used.multi_pp
                )
            },
        );
    }
    match (block.n_eff, block.rho_bar) {
        (None, None) => p.check(block.status == GateStatus::MultiNotJustified, || {
            format!(
                "families.{key}: null n_eff must be multi_not_justified (§15.1.7 G2), not {}",
                block.status
            )
        }),
        (Some(n_eff), Some(rho_bar)) => {
            p.check(
                (1.0..=MAX_PORTFOLIO as f64).contains(&n_eff) && (-1.0..=1.0).contains(&rho_bar),
                || {
                    format!(
                        "families.{key}: n_eff={n_eff} must be in [1, {MAX_PORTFOLIO}] \
                         and rho_bar={rho_bar} in [−1, 1]"
                    )
                },
            );
            p.check(
                (2..=MAX_PORTFOLIO).any(|n| {
                    let expected = n as f64 / (1.0 + (n as f64 - 1.0) * rho_bar);
                    (expected - n_eff).abs() <= GATE_NEFF_TOLERANCE
                }),
                || {
                    format!(
                        "families.{key}.n_eff={n_eff} is not n/(1+(n−1)·ρ̄) for 2 ≤ n ≤ {MAX_PORTFOLIO} (ρ̄={rho_bar})"
                    )
                },
            );
        }
        _ => p.push(format!(
            "families.{key}: n_eff and rho_bar must be null together ({:?}/{:?})",
            block.n_eff, block.rho_bar
        )),
    }
    if let Some(agreement) = block.human_agreement {
        p.check((0.0..=1.0).contains(&agreement), || {
            format!("families.{key}.human_agreement={agreement} outside [0, 1]")
        });
    }

    for (name, delta) in [
        ("delta_review", &block.delta_review),
        ("delta_multi", &block.delta_multi),
        ("delta_sc", &block.delta_sc),
    ] {
        let label = format!("families.{key}.{name}");
        let profile = if name == "delta_multi" {
            "equal-requests"
        } else {
            "equal-generations"
        };
        p.check(delta.budget_profile == profile, || {
            format!(
                "{label}.budget_profile={:?}, expected {profile:?}",
                delta.budget_profile
            )
        });
        for arm in [&delta.treatment, &delta.control] {
            p.check(is_arm(arm), || {
                format!("{label}: {arm:?} is not a Phase 0 arm")
            });
        }
        p.check(delta.treatment != delta.control, || {
            format!("{label}: treatment == control")
        });
        p.check(delta.n_tasks == block.tasks, || {
            format!(
                "{label}.n_tasks={} != families.{key}.tasks={}",
                delta.n_tasks, block.tasks
            )
        });
        p.check((0.0..=1.0).contains(&delta.p), || {
            format!("{label}.p={} outside [0, 1]", delta.p)
        });
        if let Some(mcnemar) = delta.p_mcnemar {
            p.check((0.0..=1.0).contains(&mcnemar), || {
                format!("{label}.p_mcnemar={mcnemar} outside [0, 1]")
            });
        }
        p.check(
            delta.ci95[0] - CI_TOLERANCE <= delta.pp && delta.pp <= delta.ci95[1] + CI_TOLERANCE,
            || {
                format!(
                    "{label}.ci95={:?} does not contain pp={}",
                    delta.ci95, delta.pp
                )
            },
        );
        p.check(delta.ci95[0] <= delta.ci95[1], || {
            format!("{label}.ci95={:?} is reversed", delta.ci95)
        });
        p.check(
            (delta.p - alpha).abs() <= ALPHA_TOLERANCE || delta.significant == (delta.p < alpha),
            || format!("{label}.significant != (p < {alpha})"),
        );
        match (
            block.scores.get(&delta.treatment),
            block.scores.get(&delta.control),
        ) {
            (Some(treatment), Some(control)) => {
                if delta.budget_profile == "equal-generations" {
                    let expected = 100.0 * (treatment - control);
                    p.check((expected - delta.pp).abs() <= PP_TOLERANCE, || {
                        format!(
                            "{label}.pp={} != 100·(scores[{}]−scores[{}])={expected:.4}",
                            delta.pp, delta.treatment, delta.control
                        )
                    });
                } else {
                    // `equal-requests` (`delta_multi`) is measured on step 2's summary while
                    // `block.scores` records step 1's `equal-generations` means (§15.1.3).
                    p.check(
                        delta.pp.is_finite() && (-100.0..=100.0).contains(&delta.pp),
                        || format!("{label}.pp={} outside [-100, 100]", delta.pp),
                    );
                }
            }
            _ => p.push(format!(
                "{label}: scores lack {:?} or {:?}",
                delta.treatment, delta.control
            )),
        }
    }
}

fn is_arm(name: &str) -> bool {
    FOUR_ARMS.iter().any(|arm| arm.to_string() == name)
}

fn check_arm_set<'a>(
    p: &mut Problems,
    what: &str,
    keys: impl Iterator<Item = &'a String>,
    expected: &[Arm],
) {
    let found: BTreeSet<String> = keys.cloned().collect();
    let wanted: BTreeSet<String> = expected.iter().map(ToString::to_string).collect();
    if found != wanted {
        let missing: Vec<&String> = wanted.difference(&found).collect();
        let unexpected: Vec<&String> = found.difference(&wanted).collect();
        p.push(format!(
            "{what}: missing arms {missing:?}, unexpected arms {unexpected:?}"
        ));
    }
}

/// Positions of a pair in `models`, `(i, j)` with `i < j`; `None` if a name is
/// not in the portfolio (test 53 forbids such a pair).
fn indices(models: &[String], a: &str, b: &str) -> Option<(usize, usize)> {
    let i = models.iter().position(|model| model == a)?;
    let j = models.iter().position(|model| model == b)?;
    if i == j {
        return None;
    }
    Some((i.min(j), i.max(j)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ALL_ARMS, BudgetProfile};
    use crate::matrix::{Excluded, Pair, Phi};
    use crate::protocol::{Equalization, Protocol};
    use crate::summary::FamilySummary;
    use std::collections::BTreeMap;

    fn summary() -> Summary {
        let protocol = Protocol::derive(
            BudgetProfile::EqualGenerations,
            &Equalization::default(),
            3,
            3,
        )
        .unwrap();
        let families = FAMILIES
            .iter()
            .map(|family| {
                let scores = ALL_ARMS
                    .iter()
                    .map(|arm| (arm.to_string(), vec![1.0, 0.5, 0.0]))
                    .collect::<BTreeMap<_, _>>();
                (
                    (*family).to_string(),
                    FamilySummary::new(
                        if *family == "code" {
                            crate::dataset::Family::Code
                        } else {
                            crate::dataset::Family::Generation
                        },
                        3,
                        3,
                        scores,
                    )
                    .unwrap(),
                )
            })
            .collect();
        Summary::new(
            "ollama".to_string(),
            Some("sha256:test".to_string()),
            3,
            &protocol,
            families,
        )
    }

    fn matrix_block(family: &str) -> FamilyMatrix {
        let models = vec!["model-a".to_string(), "model-b".to_string()];
        FamilyMatrix {
            label_source: if family == "code" {
                LabelSource::ValidationPassed
            } else {
                LabelSource::BlindJudgeReference
            },
            models,
            tasks_shared: 30,
            n_eff_min_shared_tasks: 20,
            rho_bar: Some(0.5),
            rho_bar_ci95: Some([0.4, 0.6]),
            // 2 / (1 + 1·0.5) = 1.3333
            n_eff: Some(1.3333),
            status: MatrixStatus::Ok,
            undefined_reason: None,
            phi: Phi {
                matrix: vec![vec![Some(1.0), Some(0.5)], vec![Some(0.5), Some(1.0)]],
                pairs: vec![Pair {
                    a: "model-a".to_string(),
                    b: "model-b".to_string(),
                    phi: 0.5,
                    shared_tasks: 30,
                }],
                excluded: Vec::new(),
            },
        }
    }

    fn matrix() -> Matrix {
        Matrix {
            schema_version: SCHEMA_VERSION,
            families: FAMILIES
                .iter()
                .map(|family| ((*family).to_string(), matrix_block(family)))
                .collect(),
        }
    }

    fn pilot() -> Pilot {
        Pilot {
            schema_version: SCHEMA_VERSION,
            family: "code".to_string(),
            tasks: 50,
            seeds: 3,
            arms: ["single-best-of-n".to_string(), "panel-rank".to_string()],
            sigma_d: 0.15,
            pi_d: 0.4,
            min_tasks_suggested: 442,
            mde_pp_at_suggested: 2.0,
        }
    }

    fn problems(err: ArtifactError) -> Vec<String> {
        match err {
            ArtifactError::Schema { problems, .. } => problems,
            other => panic!("expected a schema error, got {other}"),
        }
    }

    /// Every production document passes; test 51/53/54 bind to this module too.
    #[test]
    fn every_document_passes_its_own_check() {
        check_summary(&summary(), &ALL_ARMS).unwrap();
        check_matrix(&matrix()).unwrap();
        check_pilot(&pilot()).unwrap();
    }

    #[test]
    fn summary_rejects_ragged_scores_and_a_broken_protocol() {
        let mut ragged = summary();
        ragged
            .families
            .get_mut("code")
            .unwrap()
            .scores
            .get_mut("panel-rank")
            .unwrap()
            .pop();
        let found = problems(check_summary(&ragged, &ALL_ARMS).unwrap_err());
        assert!(
            found.iter().any(|item| item.contains("scores[panel-rank]")),
            "{found:?}"
        );

        let mut broken = summary();
        broken
            .provenance
            .protocol
            .get_mut("panel-verify-only")
            .unwrap()
            .budget += 1;
        let found = problems(check_summary(&broken, &ALL_ARMS).unwrap_err());
        assert!(
            found
                .iter()
                .any(|item| item.contains("different total budget")),
            "{found:?}"
        );

        // A step-2 run may not be judged by step-1 expectations.
        let mut subset = summary();
        for family in subset.families.values_mut() {
            // Step 2 runs the two ends only (§15.1.9).
            for arm in ["single-self-consistency", "panel-verify-only"] {
                family.scores.remove(arm);
                family.accuracy.remove(arm);
            }
        }
        assert!(check_summary(&subset, &STEP_TWO_ARMS).is_ok());
        assert!(check_summary(&subset, &FOUR_ARMS).is_err());
    }

    #[test]
    fn matrix_rejects_asymmetry_and_a_missing_pair() {
        let mut asymmetric = matrix();
        asymmetric.families.get_mut("code").unwrap().phi.matrix[0][1] = Some(0.4);
        let found = problems(check_matrix(&asymmetric).unwrap_err());
        assert!(
            found.iter().any(|item| item.contains("not symmetric")),
            "{found:?}"
        );

        let mut short = matrix();
        short.families.get_mut("code").unwrap().phi.pairs.clear();
        let found = problems(check_matrix(&short).unwrap_err());
        assert!(
            found.iter().any(|item| item.contains("does not account")),
            "{found:?}"
        );

        // n_eff must be the Kish transform of the ρ̄ next to it.
        let mut inflated = matrix();
        inflated.families.get_mut("code").unwrap().n_eff = Some(2.0);
        let found = problems(check_matrix(&inflated).unwrap_err());
        assert!(
            found.iter().any(|item| item.contains("n/(1+(n−1)·ρ̄)")),
            "{found:?}"
        );
    }

    #[test]
    fn matrix_rejects_an_exclusion_reason_that_contradicts_its_count() {
        let mut block = matrix_block("code");
        block.phi.pairs.clear();
        block.phi.matrix[0][1] = None;
        block.phi.matrix[1][0] = None;
        // 30 shared tasks is far above the 20-task threshold: φ is undefined
        // because the labels are degenerate, not because evidence is missing.
        block.phi.excluded = vec![Excluded {
            a: "model-a".to_string(),
            b: "model-b".to_string(),
            reason: ExclusionReason::InsufficientSharedTasks,
            shared_tasks: 30,
        }];
        let mut broken = matrix();
        broken.families.insert("code".to_string(), block);
        let found = problems(check_matrix(&broken).unwrap_err());
        assert!(
            found
                .iter()
                .any(|item| item.contains("phi.excluded") && item.contains("threshold")),
            "{found:?}"
        );
    }

    #[test]
    fn pilot_rejects_a_zero_variance_contrast_and_wrong_arms() {
        let mut flat = pilot();
        flat.sigma_d = 0.0;
        let found = problems(check_pilot(&flat).unwrap_err());
        assert!(
            found.iter().any(|item| item.contains("sigma_d")),
            "{found:?}"
        );

        let mut wrong = pilot();
        wrong.arms[1] = "panel-verify-only".to_string();
        assert!(check_pilot(&wrong).is_err());
    }

    #[test]
    fn gate_allows_step_two_delta_multi_while_checking_equal_generations_pp() {
        let mut gate_config = crate::power::GateConfig::committed();
        gate_config.target_delta_pp = 2.0;
        gate_config.min_gain_pp_review = 2.0;
        gate_config.min_gain_pp_multi = 2.0;
        gate_config.min_gain_pp_nonverifiable = 3.0;
        gate_config.task_families = vec![
            crate::dataset::Family::Code,
            crate::dataset::Family::Generation,
        ];
        gate_config.min_tasks_floor = 1;
        gate_config.min_tasks = Some(10);
        gate_config.seeds = 2;
        let step1_scores = |vals: [f64; 4]| -> BTreeMap<String, Vec<f64>> {
            ALL_ARMS
                .iter()
                .zip(vals)
                .map(|(arm, val)| (arm.to_string(), vec![val; 10]))
                .collect()
        };
        let step2_scores = [Arm::SingleBestOfN, Arm::PanelRank]
            .into_iter()
            .zip([vec![0.5; 10], vec![0.7; 10]])
            .map(|(arm, vals)| (arm.to_string(), vals))
            .collect::<BTreeMap<_, _>>();
        let step1 = Summary::new(
            "ollama".to_string(),
            Some("sha256:test".to_string()),
            2,
            &Protocol::derive(
                BudgetProfile::EqualGenerations,
                &Equalization::default(),
                3,
                3,
            )
            .unwrap(),
            [
                (
                    "code".to_string(),
                    FamilySummary::new(
                        crate::dataset::Family::Code,
                        2,
                        10,
                        step1_scores([0.5, 0.5, 0.4, 0.6]),
                    )
                    .unwrap(),
                ),
                (
                    "generation".to_string(),
                    FamilySummary::new(
                        crate::dataset::Family::Generation,
                        2,
                        10,
                        step1_scores([0.5, 0.5, 0.4, 0.6]),
                    )
                    .unwrap(),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let step2 = Summary::new(
            "ollama".to_string(),
            Some("sha256:test".to_string()),
            2,
            &Protocol::derive(BudgetProfile::EqualRequests, &Equalization::default(), 3, 3)
                .unwrap(),
            [
                (
                    "code".to_string(),
                    FamilySummary::new(crate::dataset::Family::Code, 2, 10, step2_scores.clone())
                        .unwrap(),
                ),
                (
                    "generation".to_string(),
                    FamilySummary::new(crate::dataset::Family::Generation, 2, 10, step2_scores)
                        .unwrap(),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let mut gate = crate::gate::Gate::build(crate::gate::Inputs {
            config: &gate_config,
            gate_config_hash: "sha256:test",
            summary: &step1,
            eq_summary: &step2,
            matrix: &matrix(),
            pilot: &pilot(),
            results_ref: "results/phase0/summary.json".to_string(),
            eq_results_ref: "results/phase0-eq/summary.json".to_string(),
            generated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();
        // `delta_multi.pp` is 20.0 (step 2) while step 1 D-A is 10.0; check_gate accepts it.
        check_gate(&gate).unwrap();
        // Mismatched `delta_review.pp` (equal-generations) still fails check_gate.
        gate.families.get_mut("code").unwrap().delta_review.pp += 5.0;
        assert!(check_gate(&gate).is_err());
    }
}
