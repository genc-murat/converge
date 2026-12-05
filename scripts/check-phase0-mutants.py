#!/usr/bin/env python3
"""Mutation control for the phase-0 code family (§15.1.12, task PR-01).

Every committed code task carries two deliberate wrong solutions in
`bench/phase0/tests/mutants.json`: a boundary/off-by-one error (`off`) and a
missed edge case (`edge`). Each one must make that task's own `#[test]` fail, so
editing a task's tests later cannot quietly weaken them: a surviving mutant means
the test no longer tells a plausible mistake from a correct answer.

The manifest must cover exactly the code rows of `datasets/phase0.jsonl`. That
rule lives in `bench/phase0/tests/mutant_manifest.rs` and this script runs it
first, so a task added or renamed without its mutants stops the run instead of
silently shrinking it.

Run: python3 scripts/check-phase0-mutants.py     (CI: `mutants` job)
Exit codes: 0 every mutant is killed; 1 one survived or did not compile;
2 the manifest no longer covers the code tasks.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATASET = ROOT / "datasets/phase0.jsonl"
MANIFEST = ROOT / "bench/phase0/tests/mutants.json"
TAGS = ("off", "edge")


def coverage_holds():
    """`mutant_manifest.rs`: the manifest covers exactly the code tasks."""
    done = subprocess.run(
        ["cargo", "test", "--quiet", "-p", "converge-bench-phase0", "--test", "mutant_manifest"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if done.returncode != 0:
        print(done.stdout + done.stderr, file=sys.stderr)
    return done.returncode == 0


def load():
    """The committed code tasks by id, and the mutants keyed the same way."""
    tasks = {}
    for line in DATASET.read_text(encoding="utf-8").splitlines():
        row = json.loads(line)
        if row["family"] == "code":
            tasks[row["task_id"]] = row["code"]
    return tasks, json.loads(MANIFEST.read_text(encoding="utf-8"))


def run_one(work, task_id, tag, code, body):
    """Build one mutant crate and run only the task's own test against it."""
    crate = work / task_id / tag
    for entry in code["files"] + code["tests"]:
        path = crate / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        content = body + "\n" if entry["path"] == code["target"] else entry["content"]
        path.write_text(content, encoding="utf-8")
    try:
        done = subprocess.run(
            ["cargo", "test", "--offline", "--quiet"],
            cwd=crate,
            env={**os.environ, "CARGO_TARGET_DIR": str(crate / "target")},
            capture_output=True,
            text=True,
            timeout=180,
        )
    except subprocess.TimeoutExpired:
        return task_id, tag, "timeout", ""
    output = done.stdout + done.stderr
    if done.returncode == 0:
        return task_id, tag, "survived", output[-800:]
    if "error[" in output or "could not compile" in output:
        return task_id, tag, "did not compile", output[-800:]
    return task_id, tag, "killed", ""


def main():
    if not coverage_holds():
        print(
            "mutants: coverage preflight failed (mutant_manifest.rs): every code task "
            "needs its `off` and `edge` mutants in bench/phase0/tests/mutants.json",
            file=sys.stderr,
        )
        return 2
    tasks, manifest = load()

    jobs = [(task_id, tag) for task_id in sorted(tasks) for tag in TAGS]
    work = Path(tempfile.mkdtemp(prefix="converge-phase0-mutants-"))
    bad = []
    try:
        workers = min(6, os.cpu_count() or 1)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            results = pool.map(
                lambda job: run_one(work, job[0], job[1], tasks[job[0]], manifest[job[0]][job[1]]),
                jobs,
            )
            for task_id, tag, status, output in results:
                if status != "killed":
                    bad.append((task_id, tag, status, output))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    for task_id, tag, status, output in bad:
        print(f"mutants: {task_id} {tag}: {status}", file=sys.stderr)
        print(output, file=sys.stderr)
    print(f"mutants: {len(jobs) - len(bad)}/{len(jobs)} killed across {len(tasks)} code tasks")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
