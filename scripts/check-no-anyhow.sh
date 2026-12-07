#!/usr/bin/env bash
# §6.3 gate: the library public API never returns `anyhow::Result`.
#
# anyhow is allowed only in binary targets (converge-cli) and in tests; the
# library crates express errors with ConvergeError / ProviderError. Comment
# lines are stripped before scanning, so prose may still discuss the ban.
# Run: bash scripts/check-no-anyhow.sh    (CI: `lint` job)

set -euo pipefail

libraries=(crates/converge-models crates/converge-providers crates/converge-consensus crates/converge-core)

files=$(find "${libraries[@]}" -name '*.rs')
if [[ -z $files ]]; then
    echo "error: no library sources found under ${libraries[*]}" >&2
    exit 1
fi

# shellcheck disable=SC2086  # no path under crates/ contains whitespace
if awk '!/^[[:space:]]*\/\// && /(^|[^[:alnum:]_])anyhow([^[:alnum:]_]|$)/ {
        printf "%s:%d: %s\n", FILENAME, FNR, $0
        found = 1
    }
    END { exit(found ? 1 : 0) }' $files; then
    echo "ok: no anyhow on the library surface"
else
    echo "error: library code uses anyhow; return ConvergeError instead (§6.3)" >&2
    exit 1
fi
