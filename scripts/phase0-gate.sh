#!/usr/bin/env bash
# Phase 0 gate target (§15.1.9 steps 3–5; task P0-10).
#
# One command for the binding decision: build matrix.json, evaluate the gate and
# write the human report. The gate's own exit code is the result — 0 = keep or
# keep_provisional, 10 = a layer is removed (§15.1.8), 11 = insufficient evidence
# — so CI can enforce it as-is; a `make` recipe would collapse 10 and 11 into 2.
# Run: bash scripts/phase0-gate.sh    (paths and order: RUNBOOK.md)

set -uo pipefail  # no -e: a non-zero gate code is an answer, not a failure

cd "$(dirname "$0")/.." || exit 2

results=${RESULTS:-./results/phase0}
eq_results=${EQ_RESULTS:-./results/phase0-eq}
gate_config=${GATE_CONFIG:-./phase0.gate.toml}
# The pilot whose σ̂_d sized the frozen `min_tasks`: `power` and rule [7] are
# recomputed from it, so any other pilot closes the gate.
pilot=${PILOT:-}
if [[ -z $pilot ]]; then
    echo "error: set PILOT to the pilot that sized min_tasks (RUNBOOK.md step 0c)" >&2
    exit 2
fi

converge=(cargo run -q -p converge-cli -- benchmark)

families=${FAMILIES:-$(python3 -c '
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    data = tomllib.load(f)
fams = data.get("phase0", {}).get("task_families", ["code"])
print(",".join(fams))
' "$gate_config" 2>/dev/null || echo "code")}

# Step 3: n_eff and the φ matrix from the ballots of step 1.
if ! "${converge[@]}" matrix --results "$results" --families "$families" \
    --output "$results/matrix.json"; then
    echo "error: step 3 (matrix) failed; the gate was not evaluated" >&2
    exit 2
fi

# Steps 4 and 5: the decision and its report in one pass.
"${converge[@]}" gate \
    --results "$results" \
    --eq-results "$eq_results" \
    --gate "$gate_config" \
    --pilot "$pilot" \
    --output "$results/gate.json" \
    --report "$results/phase0-report.md"
code=$?

case $code in
    0) echo "Phase 0: keep — katman kalıyor (rapor: $results/phase0-report.md)" ;;
    10) echo "Phase 0: KAPI GEÇMEDİ — §15.1.8 kaldırma kapsamı uygulanmalı" ;;
    11) echo "Phase 0: YETERSİZ KANIT — kapı kapanmadı (N < min_tasks veya proxy eksik)" ;;
    *) echo "Phase 0: beklenmeyen çıkış kodu $code" ;;
esac
exit $code
