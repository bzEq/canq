#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

ISO=target/canq-x86.iso
ACCEL=()
if [ -z "${CANQ_NO_KVM:-}" ] && [ -r /dev/kvm ]; then
    ACCEL=(-enable-kvm -cpu host)
fi

exec qemu-system-x86_64 \
    -machine q35 -m 2G -smp 4 \
    -cdrom "$ISO" -boot d \
    -serial stdio -display none -no-reboot -no-shutdown \
    "${ACCEL[@]}"
