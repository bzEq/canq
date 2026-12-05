#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

target=riscv64gc-unknown-none-elf
kernel=target/$target/release/canq
qemu=tools/sysroot/usr/bin/qemu-system-riscv64
lib="$PWD/tools/sysroot/usr/lib/x86_64-linux-gnu"
bios=tools/sysroot/usr/lib/riscv64-linux-gnu/opensbi/generic/fw_dynamic.bin
share=tools/sysroot/usr/share/qemu

cargo build --release

initrd=()
if [ -n "${CANQ_INITRD:-}" ]; then
    initrd=(-initrd "$CANQ_INITRD")
fi
append=()
if [ -n "${CANQ_SHELL:-}" ]; then
    append=(-append "canq.shell")
fi
timeout=${CANQ_TIMEOUT:-120}

exec env LD_LIBRARY_PATH="$lib" timeout "$timeout" "$qemu" \
    -machine virt -smp 4 -m 1G -nographic \
    -bios "$bios" -L "$share" \
    -kernel "$kernel" "${initrd[@]}" "${append[@]}"
