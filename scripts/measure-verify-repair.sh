#!/usr/bin/env bash
# Measure VerifyOnly verify-and-repair (`max_rounds = 2`) over the 50 curated Rust code
# tasks (`code-0001..code-0050`) from `datasets/phase0-code-360.jsonl` using local Ollama
# and the Docker `code-compile` / `code-test` sandbox.
#
# Usage: bash scripts/measure-verify-repair.sh

set -euo pipefail

cd "$(dirname "$0")/.."

BIN=${BIN:-./target/release/converge}
OUT=${OUT:-./results/verify-repair-50}
LIMIT=${LIMIT:-50}

if [[ ! -x $BIN ]]; then
    echo "building release converge binary..."
    cargo build --release -p converge-cli --locked --offline
fi

mkdir -p "$OUT"

DATASET="$OUT/dataset.jsonl"
CONFIG="$OUT/converge.toml"
DB="$OUT/converge.db"

python3 - "$LIMIT" "$DATASET" <<'PY'
import json
import sys

limit = int(sys.argv[1])
out_path = sys.argv[2]
rows = []
with open("datasets/phase0-code-360.jsonl", "r", encoding="utf-8") as src:
    for line in src:
        if not line.strip():
            continue
        item = json.loads(line)
        tests = "\n\n".join(t["content"] for t in item["code"]["tests"]).replace("task::", "candidate::")
        constraints = "; ".join(item.get("constraints", []))
        prompt = item["prompt"]
        if constraints:
            prompt = f"{prompt}\n\nConstraints: {constraints}"
        rows.append({
            "task_id": item["task_id"],
            "prompt": prompt,
            "task_type": "code",
            "expected_output": tests,
        })
        if len(rows) >= limit:
            break

with open(out_path, "w", encoding="utf-8") as dst:
    for row in rows:
        dst.write(json.dumps(row, ensure_ascii=False) + "\n")
print(f"wrote {len(rows)} tasks to {out_path}")
PY

cat >"$CONFIG" <<TOML
[general]
default_strategy = "adaptive"
default_consensus = "hybrid"
database = "$DB"
seed = 42
temperature = 0.2

[budget]
max_rounds = 2
max_models = 3
max_parallel_requests = 1
max_requests = 59
max_total_tokens = 200000
max_output_tokens = 2048
run_timeout_seconds = 600
request_timeout_seconds = 180
connect_timeout_seconds = 10

[validators]
enabled = ["code-compile", "code-test"]
timeout_seconds = 60
sandbox = "container"

[[models]]
id = "gemma2-9b"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:11434/v1"
model = "gemma2:9b"
family = "gemma"
context_window = 8192
enabled = true
max_concurrency = 1

[[models]]
id = "llama3-1-8b"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:11434/v1"
model = "llama3.1:8b"
family = "llama"
context_window = 32768
enabled = true
max_concurrency = 1

[[models]]
id = "mistral-7b"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:11434/v1"
model = "mistral:7b"
family = "mistral"
context_window = 32768
enabled = true
max_concurrency = 1
TOML

"$BIN" --config "$CONFIG" doctor

"$BIN" --config "$CONFIG" dataset \
    --dataset "$DATASET" \
    --output "$OUT" \
    --limit "$LIMIT" \
    --consensus verify_only \
    --resume

python3 - "$OUT/runs.jsonl" "$OUT/summary.md" <<'PY'
import json
import sys

runs_path, summary_path = sys.argv[1], sys.argv[2]
records = []
with open(runs_path, "r", encoding="utf-8") as f:
    for line in f:
        if line.strip():
            records.append(json.loads(line))

total = len(records)
errors = [r for r in records if r.get("error")]
passed = [
    r for r in records
    if not r.get("error")
    and r.get("termination") == "converged"
    and "validation_failed" not in r.get("flags", [])
]
round1_pass = [r for r in passed if r.get("rounds", 0) == 1]
repaired_pass = [r for r in passed if r.get("rounds", 0) > 1]
failed = [
    r for r in records
    if not r.get("error")
    and (
        r.get("termination") != "converged"
        or "validation_failed" in r.get("flags", [])
    )
]
attempted_repair = len(repaired_pass) + len(failed)

mean_latency = (sum(r.get("latency_ms", 0) for r in records) / total) if total else 0.0
mean_tokens = (
    sum(r.get("input_tokens", 0) + r.get("output_tokens", 0) for r in records) / total
) if total else 0.0

lines = [
    "# VerifyOnly Verify-and-Repair Live Measurement",
    "",
    f"- Total tasks: {total}",
    f"- Round-1 pass (no repair needed): {len(round1_pass)} / {total} ({100.0 * len(round1_pass) / total:.1f}%)" if total else "- Round-1 pass: 0",
    f"- Round-2 repaired pass: {len(repaired_pass)} / {attempted_repair} failed-round-1 tasks ({100.0 * len(repaired_pass) / attempted_repair:.1f}% recovery)" if attempted_repair else "- Round-2 repaired pass: 0 (no round-1 failures)",
    f"- Overall pass after verify-and-repair: {len(passed)} / {total} ({100.0 * len(passed) / total:.1f}%)" if total else "- Overall pass: 0",
    f"- Failed after max_rounds=2: {len(failed)}",
    f"- Errors / timeouts: {len(errors)}",
    f"- Mean latency per task: {mean_latency:.0f} ms",
    f"- Mean tokens per task (input+output): {mean_tokens:.1f}",
]
text = "\n".join(lines) + "\n"
with open(summary_path, "w", encoding="utf-8") as out:
    out.write(text)
print(text)
PY
