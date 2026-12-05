#!/usr/bin/env python3
"""DESIGN.md uygulama notlari -> kod sembol denetimi.

Her "Uygulama notu (v1.3.26, `P?-??`)" satirinda backtick'lenen tanimlayicilar
fonksiyon/tip/modul/alan adlari olarak `crates/` ve `bench/` altindaki Rust
kaynaklarinda tam kelime olarak aranir; `a::b` yolunun her parcasi ayri aranir.
Boylece sonradan yeniden adlandirilan bir sembol notta kalirsa (or.
`stop_if_cancelled` -> `stop_if_done`) CI yakalar.

Esik: yalniz kod sekilli ifadeler denetlenir (snake_case, CamelCase ya da
bunlarin `::` birlesimi); ALL_CAPS prose ve formuller taranmaz. Rust sembolu
olmayan ama notta kod gibi gorunen adlar ALLOWED'da gerekcesiyle durur - yeni
giris eklemek bilincli bir karar ister. Cikis: 0 temiz, 1 eksik sembol,
2 oz-test.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTE = re.compile(r"Uygulama notu \(v1\.3\.26, `([A-Z0-9-]+)`")
TOKEN = re.compile(r"`([^`]+)`")
SEGMENT = r"(?:[a-z][a-z0-9_]*|[A-Z][a-z][A-Za-z0-9]*)"
SHAPE = re.compile(SEGMENT + r"(?:::" + SEGMENT + r")*")

# Rust sembolu olmayan, ama notta backtick'li gecen adlar (gerekce zorunlu).
ALLOWED = {
    "guided_json": "vLLM'in tel bicimi alani; Rust sembolu degil (§4.11 notu)",
    "injection_detected": "henuz yazilmayan olay turu (§11.2 notu bu eksigi zaten yazar)",
    "macros": "Cargo ozelligi adi, Rust sembolu degil (§11.3 notu)",
    "init": "kurulmamis CLI alt komutu; §13 `P5-01` notu bunu acikca yazar",
}


def sources():
    text = []
    for folder in ("crates", "bench"):
        for path in sorted((ROOT / folder).rglob("*.rs")):
            text.append(path.read_text(encoding="utf-8"))
    if not text:
        raise SystemExit("error: kotta Rust kaynagi bulunamadi")
    return "\n".join(text)


def defined(name, code):
    return re.search(r"(?<!\w)" + re.escape(name) + r"(?!\w)", code) is not None


def check(design, code):
    """[(gorev, ifade, kodda bulunmayan parcalar)] - gorev sirasina gore."""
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


# Sentetik cift: iki sembol de kotta var, biri yeniden adlandirilmis, bir giris
# izinli, bir ALL_CAPS prose. Beklenen: yalniz `stop_if_cancelled` eksik.
ST_DESIGN = (
    "**Uygulama notu (v1.3.26, `P0-00`):** `remove_database` ve "
    "`Engine::stop_if_done` kotta; `Engine::stop_if_cancelled` eskidi; "
    "`guided_json` izinli; `SIGINT` prose; `x::y::z` eksik."
)
ST_CODE = "fn remove_database() {}\nimpl Engine { fn stop_if_done() {} }\n"


def selftest():
    found = {token for _, token, _ in check(ST_DESIGN, ST_CODE)}
    expected = {"Engine::stop_if_cancelled", "x::y::z"}
    ok = True
    for token in ("remove_database", "Engine::stop_if_done", "guided_json", "SIGINT"):
        hit = token not in found
        print(("PASS " if hit else "FAIL ") + f"oz-test: `{token}` kabul edildi")
        ok &= hit
    for token in sorted(expected):
        hit = token in found
        print(("PASS " if hit else "FAIL ") + f"oz-test: `{token}` reddedildi")
        ok &= hit
    return ok


def main():
    design = (ROOT / "DESIGN.md").read_text(encoding="utf-8")
    if not selftest():
        return 2
    missing = check(design, sources())
    print(
        f"uygulama notu: {notes(design)} | denetlenen sembol: {checked(design)}"
        f" | kodda bulunmayan: {len(missing)}"
    )
    for task, token, absent in missing:
        print(f"  {task}: `{token}` -> kodda yok: {', '.join(absent)}")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
