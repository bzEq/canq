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
appendix=()
if [ -n "${CANQ_SHELL:-}" ]; then
    appendix+=("canq.shell")
fi
if [ -n "${CANQ_INIT:-}" ]; then
    appendix+=("canq.init")
fi
if [ -n "${CANQ_GFX:-}" ]; then
    appendix+=("canq.gfx")
fi
if [ -n "${CANQ_TRACE:-}" ]; then
    appendix+=("canq.trace")
fi
if [ -n "${CANQ_TRACE_ALL:-}" ]; then
    appendix+=("canq.trace.all")
fi
if [ -n "${CANQ_FUZZ_SEED:-}" ]; then
    appendix+=("canq.fuzz=$CANQ_FUZZ_SEED")
fi
if [ -n "${CANQ_FUZZ_ITERS:-}" ]; then
    appendix+=("canq.fuzz_iters=$CANQ_FUZZ_ITERS")
fi
append=()
if [ ${#appendix[@]} -ne 0 ]; then
    append=(-append "${appendix[*]}")
fi

disk=()
if [ -n "${CANQ_DISK:-}" ]; then
    if [ ! -e "$CANQ_DISK" ]; then
        truncate -s "${CANQ_DISK_SIZE:-2M}" "$CANQ_DISK"
    fi
    disk=(-drive "file=$CANQ_DISK,if=none,id=canqdisk,format=raw" \
          -device "virtio-blk-device,drive=canqdisk")
fi
display=(-nographic)
gfx=()
qmp=()
if [ -n "${CANQ_GFX:-}" ] || [ -n "${CANQ_RAMFB:-}" ]; then
    mode=${CANQ_DISPLAY:-vnc}
    case "$mode" in
        none) display=(-display none -serial mon:stdio) ;;
        vnc) display=(-vnc "${CANQ_VNC:-127.0.0.1:1}" -serial mon:stdio) ;;
        *) display=(-display "$mode" -serial mon:stdio) ;;
    esac
    gfx=(-device ramfb -device virtio-keyboard-device -device virtio-tablet-device)
fi
if [ -n "${CANQ_QMP:-}" ]; then
    qmp=(-qmp "unix:$CANQ_QMP,server=on,wait=off")
fi
timeout=${CANQ_TIMEOUT:-120}

exec env LD_LIBRARY_PATH="$lib" timeout "$timeout" "$qemu" \
    -machine virt -smp 4 -m "${CANQ_MEM:-2G}" "${display[@]}" \
    -bios "$bios" -L "$share" \
    -kernel "$kernel" "${initrd[@]}" "${append[@]}" "${disk[@]}" "${gfx[@]}" "${qmp[@]}"
