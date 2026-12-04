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

exec env LD_LIBRARY_PATH="$lib" timeout 120 "$qemu" \
    -machine virt -smp 4 -m 128M -nographic \
    -bios "$bios" -L "$share" \
    -kernel "$kernel"