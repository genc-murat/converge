#!/usr/bin/env python3
# FROZEN NUMERICAL ORACLE — DESIGN §15.1.9, task PR-04.
#
# Moved from the repository root to bench/phase0/oracle/ and frozen at the
# v1.3.24 numeric contract: no new features, no numeric changes, and it produces
# no product gate decision. Its single remaining use is the P0-09 equivalence
# test that compares this script's output against the Rust harness in
# bench/phase0/. If the two disagree, DESIGN §15.1.4/§15.1.5 is the referee —
# never this file and never the Rust output.
#
# The only change made during the move is the DESIGN.md lookup below, which now
# resolves to the repository root instead of the script's own directory.
"""
Converge §15.1.10 — `gate.json` üreten tek dosyalık taslak uygulama.

Amaç: DESIGN.md §15.1.5–§15.1.11'deki Phase 0 karar kapısının *uygulanabilir*
olduğunu göstermek. Üretim kodu değildir: sentetik veri üretir, ama istatistiği
gerçekten hesaplar (eşleştirilmiş t-testi, bootstrap GA, McNemar, φ/ρ̄/n_eff) ve
§15.1.10'daki sözleşmeyi yazar.

Alt komutlar
    pilot   --family {code,generation} --out pilot.json
    matrix  --families code,generation --out matrix.json
    gate    --gate phase0.gate.toml --results DIR --matrix matrix.json
            --pilot pilot.json --output gate.json [--report r.md]
    demo    G1–G5 senaryoları + §15.1.11 geçersizlik senaryolarını koşturur

Çıkış kodları (§15.1.7 birleştirme): 0 keep/keep_provisional, 10 remove_*,
11 insufficient_evidence, 2 config hatası (§10 kural 9 / §15.1.6).
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import math
import random
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

# The oracle sits at bench/phase0/oracle/, so the repository root is three
# levels up; DESIGN.md is read from there (see the freeze note in the header).
REPO_ROOT = Path(__file__).resolve().parents[3]
DESIGN_DOC = REPO_ROOT / "DESIGN.md"

try:                                    # bootstrap hızı için; yoksa saf Python
    import numpy as _np
except Exception:                       # pragma: no cover
    _np = None

ARMS = ["single-best-of-n", "single-self-consistency", "panel-verify-only", "panel-rank"]
A, B, C, D = ARMS
FAMILIES = ["code", "generation"]
FRONTIER = {"gpt-5", "gpt-4.1", "claude-opus-4", "o3", "gemini-2.5-pro"}
LABEL_SOURCE = {"code": "validation_passed", "generation": "blind_judge_reference"}
BOOTSTRAP_N = 10_000


# --------------------------------------------------------------------------
# TOML (küçük alt küme: [section], key = int|float|bool|"str"|["a","b"])
# --------------------------------------------------------------------------
def _scalar(tok: str):
    tok = tok.strip()
    if tok in ("true", "false"):
        return tok == "true"
    if tok.startswith('"') and tok.endswith('"'):
        return tok[1:-1]
    if tok.startswith("[") and tok.endswith("]"):
        return [_scalar(x) for x in tok[1:-1].split(",") if x.strip()]
    for cast in (int, float):
        try:
            return cast(tok)
        except ValueError:
            pass
    return tok


def parse_toml(text: str) -> dict:
    out: dict = {}
    cur = out
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            cur = out
            for part in line[1:-1].split("."):
                cur = cur.setdefault(part, {})
            continue
        key, _, val = line.partition("=")
        cur[key.strip()] = _scalar(val)
    return out


# --------------------------------------------------------------------------
# İstatistik (harici bağımlılık yok)
# --------------------------------------------------------------------------
def mean(xs):
    return sum(xs) / len(xs)


def sd(xs) -> float:
    n = len(xs)
    if n < 2:
        return 0.0
    m = mean(xs)
    return math.sqrt(sum((x - m) ** 2 for x in xs) / (n - 1))


def norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def norm_ppf(p: float) -> float:
    lo, hi = -40.0, 40.0
    for _ in range(200):
        mid = (lo + hi) / 2
        if norm_cdf(mid) < p:
            lo = mid
        else:
            hi = mid
    return (lo + hi) / 2


def _betacf(a: float, b: float, x: float) -> float:
    MAXIT, EPS, FPMIN = 300, 3e-14, 1e-300
    qab, qap, qam = a + b, a + 1.0, a - 1.0
    c, d = 1.0, 1.0 - qab * x / qap
    d = 1.0 / (d if abs(d) > FPMIN else FPMIN)
    h = d
    for m in range(1, MAXIT + 1):
        m2 = 2 * m
        for aa in (m * (b - m) * x / ((qam + m2) * (a + m2)),
                   -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))):
            d = 1.0 + aa * d
            d = 1.0 / (d if abs(d) > FPMIN else FPMIN)
            c = 1.0 + aa / c
            c = c if abs(c) > FPMIN else FPMIN
            h *= d * c
        if abs(d * c - 1.0) < EPS:
            break
    return h


def betainc(a: float, b: float, x: float) -> float:
    if x <= 0.0:
        return 0.0
    if x >= 1.0:
        return 1.0
    lbeta = math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
    if x < (a + 1.0) / (a + b + 2.0):
        return math.exp(lbeta + a * math.log(x) + b * math.log1p(-x)) * _betacf(a, b, x) / a
    return 1.0 - math.exp(lbeta + b * math.log1p(-x) + a * math.log(x)) * _betacf(b, a, 1.0 - x) / b


def t_test_paired(diffs) -> tuple[float, float]:
    """Eşleştirilmiş t-testi, iki yönlü. (t, p) — §15.1.4 birincil uç nokta."""
    n = len(diffs)
    if n < 2:
        return 0.0, 1.0
    m, s = mean(diffs), sd(diffs)
    if s == 0.0:
        return (0.0, 1.0) if m == 0 else (math.inf, 0.0)
    t = m / (s / math.sqrt(n))
    return t, betainc((n - 1) / 2.0, 0.5, (n - 1) / ((n - 1) + t * t))


def mcnemar_exact_p(b: int, c: int) -> float | None:
    """İkil uç nokta; yalnızca rapor (§15.1.4). Uyumsuz çift yoksa None."""
    n = b + c
    if n == 0:
        return None
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(k + 1)) / (2 ** n)
    return min(1.0, 2.0 * tail)


def bootstrap_ci(diffs, seed: int, level: float = 0.95):
    """Görev düzeyi bootstrap GA (yüzdelik yöntem), puan cinsinden."""
    n = len(diffs)
    if n < 2:
        return [None, None]
    if _np is not None:
        arr = _np.asarray(diffs, dtype=float)
        idx = _np.random.default_rng(seed).integers(0, n, size=(BOOTSTRAP_N, n))
        means = arr[idx].mean(axis=1)
        lo, hi = _np.quantile(means, [(1 - level) / 2, 1 - (1 - level) / 2])
        return [float(lo), float(hi)]
    rng = random.Random(seed)
    means = sorted(sum(diffs[rng.randrange(n)] for _ in range(n)) / n
                   for _ in range(BOOTSTRAP_N))
    lo = means[int((1 - level) / 2 * len(means))]
    hi = means[int((1 - (1 - level) / 2) * len(means)) - 1]
    return [lo, hi]


def phi_coefficient(x, y) -> float | None:
    """İki ikil vektörün φ katsayısı; marjı sıfır olan çift tanımsız."""
    n11 = sum(1 for a, b in zip(x, y) if a and b)
    n10 = sum(1 for a, b in zip(x, y) if a and not b)
    n01 = sum(1 for a, b in zip(x, y) if not a and b)
    n00 = sum(1 for a, b in zip(x, y) if not a and not b)
    den = (n11 + n10) * (n01 + n00) * (n11 + n01) * (n10 + n00)
    if den == 0:
        return None
    return (n11 * n00 - n10 * n01) / math.sqrt(den)


def n_eff_of(n: int, rho_bar: float) -> float:
    """§4.3.3: n / (1 + (n−1)·ρ̄) — Kish."""
    return n / (1.0 + (n - 1.0) * rho_bar)


def power_plan(sigma_d: float, target_delta_pp: float, power: float, alpha: float, floor: int) -> dict:
    """§15.1.5: min_tasks = ceil(z²·σ̂_d²/Δ²); z² = (z_{1−α/2}+z_power)²."""
    delta = target_delta_pp / 100.0
    z = norm_ppf(1 - alpha / 2) + norm_ppf(power)
    computed = math.ceil(z * z * sigma_d ** 2 / delta ** 2)
    rounded = int(math.ceil(computed / 10.0) * 10)
    effective = max(rounded, floor)
    mde = (z * sigma_d / math.sqrt(effective)) * 100.0
    return {
        "min_tasks_computed": computed,
        "min_tasks_rounded": rounded,
        "min_tasks_floor": floor,
        "min_tasks_effective": effective,
        "mde_pp": mde,
    }


# --------------------------------------------------------------------------
# Sentetik veri (yalnızca demo/gösterim için)
# --------------------------------------------------------------------------
def _stable_seed(*parts) -> int:
    """PYTHONHASHSEED'den bağımsız deterministik tohum (bkz. §15.1.10 kural 5)."""
    key = "|".join(str(p) for p in parts).encode()
    return int(hashlib.sha256(key).hexdigest()[:8], 16)


def gen_family(family: str, n_tasks: int, effects_pp: dict, human_agreement, seed: int,
               seeds: int = 3, rho_target: float = 0.65,
               models=None, shared_tasks=None) -> dict:
    """
    Kol başına görev düzeyi kademeli skor üretir; `effects_pp` doğrudan KONTRASTLARDIR:
      Δ_review = D − C, Δ_multi = D − A, Δ_sc = B − A  (§15.1.10 delta nesnesi)
    Her kol ortak `base`e kendi gürültüsünü ekler; gürültü sd = 0.15/√2 →
    eşleştirilmiş fark SD'si ≈ 0.15 = σ̂_d (güç hesabıyla uyumlu).
    """
    rng = random.Random(seed)
    review = effects_pp.get("review", 0.0) / 100.0
    multi = effects_pp.get("multi", 0.0) / 100.0
    sc = effects_pp.get("sc", 0.0) / 100.0
    noise = 0.15 / math.sqrt(2)

    rows = {arm: [] for arm in ARMS}
    for _ in range(n_tasks):
        base = 0.5 + 0.10 * rng.gauss(0, 1)
        # seviyeler kontrastlardan türetilir: D−C = review, D−A = multi, B−A = sc
        s_a = base + rng.gauss(0, noise)
        s_b = base + sc + rng.gauss(0, noise)
        s_c = base + (multi - review) + rng.gauss(0, noise)
        s_d = base + multi + rng.gauss(0, noise)
        for arm, s in ((A, s_a), (B, s_b), (C, s_c), (D, s_d)):
            rows[arm].append(min(1.0, max(0.0, s)))

    return {
        "family": family,
        "tasks": n_tasks,
        "seeds": seeds,
        "human_agreement": human_agreement,
        "scores": rows,
        "accuracy": {arm: mean([1.0 if s >= 0.5 else 0.0 for s in v]) for arm, v in rows.items()},
        "labels": _gen_labels(n_tasks, rho_target, seed=seed + 7,
                              models=models, shared_tasks=shared_tasks),
    }


def _gen_labels(n_tasks: int, rho_bar_target: float, seed: int,
                models=None, shared_tasks=None) -> dict:
    """
    §4.3.3 x_i(t) proxy'si: model i, t'de başarılı mı?
    Ortak gizli faktör σ² = ρ̄ hedefiyle üretilir → ölçülen φ ≈ ρ̄.
    `shared_tasks` görev sayısından azsa çiftler `n_eff_min_shared_tasks`'ın
    altında kalır (§15.1.10 `phi.excluded`).
    """
    rng = random.Random(seed)
    models = ["model-a", "model-b", "model-c"] if models is None else models
    n_shared = n_tasks if shared_tasks is None else shared_tasks
    shared_var = rho_bar_target
    indep_var = 1.0 - shared_var
    labels = {m: [] for m in models}
    for _ in range(n_shared):
        shared = rng.gauss(0, math.sqrt(shared_var))
        for m in models:
            y = shared + rng.gauss(0, math.sqrt(indep_var))
            labels[m].append(1 if y > 0 else 0)
    return {"models": models, "labels": labels}


def selftest_label_rule(n_models=(3, 5), tasks: int = 200, seed: int = 20260304) -> list:
    """§15.1.13: referans çubuğu `1 <= n_eff <= n` sağlar, medyan kuralı kırar.

    Bağımsız modeller: her görevde puanlar i.i.d. standart normal; referans da
    bağımsız bir çekiliş (aday kümesinden değil). Aynı puanlardan iki etiket:
      referans: x=1 <=> s_i >= s_ref          (§15.1.13, kabul edilen kural)
      medyan  : x=1 <=> s_i >= median(s)      (v1.3.20'de reddedilen kural)
    Her kural için ikili φ katsayısı ortalaması ve Kish `n_eff` hesaplanır.
    `n_eff <= n  <=>  rho >= 0` olduğu için tek değişmez `n_eff` üzerinde sınanır;
    φ yalnız yazdırılır (ayrı bir işaret kontrolü aynı koşulu tekrarlardı).
    """
    errs = []
    rng = random.Random(seed)
    for n in n_models:
        ref_lab = {i: [] for i in range(n)}
        med_lab = {i: [] for i in range(n)}
        for _ in range(tasks):
            row = [rng.gauss(0.0, 1.0) for _ in range(n)]
            ref = rng.gauss(0.0, 1.0)
            s = sorted(row)
            med = s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2.0
            for i, val in enumerate(row):
                ref_lab[i].append(1 if val >= ref else 0)
                med_lab[i].append(1 if val >= med else 0)
        for rule, lab in (("ref", ref_lab), ("median", med_lab)):
            rho = sum(phi_coefficient(lab[i], lab[j])
                      for i in range(n) for j in range(i + 1, n)) / (n * (n - 1) // 2)
            ne = n_eff_of(n, rho)
            print(f"  {rule:6s} n={n}: phi_ort={rho:+.3f}  n_eff={ne:.2f}")
            if rule == "median" and ne <= n:
                errs.append(f"etiket kurali: medyan kurali n_eff>n uretmedi "
                            f"(n={n}, n_eff={ne:.3f})")
            if rule == "ref" and not (1.0 <= ne <= n):
                errs.append(f"etiket kurali: referans cubugu degismezi kirildi "
                            f"(n={n}, n_eff={ne:.3f})")
    return errs


def _undefined_reason(n: int) -> str:
    """§15.1.10 enum'u: proxy yok (n=0), tek model (n=1), geçerli çift yok (n>=2)."""
    if n == 0:
        return "no_verifier_evidence"
    return "single_model" if n == 1 else "no_valid_pairs"


def build_matrix(families_data: dict, label_sources: dict, min_shared: int = 20) -> dict:
    """§15.1.10 `matrix.json`: aile başına blok, φ matrisi, ρ̄, n_eff."""
    out = {"schema_version": 1, "families": {}}
    for fam, data in families_data.items():
        models = data["labels"]["models"]
        vecs = [data["labels"]["labels"][m] for m in models]
        n = len(models)
        mat = [[None] * n for _ in range(n)]
        pairs, excluded = [], []
        for i in range(n):
            mat[i][i] = 1.0
        shared = len(vecs[0]) if vecs else 0
        for i in range(n):
            for j in range(i + 1, n):
                phi = phi_coefficient(vecs[i], vecs[j])
                if phi is None or shared < min_shared:
                    excluded.append({"a": models[i], "b": models[j],
                                     "reason": "insufficient_shared_tasks" if shared < min_shared
                                               else "degenerate_marginal",
                                     "shared_tasks": shared})
                    continue
                mat[i][j] = mat[j][i] = phi
                pairs.append({"a": models[i], "b": models[j], "phi": phi, "shared_tasks": shared})

        if pairs:
            rho = mean([p["phi"] for p in pairs])
            neff = n_eff_of(n, rho)
            status, reason = "ok", None
        else:
            rho, neff, status = None, None, "undefined"
            reason = _undefined_reason(n)

        out["families"][fam] = {
            "label_source": label_sources[fam],
            "models": models,
            "tasks_shared": shared,
            "n_eff_min_shared_tasks": min_shared,
            "rho_bar": rho,
            "rho_bar_ci95": _rho_ci(vecs, seed=_stable_seed("rho", fam)) if pairs else None,
            "n_eff": neff,
            "status": status,
            "undefined_reason": reason,
            "phi": {"matrix": mat, "pairs": pairs, "excluded": excluded},
        }
    return out


def _rho_ci(vecs, seed: int):
    """ρ̄ için bootstrap GA (çift bazlı φ'lerin ortalaması)."""
    n_models, n_tasks = len(vecs), len(vecs[0]) if vecs else 0
    pairs = [(i, j) for i in range(n_models) for j in range(i + 1, n_models)]
    base = []
    for i, j in pairs:
        phi = phi_coefficient(vecs[i], vecs[j])
        base.append(phi)
    if not base or any(p is None for p in base):
        return None
    rng = random.Random(seed)
    stats = []
    for _ in range(500):
        idx = [rng.randrange(n_tasks) for _ in range(n_tasks)]
        vals = []
        for i, j in pairs:
            v = phi_coefficient([vecs[i][k] for k in idx], [vecs[j][k] for k in idx])
            if v is not None:
                vals.append(v)
        if vals:
            stats.append(mean(vals))
    if not stats:
        return None
    stats.sort()
    return [stats[int(0.025 * len(stats))], stats[int(0.975 * len(stats)) - 1]]


def build_pilot(family: str, n_tasks: int, effects_pp: dict, seed: int,
                target_delta_pp: float = 2.0, alpha: float = 0.05, power: float = 0.80) -> dict:
    """§15.1.10 `pilot.json` — min_tasks'ın tek girdisi σ̂_d.

    Kontrast **D−A**'dır: §15.1.10 `arms` alanı pilotun iki ucu `single-best-of-n`
    ve `panel-rank` olarak sabitler, σ̂_d de o çiftin eşleştirilmiş farkından gelir
    (§15.1.5 güç hesabı bu çifti büyütür).
    """
    data = gen_family(family, n_tasks, effects_pp, None, seed)
    diffs = [d - a for d, a in zip(data["scores"][D], data["scores"][A])]
    sigma = sd(diffs)
    # π̂_d: aynı çiftin İKİL uç noktasında uyumsuz oranı (McNemar'ın girdisi).
    # Sürekli skorda her çift uyumsuzdur (π̂_d ≡ 1) — ölçü ikil sonuçtan alınmalı.
    bin_d = [1 if s >= 0.5 else 0 for s in data["scores"][D]]
    bin_a = [1 if s >= 0.5 else 0 for s in data["scores"][A]]
    b = sum(1 for x, y in zip(bin_d, bin_a) if x and not y)
    c_ = sum(1 for x, y in zip(bin_d, bin_a) if y and not x)
    plan = power_plan(sigma, target_delta_pp, power, alpha, floor=150)
    return {
        "schema_version": 1,
        "family": family,
        "tasks": n_tasks,
        "seeds": 3,
        "sigma_d": sigma,
        "pi_d": (b + c_) / len(diffs),
        "arms": [A, D],
        "min_tasks_suggested": plan["min_tasks_computed"],
        "mde_pp_at_suggested": plan["mde_pp"],
    }


# --------------------------------------------------------------------------
# Karar kapısı (§15.1.7)
# --------------------------------------------------------------------------
def resolve_thresholds(gate: dict, family: str) -> dict:
    """§15.1.7 eşik çözümü: generation'da nonverifiable ikisini de ezer."""
    p = gate["phase0"]
    if family == "generation":
        v = float(p["min_gain_pp_nonverifiable"])
        return {"review_pp": v, "multi_pp": v}
    return {"review_pp": float(p["min_gain_pp_review"]),
            "multi_pp": float(p["min_gain_pp_multi"])}


def evaluate_family(family: str, res: dict, matrix_fam: dict,
                    gate: dict, min_tasks: int, seed: int) -> dict:
    """G1–G5 tek aile için. Dönen: status + decision_trace + delta nesneleri."""
    p = gate["phase0"]
    alpha = float(p["significance"])
    min_eff = float(p["min_effective_votes"])
    thr = resolve_thresholds(gate, family)
    trace: list[str] = []
    notes: list[str] = []

    def delta(treatment, control, budget_profile, ref):
        diffs = [t - c for t, c in zip(res["scores"][treatment], res["scores"][control])]
        pp = 100.0 * mean(diffs)
        _, pval = t_test_paired(diffs)
        # §15.1.4: `p_mcnemar` İKİL uç noktanın (accuracy) testidir; sürekli farkın
        # işaret testi değildir — sürekli skorda her çift uyumsuzdur (bkz. `build_pilot`).
        bin_t = [1 if s >= 0.5 else 0 for s in res["scores"][treatment]]
        bin_c = [1 if s >= 0.5 else 0 for s in res["scores"][control]]
        b = sum(1 for x, y in zip(bin_t, bin_c) if x and not y)
        c = sum(1 for x, y in zip(bin_t, bin_c) if y and not x)
        return {
            "treatment": treatment,
            "control": control,
            "budget_profile": budget_profile,
            "results_ref": ref,
            "pp": pp,
            "ci95": [100.0 * x for x in bootstrap_ci(diffs, seed)],
            "p": pval,
            "p_mcnemar": mcnemar_exact_p(b, c),
            "n_tasks": len(diffs),
            "significant": pval < alpha,
        }

    d_review = delta(D, C, "equal-generations", "results/phase0/summary.json")
    d_multi = delta(D, A, "equal-requests", "results/phase0-eq/summary.json")
    d_sc = delta(B, A, "equal-generations", "results/phase0/summary.json")

    # --- G1: yetersiz veri
    tasks = res["tasks"]
    insuff = None
    if tasks < min_tasks:
        insuff = f"tasks={tasks} < min_tasks={min_tasks}"
    elif res["seeds"] < int(p["seeds"]):
        insuff = f"seeds={res['seeds']} < seeds={p['seeds']}"
    elif family == "generation" and (res.get("human_agreement") is None
                                     or res["human_agreement"] < 0.70):
        insuff = f"human_agreement={res.get('human_agreement')} < 0.70"
    if insuff:
        trace.append(f"G1({family}): {insuff} -> insufficient_evidence")
        return {"status": "insufficient_evidence", "trace": trace,
                "notes": notes, "thresholds_used": thr,
                "delta_review": d_review, "delta_multi": d_multi, "delta_sc": d_sc}
    trace.append(f"G1({family}): tasks={tasks} >= min_tasks={min_tasks}, seeds={res['seeds']}")

    # --- G2: bağımsızlık önkoşulu
    neff = matrix_fam.get("n_eff")
    if matrix_fam.get("status") != "ok" or neff is None:
        trace.append(f"G2({family}): n_eff=None ({matrix_fam.get('undefined_reason')}) "
                     f"-> fail_independence -> multi_not_justified")
        return {"status": "multi_not_justified", "trace": trace,
                "notes": notes + [f"{family}: n_eff tanimsiz; bagimsizlik kaniti yok"],
                "thresholds_used": thr,
                "delta_review": d_review, "delta_multi": d_multi, "delta_sc": d_sc}
    if neff < min_eff:
        trace.append(f"G2({family}): n_eff={neff:.4f} < {min_eff} -> fail_independence "
                     f"-> multi_not_justified")
        return {"status": "multi_not_justified", "trace": trace,
                "notes": notes + [f"{family}: n_eff={neff:.4f} < {min_eff}; panel dejenere"],
                "thresholds_used": thr,
                "delta_review": d_review, "delta_multi": d_multi, "delta_sc": d_sc}
    if neff < 2.0:
        notes.append(f"{family}: dusuk etkin bagimsizlik (n_eff={neff:.4f})")
        trace.append(f"G2({family}): n_eff={neff:.4f} >= {min_eff} (yumusak bant 1.5-2.0)")
    else:
        trace.append(f"G2({family}): n_eff={neff:.4f} >= 2.0")

    # --- G3 / G4
    fails = []
    if d_review["pp"] < thr["review_pp"] or d_review["p"] >= alpha:
        fails.append("review")
        trace.append(f"G3({family}): delta_review.pp={d_review['pp']:.1f} "
                     f"{'>=' if d_review['pp'] >= thr['review_pp'] else '<'} {thr['review_pp']}, "
                     f"p_review={d_review['p']:.4f} -> review_not_justified")
    else:
        trace.append(f"G3({family}): delta_review.pp={d_review['pp']:.1f} >= {thr['review_pp']} "
                     f"ve p_review={d_review['p']:.4f} < {alpha} -> gecti")

    if d_multi["pp"] < thr["multi_pp"] or d_multi["p"] >= alpha:
        fails.append("multi")
        trace.append(f"G4({family}): delta_multi.pp={d_multi['pp']:.1f} "
                     f"{'>=' if d_multi['pp'] >= thr['multi_pp'] else '<'} {thr['multi_pp']}, "
                     f"p_multi={d_multi['p']:.4f} -> multi_not_justified")
    else:
        trace.append(f"G4({family}): delta_multi.pp={d_multi['pp']:.1f} >= {thr['multi_pp']} "
                     f"ve p_multi={d_multi['p']:.4f} < {alpha} -> gecti")

    # --- G5 + durum önceliği (multi ≻ review ≻ justified)
    if "multi" in fails:
        status = "multi_not_justified"
    elif "review" in fails:
        status = "review_not_justified"
    else:
        status = "justified"
    trace.append(f"G5({family}): {status}")
    return {"status": status, "trace": trace, "notes": notes,
            "thresholds_used": thr,
            "delta_review": d_review, "delta_multi": d_multi, "delta_sc": d_sc}


def merge_decisions(families: dict) -> tuple[str, list[str]]:
    """§15.1.7 birleştirme: kaldırma güçlü, koruma zayıf iddia."""
    V = {f: d["status"] for f, d in families.items() if d["status"] != "insufficient_evidence"}
    if not V:
        return "insufficient_evidence", []
    justified = [f for f, s in V.items() if s == "justified"]
    if "code" in justified:
        return "keep", []
    if justified:                                    # yalnızca generation
        return "keep_provisional", ["code ailesi dogrulanmadi"]
    if all(s == "multi_not_justified" for s in V.values()):
        return "remove_multi_model", []
    return "remove_review_layer", []


EXIT_CODES = {"keep": 0, "keep_provisional": 0,
              "remove_review_layer": 10, "remove_multi_model": 10,
              "insufficient_evidence": 11}

# §15.1.2/§15.1.3: denetlenen koşullar dört kolda sabit; örnek sayısı kola özgü;
# eşitlenen büyüklük görev başına TOPLAM bütçedir.
CONTROL_KEYS = ("max_tokens", "temperature", "prompt_template_id")
N_SAMPLES = 3
PANEL_MODELS = 3


def invalidity_reasons(gate: dict, gate_hash: str, prov: dict, portfolio: list,
                       min_tasks: int) -> list[str]:
    """
    §15.1.11 geçersizlik koşulları — biri varsa ölçüm geçersizdir, kapı kapanmaz.
    Sıra spec'teki numaralarla aynı. (5) ve "görev < min_tasks" aile düzeyindedir,
    G1(f) içinde `insufficient_evidence` üretir; burada tekrarlanmaz.
    """
    p = gate["phase0"]
    out: list[str] = []

    # 1 — hedef portföy dışı (frontier) model
    for m in portfolio:
        if m["model"].lower() in FRONTIER:
            out.append(f"[1] hedef portfoy disi (frontier) model: {m['model']}")

    # 2 — eşitleme: dört kol aynı max_tokens/sıcaklık/prompt/örnek sayısıyla koşmalı
    proto = prov.get("protocol") or {}
    if set(proto) != set(ARMS):
        out.append("[2] esitleme kanitlanamadi: dort kolun protokolu eksik")
    else:
        if len({tuple(proto[a].get(k) for k in CONTROL_KEYS) for a in ARMS}) > 1:
            out.append("[2] esitleme bozuldu: kollar farkli max_tokens/sicaklik/prompt ile kostu")
        budgets = {a: proto[a].get("budget") for a in ARMS}
        if len(set(budgets.values())) > 1:
            out.append(f"[2] esitleme bozuldu: toplam butce kollar arasinda farkli {budgets}")
        if proto[A].get("samples_per_task") != proto[B].get("samples_per_task"):
            out.append(f"[2] esitleme bozuldu: A ve B farkli n ile kostu "
                       f"(n_A={proto[A].get('samples_per_task')}, n_B={proto[B].get('samples_per_task')})")

    # 3 — eşikler koşudan sonra değişti (gate_config_hash commit'e uymuyor)
    recorded = prov.get("gate_config_hash")
    if recorded and recorded != gate_hash:
        out.append("[3] esikler kosudan sonra degisti: gate_config_hash uyusmuyor")

    # 4 — MockProvider yalnızca adım 6 duman testinde kullanılır
    if (prov.get("provider") or "").lower() == "mock":
        out.append("[4] MockProvider ile kosuldu (yalnizca adim 6 duman testi)")

    # 6 — tek seed: seed'ler arası varyans bilinmiyor, GA güvenilmez
    if int(prov.get("seeds", 0)) < 2:
        out.append(f"[6] tek seed (seeds={prov.get('seeds')}): seed'ler arasi varyans yok, GA guvenilmez")

    # 7 — min_tasks pilot'tan hesaplanıp dondurulmadan ana koşuya başlanamaz
    frozen = p.get("min_tasks")
    if frozen is None:
        out.append("[7] min_tasks dondurulmadan kosuldu (pilot -> hesapla -> dondur)")
    elif int(frozen) != min_tasks:
        out.append(f"[7] donmus min_tasks={frozen} != yeniden hesaplanan {min_tasks}")

    return out


# --------------------------------------------------------------------------
# gate.json (§15.1.10)
# --------------------------------------------------------------------------
def r1(x):
    return None if x is None else round(x, 1)


def r4(x):
    return None if x is None else round(x, 4)


def _serialize_delta(d: dict) -> dict:
    return {
        "treatment": d["treatment"],
        "control": d["control"],
        "budget_profile": d["budget_profile"],
        "results_ref": d["results_ref"],
        "pp": r1(d["pp"]),
        "ci95": [r1(x) for x in d["ci95"]],
        "p": r4(d["p"]),
        "p_mcnemar": r4(d["p_mcnemar"]),
        "n_tasks": d["n_tasks"],
        "significant": d["significant"],
    }


def build_gate_json(gate: dict, gate_hash: str, matrices: dict, run_doc: dict,
                    pilot: dict, generated_at: str) -> dict:
    p = gate["phase0"]
    results = run_doc["families"]
    prov = run_doc.get("provenance") or {}
    sigma_d = float(pilot["sigma_d"])
    delta_pp = float(p["target_delta_pp"])

    # §15.1.6: target_delta_pp min(eşikler) olmak zorunda
    thresholds = [float(p["min_gain_pp_review"]), float(p["min_gain_pp_multi"]),
                  float(p["min_gain_pp_nonverifiable"])]
    if abs(delta_pp - min(thresholds)) > 1e-9:
        print(f"config hatasi: target_delta_pp={delta_pp} != min(esikler)={min(thresholds)}",
              file=sys.stderr)
        raise SystemExit(2)                     # §10/§15.1.6: config hatası = exit 2

    plan = power_plan(sigma_d, delta_pp, float(p["power"]), float(p["significance"]),
                      int(p["min_tasks_floor"]))
    min_tasks = plan["min_tasks_effective"]

    families, trace, notes = {}, [], []
    for fam in FAMILIES:
        ev = evaluate_family(fam, results[fam], matrices["families"][fam],
                             gate, min_tasks, seed=_stable_seed("delta", fam))
        trace.extend(ev["trace"])
        notes.extend(ev["notes"])
        res = results[fam]
        mfam = matrices["families"][fam]
        families[fam] = {
            "applicable": ev["status"] != "insufficient_evidence",   # §15.1.10: kanıt var mı
            "status": ev["status"],
            "tasks": res["tasks"],
            "seeds": res["seeds"],
            "thresholds_used": ev["thresholds_used"],
            "delta_review": _serialize_delta(ev["delta_review"]),
            "delta_multi": _serialize_delta(ev["delta_multi"]),
            "delta_sc": _serialize_delta(ev["delta_sc"]),
            "scores": {k: r4(mean(v)) for k, v in res["scores"].items()},
            "accuracy": {k: r4(v) for k, v in res["accuracy"].items()},
            "n_eff": r4(mfam["n_eff"]),
            "rho_bar": r4(mfam["rho_bar"]),
            "n_eff_source": f"matrix.json#families.{fam}",
            "human_agreement": (None if res.get("human_agreement") is None
                                else r4(res["human_agreement"])),
        }

    decision, merge_notes = merge_decisions(families)
    notes.extend(merge_notes)
    exit_code = EXIT_CODES[decision]

    portfolio = []
    for fam, blk in matrices["families"].items():
        for model in blk["models"]:
            if not any(e["model"] == model for e in portfolio):
                portfolio.append({"model": model, "family": fam})

    invalid = invalidity_reasons(gate, gate_hash, prov, portfolio, min_tasks)
    if invalid:
        decision, exit_code = "insufficient_evidence", 11   # §15.1.11: kapı kapanmaz

    # §15.1.10 `scope.tasks`/`scope.seeds` = GERÇEKLEŞEN sayılar (config hedefi değil)
    tasks_by_family = {f: int(res["tasks"]) for f, res in results.items()}
    actual_tasks = max(tasks_by_family.values(), default=0)
    actual_seeds = int(prov.get("seeds", 0) or 0)
    if len(set(tasks_by_family.values())) > 1:
        notes.append(f"aileler farkli gorev sayisiyla kostu: {tasks_by_family}")

    return {
        "schema_version": 1,
        "decision": decision,
        "exit_code": exit_code,
        "gate_config_hash": gate_hash,
        "generated_at": generated_at,
        "scope": {
            "portfolio": portfolio,
            "families": [f for f in FAMILIES if f in families],
            "budget_profile": "equal-generations",
            "tasks": actual_tasks,
            "seeds": actual_seeds,
            "min_tasks": min_tasks,
            "excluded_models": [],
        },
        "power": {
            "sigma_d": r4(sigma_d),
            "pi_d": r4(float(pilot["pi_d"])),
            "min_tasks_computed": plan["min_tasks_computed"],
            "min_tasks_rounded": plan["min_tasks_rounded"],
            "min_tasks_floor": plan["min_tasks_floor"],
            "min_tasks_effective": plan["min_tasks_effective"],
            "mde_pp": r1(plan["mde_pp"]),
            "alpha": r4(float(p["significance"])),
            "power": r4(float(p["power"])),
        },
        "families": families,
        "decision_trace": trace,
        "notes": notes,
        "invalid_reasons": invalid,
        "artifacts": {"summary": "summary.json", "matrix": "matrix.json", "cost": "cost.json"},
    }


# --------------------------------------------------------------------------
# Dosya G/Ç
# --------------------------------------------------------------------------
def hash_file(path: Path) -> str:
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


def _now_iso() -> str:
    """§15.1.10 kural 5: aynı girdide yalnızca `generated_at` farklı olur."""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def write_json(path: Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(obj, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
                    encoding="utf-8")


def write_report(path: Path, gj: dict) -> None:
    lines = ["# Phase 0 kapı raporu", "",
             f"- karar: **{gj['decision']}** (exit {gj['exit_code']})",
             f"- min_tasks: {gj['power']['min_tasks_effective']} "
             f"(computed {gj['power']['min_tasks_computed']})",
             f"- gate_config_hash: `{gj['gate_config_hash']}`", "",
             "| aile | status | Δ_review | p | Δ_multi | p | n_eff |",
             "|---|---|---|---|---|---|---|"]
    for fam, d in gj["families"].items():
        lines.append(f"| {fam} | {d['status']} | {d['delta_review']['pp']} | "
                     f"{d['delta_review']['p']} | {d['delta_multi']['pp']} | "
                     f"{d['delta_multi']['p']} | {d['n_eff']} |")
    if gj["invalid_reasons"]:
        lines += ["", "## Geçersizlik (§15.1.11)", ""] + [f"- {r}" for r in gj["invalid_reasons"]]
    if gj["notes"]:
        lines += ["", "## Notlar", ""] + [f"- {n}" for n in gj["notes"]]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


# --------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------
def cmd_pilot(args) -> int:
    pilot = build_pilot(args.family, args.tasks, {"review": 3.4, "multi": 4.4}, seed=args.seed)
    out = Path(args.out)
    write_json(out, pilot)
    errs = _check_pilot(out)                      # §15.1.10 pilot semasi
    for e in errs:
        print(f"pilot.json sema ihlali: {e}")
    if errs:
        return 1
    print(f"pilot.json yazildi: sigma_d={pilot['sigma_d']:.4f} pi_d={pilot['pi_d']:.3f} "
          f"(sema OK)")
    return 0


def cmd_matrix(args) -> int:
    fams = [f.strip() for f in args.families.split(",") if f.strip()]
    data = {f: gen_family(f, args.tasks, {"review": 3.4, "multi": 4.4},
                          0.81 if f == "generation" else None, args.seed) for f in fams}
    m = build_matrix(data, LABEL_SOURCE)
    out = Path(args.out)
    write_json(out, m)
    errs = _check_test53(out, set(fams))          # §14.1 test 53 CLI çıktısında da geçerli
    for e in errs:
        print(f"matrix.json sema ihlali: {e}")
    if errs:
        return 1
    for f, blk in m["families"].items():
        if blk["status"] == "ok":
            print(f"matrix.json[{f}]: rho_bar={blk['rho_bar']:.4f} n_eff={blk['n_eff']:.4f}")
        else:
            print(f"matrix.json[{f}]: status={blk['status']} ({blk['undefined_reason']})")
    print(f"OK: {out} §14.1 test 53 semasina uyuyor")
    return 0


def cmd_gate(args) -> int:
    gate_path = Path(args.gate)
    gate = parse_toml(gate_path.read_text(encoding="utf-8"))
    matrix_path, pilot_path = Path(args.matrix), Path(args.pilot)
    summary_path = Path(args.results) / "summary.json"

    # §14.1 test 53/54 + §15.1.10 pilot: bozuk girdi kapıya girmeden durur
    errs = ([("matrix.json", e) for e in _check_test53(matrix_path)]
            + [("summary.json", e) for e in _check_test54(summary_path)]
            + [("pilot.json", e) for e in _check_pilot(pilot_path)])
    for name, e in errs:
        print(f"{name} sema ihlali: {e}")
    if errs:
        return 2

    matrices = json.loads(matrix_path.read_text(encoding="utf-8"))
    pilot = json.loads(pilot_path.read_text(encoding="utf-8"))
    run_doc = json.loads(summary_path.read_text(encoding="utf-8"))
    gj = build_gate_json(gate, hash_file(gate_path), matrices, run_doc, pilot,
                         generated_at=_now_iso())
    out_errs = _gate_contract(gj)                 # §14.1 test 51: yazmadan önce doğrula
    for e in out_errs:
        print(f"gate.json sema ihlali: {e}")
    if out_errs:
        return 2
    write_json(Path(args.output), gj)
    if args.report:
        write_report(Path(args.report), gj)
    print(f"decision={gj['decision']} exit={gj['exit_code']}")
    return gj["exit_code"]


def _provenance(seeds: int = 3, provider: str = "openai-compatible",
                profile: str = "equal-generations") -> dict:
    """
    §15.1.11/2-4-6 koşu kanıtı.
    Denetlenen koşullar dört kolda sabit; `samples_per_task` kola özgü (A/B: n,
    panel: model başına 1); `budget` dört kolda eşit — görev başına toplam
    üretim (panelde m model × 1 = n) veya toplam istek, profile göre.
    """
    shared = {"max_tokens": 4096, "temperature": 0.2, "prompt_template_id": "p1"}
    protocol = {}
    for arm in ARMS:
        single = arm in (A, B)
        # equal-generations: n örnek  ==  m model × 1 örnek; eşitliği kontrol doğrular
        protocol[arm] = dict(shared,
                             samples_per_task=N_SAMPLES if single else 1,
                             budget=N_SAMPLES if single else PANEL_MODELS)
    return {"provider": provider, "seeds": seeds, "budget_profile": profile,
            "protocol": protocol}


def _perturb(spec: dict, matrix: dict, prov: dict, gate_text: str, frozen_line: str):
    """Senaryonun tek bozulmasını uygular; (gate_text, prov) döner."""
    kind = spec.get("invalid")
    if kind == "frontier":                       # §15.1.11/1
        # model adı matrisin her yerinde tutarlı olmalı (pairs/excluded uçları dahil)
        blk = matrix["families"]["code"]
        old, blk["models"][0] = blk["models"][0], "gpt-5"
        for pair in blk["phi"]["pairs"] + blk["phi"]["excluded"]:
            for side in ("a", "b"):
                if pair[side] == old:
                    pair[side] = "gpt-5"
    elif kind == "equivalence":                  # §15.1.11/2 (denetlenen koşul)
        prov["protocol"][D]["temperature"] = 0.7
    elif kind == "budget":                       # §15.1.11/2 (eşitlenen bütçe)
        prov["protocol"][D]["budget"] = N_SAMPLES + 1
    elif kind == "n_differs":                    # §15.1.11/2 (A/B aynı n)
        prov["protocol"][B]["samples_per_task"] = N_SAMPLES + 2
    elif kind == "config_edited":                # §15.1.11/3
        gate_text = gate_text.replace("min_tasks_floor  = 150", "min_tasks_floor  = 160")
    elif kind == "mock":                         # §15.1.11/4
        prov["provider"] = "mock"
    elif kind == "single_seed":                  # §15.1.11/6
        prov["seeds"] = 1
    elif kind == "no_freeze":                    # §15.1.11/7 (dondurulmamış)
        gate_text = gate_text.replace(frozen_line, "")
    return gate_text, prov


def _run_scenario(d: Path, spec: dict, n_tasks: int, gate_hash: str, gate_text: str,
                  pilot: dict, frozen_line: str) -> dict:
    """Tek senaryoyu uçtan uca koşar: sonuç + matris + gate.json."""
    run_seeds = spec.get("run_seeds", 3)
    fams, mats = {}, {}
    for fam in FAMILIES:
        data = gen_family(fam, n_tasks, spec["effects"][fam], spec["human_agreement"][fam],
                          seed=_stable_seed(d.name, fam), seeds=run_seeds,
                          rho_target=spec.get("rho", {}).get(fam, 0.65),
                          models=spec.get("models"),
                          shared_tasks=spec.get("label_shared_tasks"))
        fams[fam] = data
        mats[fam] = data

    matrix = build_matrix(mats, LABEL_SOURCE)
    prov = _provenance(seeds=run_seeds)
    gate_text, prov = _perturb(spec, matrix, prov, gate_text, frozen_line)

    d.mkdir(parents=True, exist_ok=True)
    gate_file = d / "phase0.gate.toml"
    gate_file.write_text(gate_text, encoding="utf-8")
    # normalde koşu, kendi kullandığı dosyanın hash'ini kaydeder; yalnız
    # "eşikler koşudan SONRA değişti" senaryosu commit'teki hash'i korur (§15.1.11/3)
    prov["gate_config_hash"] = (gate_hash if spec.get("invalid") == "config_edited"
                                else hash_file(gate_file))
    run_doc = {"schema_version": 1, "provenance": prov,
               "families": {f: {k: v for k, v in d.items() if k != "labels"}
                            for f, d in fams.items()}}
    write_json(d / "results" / "summary.json", run_doc)
    write_json(d / "matrix.json", matrix)

    gj = build_gate_json(parse_toml(gate_text), hash_file(gate_file), matrix, run_doc,
                         pilot, generated_at=_now_iso())
    write_json(d / "gate.json", gj)
    return gj


SCHEMA_VERSION = 1
FAMILY_FIELDS = {"family", "tasks", "seeds", "human_agreement", "scores", "accuracy"}
MATRIX_LABEL_SOURCE = {"code": "validation_passed",
                       "generation": "blind_judge_reference"}


def _check_test54(path: Path) -> list:
    """§14.1 test 54: üretilen `summary.json` §15.1.10 sözleşmesine uyuyor mu.

    Dört kol `provenance.protocol`'de, `budget_profile` dolu, `families.<f>`
    yalnız tanımlı alanlarda ve `scores[<kol>]` uzunluğu `tasks`'a eşit.
    §15.1.11 atıflarını ayrıca `_check_citations` denetler.
    """
    errs = []
    js = json.loads(path.read_text(encoding="utf-8"))
    prov = js.get("provenance") or {}
    proto = prov.get("protocol") or {}

    if js.get("schema_version") != SCHEMA_VERSION:
        errs.append(f"schema_version={js.get('schema_version')!r} != {SCHEMA_VERSION}")
    if set(proto) != set(ARMS):
        errs.append(f"protocol dort kolu kapsamiyor: eksik/fazla {sorted(set(ARMS) ^ set(proto))}")
    if not prov.get("budget_profile"):
        errs.append("budget_profile bos: protocol.<kol>.budget neyi sayiyor belirsiz")

    for fam, data in (js.get("families") or {}).items():
        if set(data) != FAMILY_FIELDS:
            errs.append(f"families.{fam}: tanimsiz/fazla alan {sorted(set(data) ^ FAMILY_FIELDS)}")
        n = data.get("tasks")
        if not isinstance(n, int) or n <= 0:
            errs.append(f"families.{fam}.tasks gecersiz: {n!r}")
            continue
        for arm in ARMS:
            scores = (data.get("scores") or {}).get(arm)
            got = len(scores) if isinstance(scores, list) else "yok"
            if got != n:
                errs.append(f"families.{fam}.scores[{arm}] uzunluk {got} != tasks={n}")
    return errs


PILOT_FIELDS = ("schema_version", "family", "tasks", "seeds", "sigma_d", "pi_d",
                "arms", "min_tasks_suggested", "mde_pp_at_suggested")


def _check_pilot(path: Path) -> list:
    """§15.1.10 `pilot.json`: `min_tasks`'ın tek girdisi (`sigma_d`) denetlenebilir olmalı.

    Pilot **karar üretmez**: karar alanı taşıyamaz.
    """
    js = json.loads(path.read_text(encoding="utf-8"))
    errs = []
    if set(js) != set(PILOT_FIELDS):
        errs.append(f"alanlar tanimsiz/eksik: {sorted(set(js) ^ set(PILOT_FIELDS))}")
    if js.get("schema_version") != 1:
        errs.append(f"schema_version={js.get('schema_version')!r} != 1")
    if js.get("family") not in FAMILIES:
        errs.append(f"family tanimsiz: {js.get('family')!r}")
    for key in ("tasks", "seeds"):
        if not isinstance(js.get(key), int) or js[key] <= 0:
            errs.append(f"{key}={js.get(key)!r} pozitif int degil")
    sigma = js.get("sigma_d")
    if not isinstance(sigma, (int, float)) or not sigma > 0:
        errs.append(f"sigma_d={sigma!r} pozitif sayi degil (min_tasks'in tek girdisi)")
    pi = js.get("pi_d")
    if not isinstance(pi, (int, float)) or not 0.0 <= pi <= 1.0:
        errs.append(f"pi_d={pi!r} [0,1] disinda")
    if js.get("arms") != [A, D]:
        errs.append(f"arms={js.get('arms')!r} != {[A, D]} (pilotun iki ucu)")
    if not isinstance(js.get("min_tasks_suggested"), int) or js["min_tasks_suggested"] < 1:
        errs.append(f"min_tasks_suggested={js.get('min_tasks_suggested')!r} pozitif int degil")
    mde = js.get("mde_pp_at_suggested")
    if not isinstance(mde, (int, float)) or not mde > 0:
        errs.append(f"mde_pp_at_suggested={mde!r} pozitif sayi degil")
    if {"decision", "exit_code"} & set(js):
        errs.append("pilot.json karar alani tasimamali (pilot karar uretmez)")
    return errs


GATE_FIELDS = {"schema_version", "decision", "exit_code", "gate_config_hash", "generated_at",
               "scope", "power", "families", "decision_trace", "notes", "invalid_reasons",
               "artifacts"}
GATE_SCOPE_FIELDS = {"portfolio", "families", "budget_profile", "tasks", "seeds", "min_tasks",
                     "excluded_models"}
GATE_POWER_FIELDS = {"sigma_d", "pi_d", "min_tasks_computed", "min_tasks_rounded",
                     "min_tasks_floor", "min_tasks_effective", "mde_pp", "alpha", "power"}
GATE_FAMILY_FIELDS = {"applicable", "status", "tasks", "seeds", "thresholds_used",
                      "delta_review", "delta_multi", "delta_sc", "scores", "accuracy",
                      "n_eff", "rho_bar", "n_eff_source", "human_agreement"}
GATE_DELTA_FIELDS = {"treatment", "control", "budget_profile", "results_ref", "pp", "ci95",
                     "p", "p_mcnemar", "n_tasks", "significant"}
GATE_STATUSES = {"justified", "review_not_justified", "multi_not_justified",
                 "insufficient_evidence"}
DELTA_PROFILE = {"delta_review": "equal-generations", "delta_multi": "equal-requests",
                 "delta_sc": "equal-generations"}


def _int(x) -> bool:
    return isinstance(x, int) and not isinstance(x, bool)


def _num(x) -> bool:
    return isinstance(x, (int, float)) and not isinstance(x, bool)


def _gate_contract(gj: dict) -> list:
    """§14.1 test 51: `gate.json` §15.1.10 sözleşmesi (alan kümesi + değişmezler).

    Yapısal hata (alan kümesi) tek başına döner: eksik bir blok, ondan türeyen
    kontrollerin hepsini değil yalnızca kendisini raporlar.
    """
    if set(gj) != GATE_FIELDS:
        return [f"tanimsiz/eksik alan {sorted(set(gj) ^ GATE_FIELDS)}"]
    scope, pw, fams = gj["scope"], gj["power"], gj["families"]
    errs = []
    for name, block, want in (("scope", scope, GATE_SCOPE_FIELDS),
                              ("power", pw, GATE_POWER_FIELDS),
                              ("families", fams, set(FAMILIES))):
        if not isinstance(block, dict):
            errs.append(f"{name} nesne degil")
        elif set(block) != want:
            errs.append(f"{name} alanlari {sorted(set(block) ^ want)}")
    if errs:
        return errs
    if gj["schema_version"] != SCHEMA_VERSION:
        errs.append(f"schema_version={gj['schema_version']!r} != {SCHEMA_VERSION}")
    dec, ec = gj["decision"], gj["exit_code"]
    if dec not in EXIT_CODES:
        errs.append(f"decision tanimsiz: {dec!r}")
    elif ec != EXIT_CODES[dec]:
        errs.append(f"exit_code={ec!r} decision={dec!r} icin {EXIT_CODES[dec]} olmali")
    h = gj["gate_config_hash"]
    if not (isinstance(h, str) and h.startswith("sha256:")):
        errs.append(f"gate_config_hash 'sha256:...' degil: {h!r}")

    for k in ("tasks", "seeds", "min_tasks"):
        if not _int(scope[k]) or scope[k] <= 0:
            errs.append(f"scope.{k}={scope[k]!r} pozitif int degil")
    if scope["budget_profile"] not in ("equal-generations", "equal-requests"):
        errs.append(f"scope.budget_profile tanimsiz: {scope['budget_profile']!r}")

    # min_tasks üçlüsü: computed -> rounded -> effective (= max(rounded, floor))
    if not all(_int(pw[k]) for k in ("min_tasks_computed", "min_tasks_rounded",
                                     "min_tasks_floor", "min_tasks_effective")):
        errs.append("power.min_tasks_* int degil")
    else:
        if pw["min_tasks_effective"] != max(pw["min_tasks_rounded"], pw["min_tasks_floor"]):
            errs.append("power.min_tasks_effective != max(min_tasks_rounded, min_tasks_floor)")
        if pw["min_tasks_effective"] != scope["min_tasks"]:
            errs.append(f"scope.min_tasks={scope['min_tasks']} != power.min_tasks_effective="
                        f"{pw['min_tasks_effective']}")
    for k in ("sigma_d", "mde_pp", "alpha", "power"):
        if not _num(pw[k]):
            errs.append(f"power.{k}={pw[k]!r} sayi degil")
    alpha = pw["alpha"] if _num(pw["alpha"]) else None
    for fam, blk in fams.items():
        if set(blk) != GATE_FAMILY_FIELDS:
            errs.append(f"families.{fam} alanlari {sorted(set(blk) ^ GATE_FAMILY_FIELDS)}")
            continue
        if blk["status"] not in GATE_STATUSES:
            errs.append(f"families.{fam}.status tanimsiz: {blk['status']!r}")
        elif blk["applicable"] != (blk["status"] != "insufficient_evidence"):
            errs.append(f"families.{fam}.applicable={blk['applicable']!r} status ile uyusmuyor")
        if blk["n_eff_source"] != f"matrix.json#families.{fam}":
            errs.append(f"families.{fam}.n_eff_source={blk['n_eff_source']!r}")
        thr = blk["thresholds_used"] or {}
        if set(thr) != {"review_pp", "multi_pp"}:
            errs.append(f"families.{fam}.thresholds_used alanlari {sorted(thr)}")
        elif fam == "generation" and thr["review_pp"] != thr["multi_pp"]:
            errs.append("families.generation.thresholds_used: min_gain_pp_nonverifiable "
                        "G3 ve G4'te ayni olmali")

        neff, rho = blk["n_eff"], blk["rho_bar"]
        if (neff is None) != (rho is None):
            errs.append(f"families.{fam}: n_eff/rho_bar birlikte null olmali ({neff!r}/{rho!r})")
        elif neff is None:
            if blk["status"] != "multi_not_justified":         # §15.1.7 G2 asimetri ilkesi
                errs.append(f"families.{fam}: n_eff null iken status=multi_not_justified olmali")
        elif not (_num(neff) and _num(rho)):
            errs.append(f"families.{fam}.n_eff/rho_bar gecersiz ({neff!r}/{rho!r})")
        elif not any(abs(n / (1 + (n - 1) * rho) - neff) <= 2e-3 for n in range(2, 51)):
            errs.append(f"families.{fam}: n_eff={neff!r} rho_bar={rho!r} ile tutarsiz "
                        f"(n/(1+(n-1)*rho_bar), 2 <= n <= 50)")

        for key, want in DELTA_PROFILE.items():
            d = blk[key] or {}
            if set(d) != GATE_DELTA_FIELDS:
                errs.append(f"families.{fam}.{key} alanlari {sorted(set(d) ^ GATE_DELTA_FIELDS)}")
                continue
            end = f"families.{fam}.{key}"
            pp, p, ci = d["pp"], d["p"], d["ci95"]
            if d["treatment"] not in ARMS or d["control"] not in ARMS:
                errs.append(f"{end}: kol adi tanimsiz ({d['treatment']!r}/{d['control']!r})")
            if d["budget_profile"] != want:
                errs.append(f"{end}.budget_profile={d['budget_profile']!r} != {want!r}")
            if not _num(pp) or not _num(p):
                errs.append(f"{end}: pp/p sayi degil")
                continue
            if not isinstance(ci, list) or len(ci) != 2:
                errs.append(f"{end}.ci95 iki elemanli dizi degil")
            elif None not in ci and not ci[0] <= pp <= ci[1]:
                errs.append(f"{end}: ci95={ci} pp={pp} icermiyor")
            if not 0.0 <= p <= 1.0:
                errs.append(f"{end}.p={p!r} [0,1] disinda")
            elif _num(alpha) and abs(p - alpha) > 1e-4 and d["significant"] != (p < alpha):
                errs.append(f"{end}.significant != (p < alpha)")
            if d["n_tasks"] != blk["tasks"]:
                errs.append(f"{end}.n_tasks={d['n_tasks']} != families.{fam}.tasks={blk['tasks']}")
            if round(pp, 1) != pp:
                errs.append(f"{end}.pp 1 ondalik degil: {pp!r}")
            if round(p, 4) != p:
                errs.append(f"{end}.p 4 ondalik degil: {p!r}")
            sc = blk["scores"] if isinstance(blk["scores"], dict) else {}
            st, sc_c = sc.get(d["treatment"]), sc.get(d["control"])
            if _num(st) and _num(sc_c) and abs(100.0 * (st - sc_c) - pp) > 0.1:
                errs.append(f"{end}.pp={pp} != 100*(scores[{d['treatment']}]-"
                            f"scores[{d['control']}])={100.0 * (st - sc_c):.4f}")

    artifacts = gj["artifacts"] if isinstance(gj["artifacts"], dict) else {}
    if set(artifacts) != {"summary", "matrix", "cost"}:
        errs.append(f"artifacts alanlari {sorted(artifacts)}")
    if not isinstance(gj["decision_trace"], list) or not gj["decision_trace"]:
        errs.append("decision_trace bos/dizi degil")

    # §15.1.7 birleştirme: kural tek yerde (`merge_decisions`), burada yalnız türetilmiş karar
    invalid = gj["invalid_reasons"]
    if invalid:
        if dec != "insufficient_evidence" or ec != 11:
            errs.append(f"invalid_reasons dolu iken decision=insufficient_evidence (exit 11) "
                        f"olmali ({dec}/{ec})")
    elif all(b.get("status") in GATE_STATUSES for b in fams.values()):
        expected = merge_decisions(fams)[0]
        if dec != expected:
            errs.append(f"decision={dec!r} != §15.1.7 birlesmesinden gelen {expected!r}")
    return errs


def _check_gate(path: Path) -> list:
    """§14.1 test 51: yazılan `gate.json` §15.1.10 sözleşmesine uyuyor mu."""
    return _gate_contract(json.loads(path.read_text(encoding="utf-8")))


def _check_matrix_block(blk: dict, label: str) -> list:
    """`matrix.json#families.<f>` bloğu: φ matrisi, çift kapsaması, n_eff, status."""
    errs = []
    models = blk.get("models") or []
    n = len(models)
    phi = blk.get("phi") or {}
    mat = phi.get("matrix") or []
    if blk.get("label_source") != label:
        errs.append(f"label_source={blk.get('label_source')!r} != {label!r}")
    if len(mat) != n or any(len(row) != n for row in mat):
        return errs + [f"phi.matrix boyutu {len(mat)}x{[len(r) for r in mat]} != {n}x{n}"]

    for i in range(n):
        if mat[i][i] != 1.0:
            errs.append(f"phi.matrix kosegen[{i}]={mat[i][i]!r} != 1.0")
        for j in range(i + 1, n):
            if mat[i][j] != mat[j][i]:
                errs.append(f"phi.matrix simetrik degil: [{i}][{j}]={mat[i][j]!r} "
                            f"!= [{j}][{i}]={mat[j][i]!r}")

    idx = {m: i for i, m in enumerate(models)}
    pairs, excl = set(), set()
    for p in phi.get("pairs") or []:          # aynı çiftin iki temsili birebir aynı olmalı
        pairs.add(frozenset((p["a"], p["b"])))
        i, j = idx.get(p["a"]), idx.get(p["b"])
        if i is not None and j is not None and mat[i][j] != p["phi"]:
            errs.append(f"phi.matrix[{i}][{j}]={mat[i][j]!r} != phi.pairs phi={p['phi']!r}")
    for p in phi.get("excluded") or []:       # atlanan çift: gerekçeli VE matriste null
        excl.add(frozenset((p["a"], p["b"])))
        ad = f"{p['a']}-{p['b']}"
        if not p.get("reason"):
            errs.append(f"excluded cifti gerekcesiz: {ad}")
        i, j = idx.get(p["a"]), idx.get(p["b"])
        if i is not None and j is not None and mat[i][j] is not None:
            errs.append(f"excluded cifti matriste null degil: {ad}")

    allp = {frozenset((models[i], models[j])) for i in range(n) for j in range(i + 1, n)}
    if pairs & excl:
        errs.append(f"phi.pairs ile phi.excluded ortusuyor: {len(pairs & excl)} cift")
    if pairs | excl != allp:                  # fazla ad da burada yakalanır
        fark = sorted("-".join(sorted(c)) for c in (pairs | excl) ^ allp)
        errs.append(f"phi.pairs ∪ phi.excluded tum ciftleri kapsamiyor: fark {fark}")

    neff, rho, status = blk.get("n_eff"), blk.get("rho_bar"), blk.get("status")
    if status == "undefined":
        if neff is not None or rho is not None:
            errs.append(f"status=undefined ama n_eff/rho_bar null degil ({neff!r}/{rho!r})")
        want = _undefined_reason(n)          # enum + portföy büyüklüğü (§15.1.10)
        if blk.get("undefined_reason") != want:
            errs.append(f"undefined_reason={blk.get('undefined_reason')!r} != {want!r} (n={n})")
    elif status == "ok":
        if blk.get("undefined_reason") is not None:
            errs.append(f"status=ok ama undefined_reason={blk.get('undefined_reason')!r}")
        if neff is None or rho is None:
            errs.append(f"status=ok ama n_eff/rho_bar null ({neff!r}/{rho!r})")
        else:
            want = n / (1 + (n - 1) * rho)
            if abs(neff - want) > 5e-5:               # 4 ondalik yazim da gecerli
                errs.append(f"n_eff={neff!r} != n/(1+(n-1)*rho_bar)={want!r}")
            if not 1.0 <= neff <= n:
                errs.append(f"n_eff={neff!r} sinir disi (1 <= n_eff <= {n})")
    else:
        errs.append(f"status tanimsiz: {status!r}")
    return errs


def _check_test53(path: Path, expect_families=None) -> list:
    """§14.1 test 53: üretilen `matrix.json` §15.1.10 sözleşmesine uyuyor mu.

    `expect_families` verilmezse iki aile de beklenir (kapı girdisi); `matrix`
    alt komutu istenen aile kümesini geçirir.

    İki aile de var, her blokta φ matrisi simetrik/köşegeni `1.0`, `phi.pairs[].phi`
    ile matris hücresi birebir aynı, çiftler
    `pairs ∪ excluded` ile tam kapsanmış, `n_eff` sınırda ve `rho_bar` ile
    tutarlı, `status` ile `n_eff`/`rho_bar`/`undefined_reason` uyumlu.
    """
    js = json.loads(path.read_text(encoding="utf-8"))
    fams = js.get("families") or {}
    errs = []
    beklenen = set(expect_families or MATRIX_LABEL_SOURCE)
    if set(fams) != beklenen:
        errs.append(f"aileler eksik/fazla: {sorted(beklenen ^ set(fams))}")
    for fam in sorted(set(fams) & set(MATRIX_LABEL_SOURCE)):
        errs += [f"{fam}: {e}" for e in _check_matrix_block(fams[fam], MATRIX_LABEL_SOURCE[fam])]
    return errs


def _section(text: str, start: str, end: str) -> str:
    """`start`'tan `end`'e kadar olan bölüm; başlık yoksa tek satırlık hata."""
    i = text.find(start)
    if i < 0:
        raise ValueError(f"DESIGN.md: '{start}' basligi bulunamadi (basliklar degismis olabilir)")
    j = text.find(end, i)
    if j < 0:
        raise ValueError(f"DESIGN.md: '{start}' sonrasi {end!r} bulunamadi (bolum sonu degismis)")
    return text[i:j]


def _check_citations() -> tuple:
    """§14.1 test 54: §15.1.11'in her `summary.json#…` atfı tanımlı alana çıkmalı.

    Dönüş: (durum, hatalar); durum "ok" | "skip" | "error". "skip" (DESIGN.md
    yok) sessizce geçilmez, demo'da ayrı satır olarak raporlanır.
    """
    doc = DESIGN_DOC
    if not doc.exists():
        return "skip", []
    text = doc.read_text(encoding="utf-8")
    try:
        schema = _section(text, "##### `summary.json`", "##### `gate.json`")
        rules = _section(text, "#### 15.1.11", "\n## ")
    except ValueError as exc:
        return "error", [str(exc)]
    defined = set(re.findall(r"^\| \*{0,2}`([\w.]+)`", schema, re.M))
    return "ok", [f"15.1.11 atfi tanimli alana cikmiyor: summary.json#{p}"
                  for p in sorted(set(re.findall(r"summary\.json#([\w.<>]+)", rules)))
                  if p.split(".")[-1] not in defined]


def _selftest(work: Path) -> list:
    """§14.1 test 53/54'ün gerçekten düşebildiğini kalıcı olarak doğrular.

    Temiz bir koşunun kopyası üzerinde tek alan bozulur; ilgili kontrol onu
    reddetmezse ihlal sayılır. Sonunda temiz kopya yeniden yazılıp kabul
    edildiği de görülür (kontrol her şeyi reddetmiyor).
    """
    src = work / next(iter(SCENARIOS))
    run = work / "_oz_test" / "run"
    (run / "results").mkdir(parents=True, exist_ok=True)
    files = {"matrix.json": src / "matrix.json",
             "results/summary.json": src / "results" / "summary.json",
             "pilot.json": work / "pilot.json",
             "gate.json": src / "gate.json"}
    good = {k: json.loads(v.read_text(encoding="utf-8")) for k, v in files.items()}
    matrix, summary, pilot_f, gate_f = ("matrix.json", "results/summary.json", "pilot.json",
                                        "gate.json")
    phi = lambda js: js["families"]["code"]["phi"]

    def matrix_pair_farki(js):                    # simetri korunur, değer ayrışır
        m = phi(js)["matrix"]
        m[0][1] = m[1][0] = m[0][1] * (1 + 1e-12)

    cases = [
        (matrix, "aile eksik", lambda js: js["families"].pop("generation")),
        (matrix, "matris != pairs", matrix_pair_farki),
        (matrix, "kapsama: eksik cift", lambda js: phi(js)["pairs"].pop()),
        (matrix, "undefined ama n_eff dolu", lambda js: js["families"]["code"].update(status="undefined")),
        (matrix, "ok blokta undefined_reason dolu",
         lambda js: js["families"]["code"].update(undefined_reason="single_model")),
        (matrix, "undefined_reason n ile uyusmuyor",
         lambda js: js["families"]["code"].update(status="undefined", n_eff=None, rho_bar=None,
                                                 undefined_reason="single_model")),
        (summary, "protocol'den kol eksik", lambda js: js["provenance"]["protocol"].pop("panel-rank")),
        (summary, "scores uzunlugu != tasks", lambda js: js["families"]["code"]["scores"]["panel-rank"].pop()),
        (summary, "tanimsiz alan (labels)", lambda js: js["families"]["code"].update(labels=[1, 2])),
        (summary, "schema_version=2", lambda js: js.update(schema_version=2)),
        (pilot_f, "sigma_d=0", lambda js: js.update(sigma_d=0.0)),
        (pilot_f, "arms eksik", lambda js: js.update(arms=js["arms"][:1])),
        (pilot_f, "karar alani tasiyor", lambda js: js.update(decision="keep")),
        # §14.1 test 51: gate.json sözleşmesi de bozuk kopyayı reddetmeli
        (gate_f, "alan eksik (scope)", lambda js: js.pop("scope")),
        (gate_f, "exit_code decision'dan turemiyor", lambda js: js.update(exit_code=10)),
        (gate_f, "delta_multi butce profili",
         lambda js: js["families"]["code"]["delta_multi"].update(budget_profile="equal-generations")),
        (gate_f, "ci95 pp icermiyor",
         lambda js: js["families"]["code"]["delta_review"].update(ci95=[-1.0, -0.5])),
        (gate_f, "generation esikleri farkli",
         lambda js: js["families"]["generation"]["thresholds_used"].update(review_pp=2.0)),
        (gate_f, "delta n_tasks != tasks",
         lambda js: js["families"]["code"]["delta_sc"].update(n_tasks=1)),
        (gate_f, "applicable status ile uyusmuyor",
         lambda js: js["families"]["code"].update(applicable=False)),
    ]
    check = {matrix: _check_test53, summary: _check_test54, pilot_f: _check_pilot,
             gate_f: _check_gate}
    errs = []
    for path, ad, mut in cases:
        js = json.loads(json.dumps(good[path]))
        mut(js)
        (run / path).write_text(json.dumps(js), encoding="utf-8")
        if not check[path](run / path):
            errs.append(f"oz-test: '{ad}' reddedilmedi ({path})")
    for path, js in good.items():                 # kontrol her seyi reddetmiyor
        (run / path).write_text(json.dumps(js), encoding="utf-8")
    if _check_test53(run / matrix) or _check_test54(run / summary) or _check_gate(run / gate_f):
        errs.append("oz-test: temiz kopya reddedildi (kontrol fazla siki)")

    # CLI yolu: `matrix` alt komutu bozuk çıktıyı reddediyor mu (yaz → doğrula → çıkış)
    def cli_matrix(bozuk: bool) -> tuple:
        gercek, log = build_matrix, work / "_oz_test" / "cli.log"
        def sarmal(*a, **k):
            m = gercek(*a, **k)
            if bozuk:                             # köşegeni boz → şema ihlali
                for blk in m["families"].values():
                    blk["phi"]["matrix"][0][0] = 0.9
            return m
        globals()["build_matrix"] = sarmal         # yalnizca modul globalini degistirir
        try:
            with log.open("w", encoding="utf-8") as fh, contextlib.redirect_stdout(fh):
                rc = cmd_matrix(argparse.Namespace(families="code", tasks=50, seed=7,
                                                  out=str(work / "_oz_test" / "cli.json")))
        finally:
            globals()["build_matrix"] = gercek
        return rc, log.read_text(encoding="utf-8")

    rc, log = cli_matrix(bozuk=True)
    if rc != 1 or "sema ihlali" not in log:
        errs.append(f"oz-test: CLI 'matrix' bozuk ciktiyi reddetmedi (exit={rc})")
    rc, log = cli_matrix(bozuk=False)
    if rc != 0 or "OK:" not in log:
        errs.append(f"oz-test: CLI 'matrix' temiz ciktiyi kabul etmedi (exit={rc})")

    print(f"\n--- oz-test: sema kontrolleri bozuk girdiyi reddediyor mu "
          f"({len(cases)} dosya + 2 CLI) ---")
    for e in errs:
        print("  FAIL " + e)
    if not errs:
        print(f"  PASS: {len(cases)}/{len(cases)} bozuk kopya reddedildi, CLI 'matrix' bozuk ciktiyi "
              f"reddetti (exit 1), temiz girdiler kabul edildi")

    print("\n--- oz-test: §15.1.13 etiket kurali (referans cubugu vs medyan) ---")
    rule_errs = selftest_label_rule()
    for e in rule_errs:
        print("  FAIL " + e)
    if not rule_errs:
        print("  PASS: bagimsiz modellerde referans cubugu 1 <= n_eff <= n sagladi; "
              "medyan kurali n_eff > n uretip degismezi kirdi")
    errs += rule_errs
    return errs


def cmd_demo(args) -> int:
    work = Path(args.workdir)
    work.mkdir(parents=True, exist_ok=True)

    # adım 0: pilot -> min_tasks hesapla -> DONDUR -> commit et (§15.1.5/15.1.11-7)
    p0 = parse_toml(GATE_TOML)["phase0"]
    pilot = build_pilot("code", int(p0["pilot_tasks"]),
                        SCENARIOS["1_keep"]["effects"]["code"], seed=11,
                        target_delta_pp=float(p0["target_delta_pp"]),
                        alpha=float(p0["significance"]), power=float(p0["power"]))
    write_json(work / "pilot.json", pilot)
    pilot_errs = _check_pilot(work / "pilot.json")   # §15.1.10 pilot semasi
    plan = power_plan(float(pilot["sigma_d"]), float(p0["target_delta_pp"]),
                      float(p0["power"]), float(p0["significance"]), int(p0["min_tasks_floor"]))
    frozen_line = f"min_tasks        = {plan['min_tasks_effective']}\n"
    gate_text = GATE_TOML + frozen_line
    (work / "phase0.gate.toml").write_text(gate_text, encoding="utf-8")
    gate_hash = hash_file(work / "phase0.gate.toml")
    print(f"pilot(50 gorev): sigma_hat_d={pilot['sigma_d']:.4f} pi_hat_d={pilot['pi_d']:.4f} "
          f"-> min_tasks: computed={plan['min_tasks_computed']} "
          f"rounded={plan['min_tasks_rounded']} effective={plan['min_tasks_effective']} "
          f"MDE={plan['mde_pp']:.2f}pp  (donduruldu)\n")

    print(f"{'senaryo':24} {'N':>4}  {'code':24} {'generation':24} {'karar':22} exit")
    print("-" * 114)
    rows = {}
    for name, spec in SCENARIOS.items():
        n_tasks = spec["tasks"] or plan["min_tasks_effective"]
        gj = _run_scenario(work / name, spec, n_tasks, gate_hash, gate_text, pilot, frozen_line)
        rows[name] = gj
        print(f"{name:24} {n_tasks:>4}  {gj['families']['code']['status']:24} "
              f"{gj['families']['generation']['status']:24} {gj['decision']:22} {gj['exit_code']}")

    print("\n--- Gecersizlik senaryolari (§15.1.11) ---")
    print(f"{'senaryo':20} {'kural':16} invalid_reasons")
    print("-" * 118)
    rule_ok = {}                                   # (kural no, senaryo) -> tetiklendi mi
    for name, spec in INVALIDITY.items():
        gj = _run_scenario(work / name, spec, plan["min_tasks_effective"], gate_hash,
                           gate_text, pilot, frozen_line)
        reason = " | ".join(gj["invalid_reasons"]) or "(BOS - kural tetiklenmedi!)"
        rule_ok[(RULE_NO[spec["invalid"]], name)] = (
            len(gj["invalid_reasons"]) == 1
            and gj["decision"] == "insufficient_evidence" and gj["exit_code"] == 11)
        print(f"{name:20} {spec['invalid']:16} {reason}")

    # §15.1.11/5 ve /7(görev sayısı) AİLE düzeyindedir: ölçüm geçerli kalır, o aile karar veremez.
    # Doğru G1 dalının tetiklendiği izden de doğrulanır (aynı G1'i başka bir sebep de açabilir).
    ha = rows["8_human_agreement_lt_70"]
    tk = rows["5_insufficient"]
    rule_ok[(5, "8_human_agreement_lt_70")] = (
        not ha["invalid_reasons"]
        and ha["families"]["generation"]["status"] == "insufficient_evidence"
        and ha["families"]["code"]["status"] == "justified"
        and ha["decision"] == "keep" and ha["exit_code"] == 0
        and any("human_agreement=0.65 < 0.70" in ln for ln in ha["decision_trace"]))
    rule_ok[(7, "5_insufficient (gorev)")] = (
        not tk["invalid_reasons"]
        and all(b["status"] == "insufficient_evidence" for b in tk["families"].values())
        and tk["decision"] == "insufficient_evidence" and tk["exit_code"] == 11
        and any("tasks=120 < min_tasks" in ln for ln in tk["decision_trace"]))

    print("\n--- G1-G5 izi (senaryo 1) ---")
    for line in rows["1_keep"]["decision_trace"]:
        print("  " + line)

    # §14.1 test 53/54: üretilen HER matrix.json ve summary.json §15.1.10'a uymalı
    n_runs = len(SCENARIOS) + len(INVALIDITY)
    schema_errs, dallar = [], set()
    for name in list(SCENARIOS) + list(INVALIDITY):
        schema_errs += [f"[pilot] {e}" for e in pilot_errs]
        schema_errs += [f"[53] {name}: {e}" for e in _check_test53(work / name / "matrix.json")]
        schema_errs += [f"[54] {name}: {e}"
                        for e in _check_test54(work / name / "results" / "summary.json")]
        schema_errs += [f"[51] {name}: {e}" for e in _check_gate(work / name / "gate.json")]
        # test 53'ün dejenere dalları gerçekten üretildi mi (senaryolar vestigial kalmasın)
        for blk in json.loads((work / name / "matrix.json").read_text(encoding="utf-8"))["families"].values():
            dallar.add(blk.get("undefined_reason"))
            dallar |= {p.get("reason") for p in blk["phi"].get("excluded") or []}
    eksik_dal = {"single_model", "no_valid_pairs", "insufficient_shared_tasks",
                 "no_verifier_evidence"} - dallar
    if eksik_dal:
        schema_errs.append(f"[53] uretilmeyen matrix.json dali: {sorted(eksik_dal)}")
    cit_status, cit_errs = _check_citations()
    schema_errs += [f"[54] {e}" for e in cit_errs]
    print(f"\n--- §14.1 test 51+53+54: gate.json + matrix.json + summary.json semasi "
          f"({n_runs} kosu) ---")
    for e in schema_errs:
        print("  FAIL " + e)
    if cit_status == "skip":
        print(f"  SKIP: 15.1.11 atif kontrolu YAPILMADI - DESIGN.md bulunamadi "
              f"({DESIGN_DOC})")
    if schema_errs:
        print(f"  EKSIK: {len(schema_errs)} ihlal")
    elif cit_status == "skip":
        print(f"  KISMI: sema kontrolleri gecti ({n_runs} kosu), atif kontrolu atlandi")
    else:
        print(f"  PASS: gate.json alan/deyismez sozlesmesi, matrix.json iki aile + phi/n_eff, "
              f"summary.json dort kol + scores/tasks, 15.1.11 atiflari tanimli ({n_runs} kosu); "
              f"dejenere dallar (single_model/no_valid_pairs/insufficient_shared_tasks/"
              f"no_verifier_evidence) uretildi")

    oz_errs = _selftest(work)
    schema_errs += oz_errs

    covered = {no for no, _ in rule_ok}
    missing = [f"[{no}] {name}" for (no, name), ok in rule_ok.items() if not ok]
    no_rule = sorted(set(range(1, 8)) - covered)
    print(f"\n--- §15.1.11 kapsama: {len(covered)}/7 kural, {len(rule_ok)} senaryo ---")
    for (no, name), ok in rule_ok.items():
        print(f"  {'OK   ' if ok else 'EKSIK'} [{no}] {name}")
    ok_all = covered == set(range(1, 8)) and not missing and not schema_errs
    if ok_all:
        print(f"\nPASS: §15.1.11'in yedi kuralinin hepsi tetiklendi ({len(rule_ok)} senaryo)")
    else:
        neden = ([f"tetiklenmeyen/hatali: {', '.join(missing)}"] if missing else []) \
                + ([f"kapsanmayan kural: {no_rule}"] if no_rule else []) \
                + ([f"{len(schema_errs)} sema/oz-test ihlali"] if schema_errs else [])
        print("\nFAIL: " + "; ".join(neden))
    return 0 if ok_all else 1

GATE_TOML = """# phase0.gate.toml — kosudan ONCE commit edilir
[phase0]
power            = 0.80
pilot_tasks      = 50
target_delta_pp  = 2.0
design_effect    = 1.0
min_tasks_floor  = 150
seeds            = 3
task_families    = ["code", "generation"]
min_gain_pp_review        = 2.0
min_gain_pp_multi         = 2.0
min_gain_pp_nonverifiable = 3.0
significance      = 0.05
min_effective_votes = 1.5
"""

# effects_pp: {"review": Δ_review, "multi": Δ_multi (D−A), "sc": Δ_sc}
SCENARIOS = {
    # §15.1.10 örneğindeki sayılarla aynı: code Δ_review 3.4 / Δ_multi 4.4, generation 1.8 / 3.6
    "1_keep": {
        "tasks": None,          # = power.min_tasks_effective
        "effects": {"code": {"review": 3.4, "multi": 4.4, "sc": -0.7},
                    "generation": {"review": 1.8, "multi": 3.6, "sc": 0.4}},
        "human_agreement": {"code": None, "generation": 0.81},
    },
    # yalnızca generation eşiği geçer -> keep_provisional (exit 0)
    "2_keep_provisional": {
        "tasks": None,          # = power.min_tasks_effective
        "effects": {"code": {"review": 0.5, "multi": 0.8, "sc": 0.0},
                    "generation": {"review": 6.0, "multi": 7.0, "sc": 0.2}},
        "human_agreement": {"code": None, "generation": 0.81},
    },
    # iki aile de multi_not_justified -> remove_multi_model (exit 10)
    "3_remove_multi_model": {
        "tasks": None,          # = power.min_tasks_effective
        "effects": {"code": {"review": -3.0, "multi": -2.5, "sc": 0.0},
                    "generation": {"review": -3.0, "multi": -2.5, "sc": 0.0}},
        "human_agreement": {"code": None, "generation": 0.81},
    },
    # multi geçer, review geçmez -> remove_review_layer (exit 10)
    "4_remove_review_layer": {
        "tasks": None,          # = power.min_tasks_effective
        "effects": {"code": {"review": -3.0, "multi": 4.0, "sc": 0.0},
                    "generation": {"review": -2.0, "multi": 5.0, "sc": 0.0}},
        "human_agreement": {"code": None, "generation": 0.81},
    },
    # G1: tasks < min_tasks -> insufficient_evidence (exit 11)
    "5_insufficient": {
        "tasks": 120,
        "effects": {"code": {"review": 4.0, "multi": 5.0, "sc": 0.0},
                    "generation": {"review": 4.0, "multi": 5.0, "sc": 0.0}},
        "human_agreement": {"code": None, "generation": 0.81},
    },
    # G2: dejenere panel (rho 0.95 -> n_eff < 1.5) -> multi_not_justified (exit 10)
    "6_degenerate_panel": {
        "tasks": None,          # = power.min_tasks_effective
        "effects": {"code": {"review": 6.0, "multi": 7.0, "sc": 0.0},
                    "generation": {"review": 6.0, "multi": 7.0, "sc": 0.0}},
        "human_agreement": {"code": None, "generation": 0.81},
        "rho": {"code": 0.95, "generation": 0.95},
    },
    # §15.1.11/5: generation insan-hakem uyumu < 0.70 -> o aile insufficient_evidence
    "8_human_agreement_lt_70": {
        "tasks": None,
        "effects": {"code": {"review": 3.4, "multi": 4.4, "sc": -0.7},
                    "generation": {"review": 6.0, "multi": 7.0, "sc": 0.4}},
        "human_agreement": {"code": None, "generation": 0.65},
    },
}

# §14.1 test 53: dejenere portföyler — `status="undefined"` ve `phi.excluded`
# dalları her koşuda kendiliğinden sınansın (tek model / yetersiz ortak görev).
SCENARIOS["9_tek_model"] = {
    "tasks": None,
    "effects": SCENARIOS["1_keep"]["effects"],
    "human_agreement": {"code": None, "generation": 0.81},
    "models": ["model-a"],
}
SCENARIOS["10_az_ortak_gorev"] = {
    "tasks": None,
    "effects": SCENARIOS["1_keep"]["effects"],
    "human_agreement": {"code": None, "generation": 0.81},
    "label_shared_tasks": 12,        # n_eff_min_shared_tasks=20'nin altinda
}
# §15.1.10: proxy etiketi hiç yok → undefined_reason=no_verifier_evidence
SCENARIOS["11_kanit_yok"] = {
    "tasks": None,
    "effects": SCENARIOS["1_keep"]["effects"],
    "human_agreement": {"code": None, "generation": 0.81},
    "models": [],                    # etiketsiz portfoy (n=0)
}

# §15.1.11 geçersizlik senaryoları: her biri TEK bozulma, diğer koşullar temiz
_BASE = {"tasks": None,
         "effects": SCENARIOS["1_keep"]["effects"],
         "human_agreement": SCENARIOS["1_keep"]["human_agreement"]}
RULE_NO = {"frontier": 1, "equivalence": 2, "budget": 2, "n_differs": 2,
           "config_edited": 3, "mock": 4, "single_seed": 6, "no_freeze": 7}
INVALIDITY = {name: {**_BASE, "invalid": kind} for name, kind in [
    ("I1_frontier",      "frontier"),        # /1 hedef portföy dışı
    ("I2_esitleme",      "equivalence"),     # /2 denetlenen koşul farklı
    ("I2b_butce",        "budget"),          # /2 eşitlenen toplam bütçe farklı
    ("I2c_ornek_sayisi", "n_differs"),       # /2 A ile B farklı n
    ("I3_esik_degisti",  "config_edited"),   # /3 commit sonrası eşik değişti
    ("I4_mock",          "mock"),             # /4 MockProvider
    ("I6_tek_seed",      "single_seed"),      # /6 tek seed
    ("I7_dondurulmamis", "no_freeze"),        # /7 min_tasks dondurulmadı
]}
INVALIDITY["I6_tek_seed"]["run_seeds"] = 1          # seed'ler arası varyans yok


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Converge Phase 0 kapi prototipi (15.1.10)")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p1 = sub.add_parser("pilot")
    p1.add_argument("--family", default="code", choices=FAMILIES)
    p1.add_argument("--tasks", type=int, default=50)
    p1.add_argument("--seed", type=int, default=7)
    p1.add_argument("--out", default="pilot.json")
    p1.set_defaults(fn=cmd_pilot)

    p2 = sub.add_parser("matrix")
    p2.add_argument("--families", default="code,generation")
    p2.add_argument("--tasks", type=int, default=450)
    p2.add_argument("--seed", type=int, default=7)
    p2.add_argument("--out", default="matrix.json")
    p2.set_defaults(fn=cmd_matrix)

    p3 = sub.add_parser("gate")
    p3.add_argument("--gate", required=True)
    p3.add_argument("--results", required=True)
    p3.add_argument("--matrix", required=True)
    p3.add_argument("--pilot", required=True)
    p3.add_argument("--output", default="gate.json")
    p3.add_argument("--report", default=None)
    p3.set_defaults(fn=cmd_gate)

    p4 = sub.add_parser("demo")
    p4.add_argument("--workdir", default="/tmp/converge-gate-demo")
    p4.set_defaults(fn=cmd_demo)

    args = ap.parse_args(argv)
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
