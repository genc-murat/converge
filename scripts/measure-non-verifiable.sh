#!/usr/bin/env bash
# Compare SingleBest vs MajorityVote vs AdaptiveHybrid across 30 non-verifiable
# Analysis (15) + Generation (15) tasks on the 3-family local Ollama portfolio
# (gemma2:9b, llama3.1:8b, mistral:7b), followed by an out-of-family blind judge
# (qwen2.5:14b-instruct) scoring rubric quality and position-debiased pairwise wins.
#
# Resumable: both `converge dataset --compare --resume` and the blind-judge stage
# (`judge.jsonl`) skip already completed items on re-run.
#
# Usage:
#   LIMIT=2  RUNS=1 bash scripts/measure-non-verifiable.sh   # smoke (1 analysis + 1 generation)
#   LIMIT=30 RUNS=1 bash scripts/measure-non-verifiable.sh   # confirmatory 30-task run

set -euo pipefail

cd "$(dirname "$0")/.."

BIN=${BIN:-./target/release/converge}
OUT=${OUT:-./results/non-verifiable-30}
LIMIT=${LIMIT:-30}
RUNS=${RUNS:-1}
SYNTHESIS_MAX_QUALITY_GAP=${SYNTHESIS_MAX_QUALITY_GAP:-}
EARLY_STOP_AGREEMENT=${EARLY_STOP_AGREEMENT:-}
JUDGE_MODEL=${JUDGE_MODEL:-qwen2.5:14b-instruct}
JUDGE_URL=${JUDGE_URL:-http://127.0.0.1:11434/v1/chat/completions}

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

analysis_ids = [
    "gen-0006", "gen-0007", "gen-0014", "gen-0018", "gen-0019",
    "gen-0023", "gen-0024", "gen-0027", "gen-0028", "gen-0033",
    "gen-0034", "gen-0035", "gen-0041", "gen-0042", "gen-0047",
]
generation_ids = [
    "gen-0001", "gen-0002", "gen-0003", "gen-0004", "gen-0008",
    "gen-0009", "gen-0011", "gen-0012", "gen-0013", "gen-0020",
    "gen-0021", "gen-0031", "gen-0038", "gen-0040", "gen-0045",
]

by_id = {}
with open("datasets/phase0.jsonl", "r", encoding="utf-8") as src:
    for line in src:
        if not line.strip():
            continue
        item = json.loads(line)
        by_id[item["task_id"]] = item

interleaved = []
for a_id, g_id in zip(analysis_ids, generation_ids):
    for tid, ttype in [(a_id, "analysis"), (g_id, "generation")]:
        item = by_id[tid]
        interleaved.append({
            "task_id": tid,
            "prompt": item["prompt"],
            "task_type": ttype,
            "expected_output": item.get("expected_output"),
        })

selected = interleaved[:limit]
with open(out_path, "w", encoding="utf-8") as dst:
    for row in selected:
        dst.write(json.dumps(row, ensure_ascii=False) + "\n")

n_ana = sum(1 for r in selected if r["task_type"] == "analysis")
n_gen = sum(1 for r in selected if r["task_type"] == "generation")
print(f"wrote {len(selected)} tasks ({n_ana} analysis, {n_gen} generation) to {out_path}")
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
max_output_tokens = 1024
run_timeout_seconds = 600
request_timeout_seconds = 180
connect_timeout_seconds = 10

[validators]
enabled = []
timeout_seconds = 30
sandbox = "none"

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

if [[ -n $SYNTHESIS_MAX_QUALITY_GAP || -n $EARLY_STOP_AGREEMENT ]]; then
    cat >>"$CONFIG" <<TOML

[consensus]
minimum_quality_score = 7.0
min_score_gap = 0.5
low_confidence_below = 0.45
high_confidence_above = 0.70
TOML
    if [[ -n $SYNTHESIS_MAX_QUALITY_GAP ]]; then
        echo "synthesis_max_quality_gap = $SYNTHESIS_MAX_QUALITY_GAP" >>"$CONFIG"
    fi
    if [[ -n $EARLY_STOP_AGREEMENT ]]; then
        echo "early_stop_agreement = $EARLY_STOP_AGREEMENT" >>"$CONFIG"
    fi
fi

"$BIN" --config "$CONFIG" doctor

"$BIN" --config "$CONFIG" dataset \
    --dataset "$DATASET" \
    --output "$OUT" \
    --limit "$LIMIT" \
    --compare \
    --runs "$RUNS" \
    --resume

python3 - "$OUT" "$DATASET" "$JUDGE_MODEL" "$JUDGE_URL" "$SYNTHESIS_MAX_QUALITY_GAP" "$EARLY_STOP_AGREEMENT" <<'PY'
import json
import os
import random
import re
import sys
import urllib.error
import urllib.request

out_dir, dataset_path, judge_model, judge_url, syn_gap, early_stop = sys.argv[1:7]
arms = ["single_best", "majority_vote", "adaptive_hybrid"]
pairs = [
    ("adaptive_hybrid", "single_best"),
    ("adaptive_hybrid", "majority_vote"),
    ("majority_vote", "single_best"),
]

tasks = [json.loads(l) for l in open(dataset_path, "r", encoding="utf-8") if l.strip()]
task_ids = [t["task_id"] for t in tasks]
task_set = set(task_ids)

arm_records = {arm: {} for arm in arms}
run_indices_set = set()
for arm in arms:
    p = os.path.join(out_dir, f"{arm}-runs.jsonl")
    with open(p, "r", encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            row = json.loads(line)
            if row["task_id"] in task_set:
                ridx = int(row.get("run_idx", 0))
                run_indices_set.add(ridx)
                arm_records[arm][(ridx, row["task_id"])] = row
run_indices = sorted(run_indices_set) or [0]

judge_path = os.path.join(out_dir, "judge.jsonl")
cached = {}
if os.path.exists(judge_path):
    with open(judge_path, "r", encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            row = json.loads(line)
            cached[row["key"]] = row


def extract_json(text):
    text = text.strip()
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        pass
    m = re.search(r"\{.*\}", text, re.S)
    if m:
        return json.loads(m.group(0))
    raise ValueError(f"not JSON: {text[:200]}")


def call_judge(system_prompt, user_prompt):
    payload = json.dumps({
        "model": judge_model,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_prompt},
        ],
        "temperature": 0.0,
        "seed": 42,
        "max_tokens": 256,
        "response_format": {"type": "json_object"},
    }).encode("utf-8")
    last_err = None
    for attempt in range(3):
        req = urllib.request.Request(
            judge_url,
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=180) as resp:
                body = json.loads(resp.read().decode("utf-8"))
            content = body["choices"][0]["message"]["content"]
            return extract_json(content)
        except Exception as err:
            last_err = err
    raise RuntimeError(f"blind judge failed after 3 attempts: {last_err}")


def save_judge(row):
    with open(judge_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")
    cached[row["key"]] = row


RUBRIC_SYS = (
    "You are a strict blind evaluator. Score the candidate answer from 0 to 10 "
    "(decimals allowed) against the prompt and reference answer for correctness, "
    "completeness, instruction/length compliance, and clarity. "
    "Return ONLY valid JSON: {\"score\": <number 0..10>, \"reason\": \"<short sentence>\"}."
)

PAIR_SYS = (
    "You are a strict blind pairwise evaluator. Compare Answer A and Answer B against "
    "the prompt and reference answer for correctness, completeness, constraint compliance, "
    "and clarity. Return ONLY valid JSON: {\"winner\": \"A\"|\"B\"|\"tie\", \"reason\": \"<short sentence>\"}."
)

def rubric_key(ridx, tid, arm):
    return f"rubric:{tid}:{arm}" if ridx == 0 else f"rubric:{ridx}:{tid}:{arm}"


def pair_key(ridx, tid, left, right, order):
    return (
        f"pair:{tid}:{left}:{right}:{order}"
        if ridx == 0
        else f"pair:{ridx}:{tid}:{left}:{right}:{order}"
    )


for ridx in run_indices:
    for idx, task in enumerate(tasks, 1):
        tid = task["task_id"]
        ttype = task["task_type"]
        ref = task.get("expected_output") or "(none)"

        for arm in arms:
            key = rubric_key(ridx, tid, arm)
            if key not in cached:
                ans = arm_records[arm][(ridx, tid)]["answer"]
                prompt = (
                    f"Task ({ttype}):\n{task['prompt']}\n\n"
                    f"Reference answer:\n{ref}\n\n"
                    f"Candidate answer:\n{ans}"
                )
                parsed = call_judge(RUBRIC_SYS, prompt)
                score = float(parsed["score"])
                score = max(0.0, min(10.0, score))
                save_judge({
                    "key": key,
                    "kind": "rubric",
                    "run_idx": ridx,
                    "task_id": tid,
                    "task_type": ttype,
                    "arm": arm,
                    "score": score,
                    "reason": str(parsed.get("reason", ""))[:200],
                })

        for left, right in pairs:
            for order, first_arm, second_arm in [("ab", left, right), ("ba", right, left)]:
                key = pair_key(ridx, tid, left, right, order)
                if key not in cached:
                    ans_a = arm_records[first_arm][(ridx, tid)]["answer"]
                    ans_b = arm_records[second_arm][(ridx, tid)]["answer"]
                    prompt = (
                        f"Task ({ttype}):\n{task['prompt']}\n\n"
                        f"Reference answer:\n{ref}\n\n"
                        f"Answer A:\n{ans_a}\n\n"
                        f"Answer B:\n{ans_b}"
                    )
                    parsed = call_judge(PAIR_SYS, prompt)
                    raw_w = str(parsed.get("winner", "tie")).strip().upper()
                    winner = "A" if raw_w == "A" else ("B" if raw_w == "B" else "tie")
                    save_judge({
                        "key": key,
                        "kind": "pair",
                        "run_idx": ridx,
                        "task_id": tid,
                        "task_type": ttype,
                        "left": left,
                        "right": right,
                        "order": order,
                        "winner": winner,
                        "reason": str(parsed.get("reason", ""))[:200],
                    })
        if idx % 5 == 0 or idx == len(tasks):
            print(f"[judge run_idx={ridx}] evaluated {idx}/{len(tasks)} tasks")


def bootstrap_ci(diffs, seed=42, resamples=2000):
    if not diffs:
        return (0.0, 0.0, 0.0)
    rng = random.Random(seed)
    n = len(diffs)
    means = sorted(
        sum(diffs[rng.randrange(n)] for _ in range(n)) / n
        for _ in range(resamples)
    )
    return (
        sum(diffs) / n,
        means[int(0.025 * resamples)],
        means[int(0.975 * resamples)],
    )


def arm_stats(subset_tasks):
    stats = {}
    tids = [t["task_id"] for t in subset_tasks]
    sample_keys = [(ridx, tid) for ridx in run_indices for tid in tids]
    for arm in arms:
        scores = [cached[rubric_key(ridx, tid, arm)]["score"] for (ridx, tid) in sample_keys]
        recs = [arm_records[arm][(ridx, tid)] for (ridx, tid) in sample_keys]
        toks = [r["input_tokens"] + r["output_tokens"] for r in recs]
        lats = [r["latency_ms"] for r in recs]
        succ = sum(1 for r in recs if not r.get("error") and r["termination"] in ("converged", "max_rounds_reached"))
        stats[arm] = {
            "n": len(sample_keys),
            "success_rate": succ / len(sample_keys) if sample_keys else 0.0,
            "mean_score": sum(scores) / len(scores) if scores else 0.0,
            "mean_tokens": sum(toks) / len(toks) if toks else 0.0,
            "mean_latency_ms": sum(lats) / len(lats) if lats else 0.0,
        }
    return stats


def pair_stats(subset_tasks):
    tids = [t["task_id"] for t in subset_tasks]
    sample_keys = [(ridx, tid) for ridx in run_indices for tid in tids]
    out = []
    for left, right in pairs:
        wins = losses = ties = 0
        diffs = []
        for (ridx, tid) in sample_keys:
            ab = cached[pair_key(ridx, tid, left, right, "ab")]["winner"]
            ba = cached[pair_key(ridx, tid, left, right, "ba")]["winner"]
            if ab == "A" and ba == "B":
                wins += 1
            elif ab == "B" and ba == "A":
                losses += 1
            else:
                ties += 1
            s_l = cached[rubric_key(ridx, tid, left)]["score"]
            s_r = cached[rubric_key(ridx, tid, right)]["score"]
            diffs.append(s_l - s_r)
        mean_d, lo, hi = bootstrap_ci(diffs)
        n = len(sample_keys)
        out.append({
            "left": left,
            "right": right,
            "n": n,
            "wins": wins,
            "ties": ties,
            "losses": losses,
            "net_win_rate_pp": ((wins - losses) / n * 100.0) if n else 0.0,
            "score_delta": mean_d,
            "ci95_lo": lo,
            "ci95_hi": hi,
        })
    return out


subsets = [
    ("Overall", tasks),
    ("Analysis", [t for t in tasks if t["task_type"] == "analysis"]),
    ("Generation", [t for t in tasks if t["task_type"] == "generation"]),
]

summary = {
    "judge_model": judge_model,
    "synthesis_max_quality_gap": float(syn_gap) if syn_gap else None,
    "early_stop_agreement": float(early_stop) if early_stop else None,
    "subsets": {
        name: {
            "arms": arm_stats(sub),
            "pairwise": pair_stats(sub),
        }
        for name, sub in subsets
        if sub
    },
}

with open(os.path.join(out_dir, "blind-judge-summary.json"), "w", encoding="utf-8") as f:
    json.dump(summary, f, indent=2, ensure_ascii=False)

tuning_bits = []
if syn_gap:
    tuning_bits.append(f"synthesis_max_quality_gap={syn_gap}")
if early_stop:
    tuning_bits.append(f"early_stop_agreement={early_stop}")
tuning_suffix = f", {', '.join(tuning_bits)}" if tuning_bits else ""

md = [
    f"# Non-Verifiable Analysis & Generation Blind-Judge Comparison ({judge_model})",
    "",
    f"- Tasks: {len(tasks)} ({len([t for t in tasks if t['task_type']=='analysis'])} analysis, {len([t for t in tasks if t['task_type']=='generation'])} generation)",
    f"- Portfolio: gemma2:9b + llama3.1:8b + mistral:7b (seed=42, max_rounds=2{tuning_suffix})",
    "",
]

for name, data in summary["subsets"].items():
    md.append(f"## {name} (N={next(iter(data['arms'].values()))['n']})")
    md.append("")
    md.append("| Arm | Success | Blind Score (0–10) | Mean Tokens | Mean Latency (ms) |")
    md.append("|---|---|---|---|---|")
    for arm in arms:
        s = data["arms"][arm]
        md.append(
            f"| {arm} | {s['success_rate']*100:.1f}% | {s['mean_score']:.3f} | {s['mean_tokens']:.1f} | {s['mean_latency_ms']:.0f} |"
        )
    md.append("")
    md.append("| Pair (Left vs Right) | Consistent W / T / L | Net Win | Score Δ (95% Bootstrap CI) |")
    md.append("|---|---|---|---|")
    for p in data["pairwise"]:
        md.append(
            f"| {p['left']} vs {p['right']} | {p['wins']} / {p['ties']} / {p['losses']} | {p['net_win_rate_pp']:+.1f} pp | {p['score_delta']:+.3f} [{p['ci95_lo']:+.3f}, {p['ci95_hi']:+.3f}] |"
        )
    md.append("")

md_text = "\n".join(md)
with open(os.path.join(out_dir, "blind-judge-summary.md"), "w", encoding="utf-8") as f:
    f.write(md_text)
print(md_text)
PY
