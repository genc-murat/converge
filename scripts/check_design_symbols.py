#!/usr/bin/env python3
"""DESIGN.md implementation notes -> Rust source symbol check.

On every "Implementation note (v1.3.26, `P?-??`)" line, backticked identifiers
are searched as whole words in Rust sources under `crates/` and `bench/`; each
segment of an `a::b` path is searched independently so later renames (e.g.
`stop_if_cancelled` -> `stop_if_done`) are caught by CI.

Scope: only code-shaped identifiers are checked (snake_case, CamelCase, or their
`::` joins); ALL_CAPS prose and formulas are skipped. Non-Rust identifiers that
appear code-shaped in notes are listed in ALLOWED with justification. Exit codes:
0 clean, 1 missing symbol, 2 self-test failure.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTE = re.compile(r"Implementation note \(v1\.3\.26, `([A-Z0-9-]+)`")
TOKEN = re.compile(r"`([^`]+)`")
SEGMENT = r"(?:[a-z][a-z0-9_]*|[A-Z][a-z][A-Za-z0-9]*)"
SHAPE = re.compile(SEGMENT + r"(?:::" + SEGMENT + r")*")

# Non-Rust identifiers appearing backticked in notes (justification required).
ALLOWED = {
    "guided_json": "vLLM wire field name; not a Rust symbol (§4.11 note)",
    "injection_detected": "event name recorded in run_events JSON payload (§11.2 note)",
    "macros": "Cargo feature name, not a Rust symbol (§11.3 note)",
    "init": "planned CLI subcommand; noted explicitly in §13 `P5-01`",
}


def sources():
    text = []
    for folder in ("crates", "bench"):
        for path in sorted((ROOT / folder).rglob("*.rs")):
            text.append(path.read_text(encoding="utf-8"))
    if not text:
        raise SystemExit("error: no Rust source files found")
    return "\n".join(text)


def defined(name, code):
    return re.search(r"(?<!\w)" + re.escape(name) + r"(?!\w)", code) is not None


def check(design, code):
    """[(task, expression, parts missing from code)] in task order."""
    missing = []
    for line in design.splitlines():
        note = NOTE.search(line)
        if not note:
            continue
        for token in TOKEN.findall(line):
            if token in ALLOWED or not SHAPE.fullmatch(token):
                continue
            absent = [part for part in token.split("::") if not defined(part, code)]
            if absent:
                missing.append((note.group(1), token, absent))
    return missing


def notes(design):
    return sum(1 for line in design.splitlines() if NOTE.search(line))


def checked(design):
    return sum(
        1
        for line in design.splitlines()
        if NOTE.search(line)
        for token in TOKEN.findall(line)
        if token not in ALLOWED and SHAPE.fullmatch(token)
    )


# Synthetic pair: two symbols exist in code, one was renamed, one is
# allowlisted, one is ALL_CAPS prose. Expected: only `stop_if_cancelled` fails.
ST_DESIGN = (
    "**Implementation note (v1.3.26, `P0-00`):** `remove_database` and "
    "`Engine::stop_if_done` exist in code; `Engine::stop_if_cancelled` is stale; "
    "`guided_json` allowed; `SIGINT` prose; `x::y::z` missing."
)
ST_CODE = "fn remove_database() {}\nimpl Engine { fn stop_if_done() {} }\n"


def selftest():
    found = {token for _, token, _ in check(ST_DESIGN, ST_CODE)}
    expected = {"Engine::stop_if_cancelled", "x::y::z"}
    ok = True
    for token in ("remove_database", "Engine::stop_if_done", "guided_json", "SIGINT"):
        hit = token not in found
        print(("PASS " if hit else "FAIL ") + f"selftest: `{token}` accepted")
        ok &= hit
    for token in sorted(expected):
        hit = token in found
        print(("PASS " if hit else "FAIL ") + f"selftest: `{token}` rejected")
        ok &= hit
    return ok


def main():
    design = (ROOT / "DESIGN.md").read_text(encoding="utf-8")
    if not selftest():
        return 2
    missing = check(design, sources())
    print(
        f"implementation notes: {notes(design)} | checked symbols: {checked(design)}"
        f" | missing from code: {len(missing)}"
    )
    for task, token, absent in missing:
        print(f"  {task}: `{token}` -> missing in code: {', '.join(absent)}")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
