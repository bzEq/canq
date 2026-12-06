#!/usr/bin/env bash
# TLC checks whose invariant is expected to be violated.  Finding the
# violation proves that the modelled feature is reachable.
set -euo pipefail
cd "$(dirname "$0")/.."

tla=tools/tla2tools.jar
java=tools/jdk/bin/java
common=(-XX:+UseParallelGC -jar "$tla" -deadlock -cleanup -workers 4)

expect_violation() {
    local cfg=$1 module=$2 invariant=$3
    local log
    log=$(mktemp)
    if "$java" "${common[@]}" -config "$cfg" "$module" >"$log" 2>&1; then
        echo "ERROR: $invariant was not reachable"
        rm -f "$log"
        exit 1
    fi
    if grep -q "Invariant $invariant is violated" "$log"; then
        echo "OK: $invariant reachable (expected invariant violation)"
    else
        echo "ERROR: TLC failed for an unexpected reason:"
        tail -20 "$log"
        rm -f "$log"
        exit 1
    fi
    rm -f "$log"
}

expect_violation specs/TlbShootdownConcurrent.cfg specs/TlbShootdownWitness.tla NoConcurrent
expect_violation specs/TlbShootdownBatch.cfg specs/TlbShootdownWitness.tla NoBatch
