//! The mutation manifest must keep covering every committed code task.
//! `scripts/check-phase0-mutants.py` executes the mutants and runs this test
//! first, so the coverage rule lives here only: a code task added, renamed or
//! removed has to bring its two mutants with it, or the check that its own
//! `#[test]` can be broken would quietly stop running.

use std::collections::BTreeSet;

use converge_bench_phase0::dataset::{self, Family};

const DATASET: &str = include_str!("../../../datasets/phase0.jsonl");
const MUTANTS: &str = include_str!("mutants.json");

#[test]
fn every_code_task_has_a_boundary_and_an_edge_case_mutant() {
    let selection = dataset::validate(DATASET, &[Family::Code, Family::Generation], None)
        .expect("datasets/phase0.jsonl must pass the §15.1.12 loader");
    let code_ids: BTreeSet<&str> = selection
        .tasks
        .iter()
        .filter(|task| task.family == Family::Code)
        .map(|task| task.task_id.as_str())
        .collect();

    let manifest: serde_json::Value =
        serde_json::from_str(MUTANTS).expect("bench/phase0/tests/mutants.json must be valid JSON");
    let manifest = manifest
        .as_object()
        .expect("mutants.json maps task ids to their mutants");
    assert_eq!(
        manifest.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        code_ids,
        "every code task needs exactly its mutants"
    );

    for (task_id, mutants) in manifest {
        let mut tags: Vec<&str> = mutants
            .as_object()
            .unwrap_or_else(|| panic!("{task_id}: expected an object with `off` and `edge`"))
            .keys()
            .map(String::as_str)
            .collect();
        tags.sort_unstable();
        assert_eq!(
            tags,
            ["edge", "off"],
            "{task_id}: one boundary and one edge-case mutant"
        );
    }
}
