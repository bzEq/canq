#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

tla=tools/tla2tools.jar
java=tools/jdk/bin/java
common=(-XX:+UseParallelGC -jar "$tla" -deadlock -cleanup -workers 4)

echo "== QEMU kernel self-test =="
./run.sh

echo
echo "== intrusive heap: host tests =="
(cd intrusive_heap && cargo test --target x86_64-unknown-linux-gnu)

echo
echo "== intrusive heap: no_std kernel-target build =="
(cd intrusive_heap && cargo build --release --target riscv64gc-unknown-none-elf)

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
