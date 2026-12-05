#!/usr/bin/env python3
"""TASKS.md -> DESIGN.md terim denetimi (ters yon).

Her gorev satirindaki backtick'li ad DESIGN.md'de tam kelime olarak var mi?
Ifadeler bolme kumesiyle parcalanip her parca aranir; yalnizca us isareti
(^2) tasiyan formul parcalari atlanir. Her kosuda once sentetik bir cift
uzerinde oz-test calisir (belge metninden bagimsiz). Cikis: 0 temiz,
1 tanimsiz ad, 2 oz-test.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ROW = re.compile(r"^\| `((?:PR|P\d)-\d\d)`")
ID = re.compile(r"(?:PR|P\d)-\d\d")
SPLIT = re.compile(r"[/()=:,\s\u00b7\u2192|\u2212{}]+")

# Sentetik cift: alpha, beta_gamma, --flag-a tanimli; omega, --flag-b ve
# pref_fix (pref_fix_extra'nin oneki) tanimsiz sayilmali.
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
    for name in ("omega", "--flag-b", "pref_fix"):          # reddedilmeli
        hit = name in bad
        print(("PASS " if hit else "FAIL ") + f"oz-test: `{name}` reddedildi")
        ok &= hit
    for name in ("alpha", "beta_gamma", "--flag-a"):         # gecmeli
        hit = name not in bad
        print(("PASS " if hit else "FAIL ") + f"oz-test: `{name}` kabul edildi")
        ok &= hit
    return ok


def main():
    tasks = (ROOT / "TASKS.md").read_text(encoding="utf-8")
    design = (ROOT / "DESIGN.md").read_text(encoding="utf-8")
    if not selftest():
        return 2
    missing = check(tasks, design)
    rows = sum(1 for l in tasks.splitlines() if ROW.match(l))
    print(f"gorev satiri: {rows} | tanimsiz ifade: {len(missing)}")
    for tid, name, bad in missing:
        print(f"  {tid}: `{name}` -> tanimsiz: {bad}")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
