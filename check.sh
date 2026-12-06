#!/usr/bin/env bash
# Runtime and standalone-crate checks.  Protocol models and proofs live in
# scripts/gate.sh, which composes this layer with TLC, Loom and Kani.
set -euo pipefail
cd "$(dirname "$0")"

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
