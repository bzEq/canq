#!/usr/bin/env bash
# run.sh — verify the fully proved files in verify_verus/ (top level only).
#
# Work-in-progress investigation artifacts live in poc/ and are not part
# of this gate.  Set VERUS to point at a verus binary; the default is
# `verus` on PATH.  See README.md for installation.
set -u
cd "$(dirname "$0")"
VERUS="${VERUS:-verus}"
if ! command -v "$VERUS" >/dev/null 2>&1; then
    echo "verus not found (VERUS=${VERUS})." >&2
    echo "Install a pinned release and the toolchain it requires;" >&2
    echo "see verify_verus/README.md, or set VERUS=/path/to/verus." >&2
    exit 2
fi
fail=0
for f in *.rs; do
    [ -e "$f" ] || continue
    out="$("$VERUS" "$f" --multiple-errors 40 2>&1)"
    summary="$(printf '%s\n' "$out" | grep -E '^verification results::' | tail -1)"
    if printf '%s' "$summary" | grep -qE ', 0 errors$'; then
        echo "OK   $f: ${summary#verification results:: }"
    else
        echo "FAIL $f: ${summary:-no verification result}"
        printf '%s\n' "$out" | grep -E '^error' | head -10
        fail=1
    fi
done
exit "$fail"
