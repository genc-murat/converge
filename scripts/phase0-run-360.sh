#!/usr/bin/env bash
# Resumable live Phase 0 run for P0-10 (360 code tasks × 3 seeds, Ollama + Docker).
#
# Runs Step 1 (equal-generations, 4 arms), Step 2 (equal-requests, A+D), and
# Steps 3–5 (matrix, gate.json, phase0-report.md). Safe to interrupt and re-run:
# `--resume` skips any (task_id, seed, arm) pair already persisted in `runs.jsonl`.
#
# Usage: bash scripts/phase0-run-360.sh

set -uo pipefail

cd "$(dirname "$0")/.." || exit 2

DATASET=${DATASET:-./datasets/phase0-code-360.jsonl}
PORTFOLIO=${PORTFOLIO:-./phase0.portfolio.toml}
GATE_CONFIG=${GATE_CONFIG:-./phase0.gate.toml}
PILOT=${PILOT:-./results/phase0-pilot-v2-eq/pilot-code.json}
RESULTS=${RESULTS:-./results/phase0-code-360}
EQ_RESULTS=${EQ_RESULTS:-./results/phase0-code-360-eq}
BIN=${BIN:-./target/release/converge}

if [[ ! -x $BIN ]]; then
    echo "[$(date -u +"%Y-%m-%dT%H:%M:%SZ")] building release converge binary..."
    cargo build --release -p converge-cli --locked --offline || exit 2
fi

mkdir -p "$RESULTS" "$EQ_RESULTS"

echo "[$(date -u +"%Y-%m-%dT%H:%M:%SZ")] === Step 1/3: equal-generations (360 tasks × 3 seeds × 4 arms) ==="
"$BIN" benchmark run \
    --dataset "$DATASET" \
    --arms single-best-of-n,single-self-consistency,panel-verify-only,panel-rank \
    --seeds 3 \
    --tasks 360 \
    --budget-profile equal-generations \
    --families code \
    --provider openai-compatible \
    --portfolio "$PORTFOLIO" \
    --code-scorer container \
    --gate "$GATE_CONFIG" \
    --output "$RESULTS" \
    --resume || exit $?

echo "[$(date -u +"%Y-%m-%dT%H:%M:%SZ")] === Step 2/3: equal-requests (360 tasks × 3 seeds × 2 arms) ==="
"$BIN" benchmark run \
    --dataset "$DATASET" \
    --arms single-best-of-n,panel-rank \
    --seeds 3 \
    --tasks 360 \
    --budget-profile equal-requests \
    --families code \
    --provider openai-compatible \
    --portfolio "$PORTFOLIO" \
    --code-scorer container \
    --gate "$GATE_CONFIG" \
    --output "$EQ_RESULTS" \
    --resume || exit $?

echo "[$(date -u +"%Y-%m-%dT%H:%M:%SZ")] === Step 3/3: matrix + gate evaluation ==="
RESULTS="$RESULTS" EQ_RESULTS="$EQ_RESULTS" GATE_CONFIG="$GATE_CONFIG" PILOT="$PILOT" \
    bash scripts/phase0-gate.sh
code=$?
echo "[$(date -u +"%Y-%m-%dT%H:%M:%SZ")] === Finished with gate exit code $code ==="
exit $code
