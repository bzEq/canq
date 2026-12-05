#!/usr/bin/env bash
# Build the external initramfs (BusyBox + musl) and drive an interactive
# /bin/sh through QEMU stdin.
set -euo pipefail
cd "$(dirname "$0")/.."
CANQ_SHELL_SMOKE=1 exec scripts/clang-smoke.sh
