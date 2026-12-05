#!/usr/bin/env bash
# Build the canq kernel for the Raspberry Pi Pico 2 W (RP2350, Hazard3)
# and wrap it into a UF2 for drag-and-drop flashing.
set -euo pipefail
cd "$(dirname "$0")"

target=riscv32imac-unknown-none-elf
export CANQ_BOARD=rp2350
export CARGO_TARGET_DIR=target/rp2350
# RUSTFLAGS replaces the per-target rustflags from .cargo/config.toml,
# so repeat the static relocation model here.
export RUSTFLAGS="--cfg rp2350 -C relocation-model=static"

cargo build --release --target "$target"

elf=target/rp2350/$target/release/canq
uf2=target/rp2350/canq-rp2350.uf2
python3 scripts/mkuf2_rp2350.py "$elf" "$uf2"

echo
echo "To flash: hold BOOTSEL, plug in (or re-plug) the USB cable, then"
echo "  cp $uf2 /media/$USER/RP2350 && sync"
echo "The board resets itself when the copy finishes."
