#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

tla=tools/tla2tools.jar
java=tools/jdk/bin/java
common=(-XX:+UseParallelGC -jar "$tla" -deadlock -cleanup -workers 4)

echo "== QEMU kernel self-test =="
./run.sh

echo "== QEMU ramfb/input smoke =="
python3 scripts/display-smoke.py

echo
echo "== intrusive heap: host tests =="
(cd intrusive_heap && cargo test --target x86_64-unknown-linux-gnu)

echo
echo "== intrusive heap: no_std kernel-target build =="
(cd intrusive_heap && cargo build --release --target riscv64gc-unknown-none-elf)

echo
echo "== Loom models: refcount, shootdown slots, timer, turnstile =="
(cd loom_models && cargo test --target x86_64-unknown-linux-gnu)

echo
echo "== TLC: safety invariants =="
"$java" "${common[@]}" -config specs/Canq.cfg specs/Canq.tla

echo
echo "== TLC: liveness under fairness =="
"$java" "${common[@]}" -config specs/CanqLive.cfg specs/Canq.tla

echo
echo "== TLC: physical frame allocator =="
"$java" "${common[@]}" -config specs/FrameAlloc.cfg specs/FrameAlloc.tla

echo
echo "== TLC: Sv39 page-table structure =="
"$java" "${common[@]}" -config specs/PageTable.cfg specs/PageTable.tla

echo
echo "== TLC: TLB shootdown =="
"$java" "${common[@]}" -config specs/TlbShootdown.cfg specs/TlbShootdown.tla

echo
echo "== TLC: timer sleep/wake =="
"$java" "${common[@]}" -config specs/Timer.cfg specs/Timer.tla

echo
echo "== TLC: address-space copy =="
"$java" "${common[@]}" -config specs/AddressSpaceCopy.cfg specs/AddressSpaceCopy.tla

echo
echo "== TLC: fork/wait lifecycle =="
"$java" "${common[@]}" -config specs/Fork.cfg specs/Fork.tla

# Run a check whose invariant is expected to be violated; finding the
# violation proves that the modelled feature is reachable.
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

echo
echo "== TLC: shootdown concurrency/batching witnesses =="
expect_violation specs/TlbShootdownConcurrent.cfg specs/TlbShootdownWitness.tla NoConcurrent
expect_violation specs/TlbShootdownBatch.cfg specs/TlbShootdownWitness.tla NoBatch

echo
echo "== TLC: race witness (must be reachable) =="
log=$(mktemp)
trap 'rm -f "$log"' EXIT
if "$java" "${common[@]}" -config specs/CanqRace.cfg specs/Canq.tla >"$log" 2>&1; then
    echo "ERROR: race state was not reachable"
    exit 1
fi
if grep -q "Invariant NoRace is violated" "$log"; then
    echo "OK: woken-while-running race is reachable (expected invariant violation)"
else
    echo "ERROR: TLC failed for an unexpected reason:"
    tail -20 "$log"
    exit 1
fi
