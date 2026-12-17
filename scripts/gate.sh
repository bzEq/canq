#!/usr/bin/env bash
# Fixed merge gate: models, exact-code proofs, runtime checks and traces.
set -euo pipefail
cd "$(dirname "$0")/.."

stress=0
case "${1:-}" in
    "") ;;
    --stress) stress=1 ;;
    *) echo "usage: scripts/gate.sh [--stress]" >&2; exit 2 ;;
esac

run() {
    echo
    echo "== $* =="
    "$@"
}

run make check
run make x86-check
run make tlc
run make race
run make loom
run make kani
run make lean
run make trace
if [ "$stress" -eq 1 ]; then
    run make stress
fi

echo
echo "GATE PASSED"
