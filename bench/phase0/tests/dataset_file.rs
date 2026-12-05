//! The committed `datasets/phase0.jsonl` as a contract: it must satisfy the eight
//! loader rules of §15.1.12 and carry the 50 tasks per family the pilot needs
//! (task `PR-01`, §15.1.9 step 0).

use converge_bench_phase0::dataset::{self, Family};

const DATASET: &str = include_str!("../../../datasets/phase0.jsonl");

/// `phase0.gate.toml` commits `pilot_tasks = 50`.
const PILOT_TASKS: usize = 50;

#[test]
fn the_committed_dataset_supports_the_pilot() {
    let families = [Family::Code, Family::Generation];
    let selection = dataset::validate(DATASET, &families, Some(PILOT_TASKS))
        .expect("datasets/phase0.jsonl must pass the §15.1.12 loader");

    assert_eq!(selection.per_family[&Family::Code], PILOT_TASKS);
    assert_eq!(selection.per_family[&Family::Generation], PILOT_TASKS);
}
