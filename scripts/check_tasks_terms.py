#!/usr/bin/env python3
"""TASKS.md -> DESIGN.md term check (reverse direction).

Verifies that every backticked identifier in each task row exists as a whole
word in DESIGN.md. Compound expressions are split on delimiters and each part is
checked; only formula fragments containing exponentiation (^2) are skipped. Each
run first executes a self-test on a synthetic pair (independent of doc prose).
Exit codes: 0 clean, 1 undefined term, 2 self-test failure.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ROW = re.compile(r"^\| `((?:PR|P\d)-\d\d)`")
ID = re.compile(r"(?:PR|P\d)-\d\d")
SPLIT = re.compile(r"[/()=:,\s\u00b7\u2192|\u2212{}]+")

# Synthetic pair: alpha, beta_gamma, --flag-a are defined; omega, --flag-b and
# pref_fix (prefix of pref_fix_extra) must be reported as undefined.
ST_TASKS = "| `PR-01` | `alpha`, `beta_gamma`, `--flag-a`, `omega`, `--flag-b`, `pref_fix` | - | ok |"
ST_DESIGN = "alpha beta_gamma --flag-a pref_fix_extra"


def defined(name, hay):
    return re.search(r"(?<!\w)" + re.escape(name) + r"(?!\w)", hay) is not None


def check(tasks, design):
    missing = []
    for line in tasks.splitlines():
        row = ROW.match(line)
        if not row:
            continue
        for name in re.findall(r"`([^`]+)`", line):
            if ID.fullmatch(name) or "\u00b2" in name or defined(name, design):
                continue
            parts = [p for p in SPLIT.split(name) if len(p) > 1]
            bad = [p for p in parts if not defined(p, design)]
            if bad:
                missing.append((row.group(1), name, ", ".join(bad)))
    return missing


def selftest():
    bad = {p for _, _, parts in check(ST_TASKS, ST_DESIGN) for p in parts.split(", ")}
    ok = True
    for name in ("omega", "--flag-b", "pref_fix"):          # must be rejected
        hit = name in bad
        print(("PASS " if hit else "FAIL ") + f"selftest: `{name}` rejected")
        ok &= hit
    for name in ("alpha", "beta_gamma", "--flag-a"):         # must be accepted
        hit = name not in bad
        print(("PASS " if hit else "FAIL ") + f"selftest: `{name}` accepted")
        ok &= hit
    return ok


def main():
    tasks = (ROOT / "TASKS.md").read_text(encoding="utf-8")
    design = (ROOT / "DESIGN.md").read_text(encoding="utf-8")
    if not selftest():
        return 2
    missing = check(tasks, design)
    rows = sum(1 for l in tasks.splitlines() if ROW.match(l))
    print(f"task rows: {rows} | undefined terms: {len(missing)}")
    for tid, name, bad in missing:
        print(f"  {tid}: `{name}` -> undefined: {bad}")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
