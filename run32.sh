#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

target=riscv32imac-unknown-none-elf
kernel=target/$target/release/canq
qemu=tools/sysroot/usr/bin/qemu-system-riscv32
lib="$PWD/tools/sysroot/usr/lib/x86_64-linux-gnu"
bios=tools/sysroot/usr/lib/riscv32-linux-gnu/opensbi/generic/fw_dynamic.bin
share=tools/sysroot/usr/share/qemu

cargo build --release --target "$target"

appendix=()
if [ -n "${CANQ_STRESS_SEED:-}" ]; then
    appendix+=("canq.stress=$CANQ_STRESS_SEED")
fi
if [ -n "${CANQ_STRESS_ITERS:-}" ]; then
    appendix+=("canq.stress_iters=$CANQ_STRESS_ITERS")
fi
append=()
if [ ${#appendix[@]} -ne 0 ]; then
    append=(-append "${appendix[*]}")
fi

exec env LD_LIBRARY_PATH="$lib" timeout 120 "$qemu" \
    -machine virt -smp 4 -m 128M -nographic \
    -bios "$bios" -L "$share" \
    -kernel "$kernel" "${append[@]}"