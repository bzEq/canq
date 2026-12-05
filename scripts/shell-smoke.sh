#!/usr/bin/env bash
# Build the external initramfs (BusyBox + musl), drive an interactive
# /bin/sh through QEMU stdin, then verify /sbin/init across two boots.
set -euo pipefail
cd "$(dirname "$0")/.."
work=${CANQ_CLANG_WORK:-/tmp/opencode/canq-clang}
CANQ_SHELL_SMOKE=1 scripts/clang-smoke.sh
CANQ_INITRD="$work/initramfs.cpio" python3 scripts/init-smoke.py
