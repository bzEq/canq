#!/usr/bin/env bash
# Fetch the pinned Alpine riscv64 musl packages used by clang-smoke.sh and
# shell-smoke.sh.
# Set CANQ_ALPINE_MIRROR to a closer mirror if the default is slow, e.g.
#   CANQ_ALPINE_MIRROR=https://mirrors.tuna.tsinghua.edu.cn/alpine
set -euo pipefail
dest=${1:-/tmp/opencode/clang-apks}
mirror=${CANQ_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
mkdir -p "$dest"

packages=(
    clang23-23.1.6-r0.apk
    # The 23.1.6 mirror snapshot is gone; the resource headers are
    # compatible within LLVM 23.
    clang23-headers-23.1.7-r0.apk
    clang23-libs-23.1.6-r0.apk
    llvm23-libs-23.1.6-r0.apk
    libstdc++-15.2.0-r9.apk
    libgcc-15.2.0-r9.apk
    musl-1.2.6-r7.apk
    libffi-3.8.2-r1.apk
    zlib-1.4-r0.apk
    zstd-libs-1.6.0-r1.apk
    libxml2-2.13.9-r5.apk
    xz-libs-5.8.4-r0.apk
    lld23-23.1.6-r0.apk
    lld23-libs-23.1.6-r0.apk
    scudo-malloc-23.1.6-r0.apk
    musl-dev-1.2.6-r7.apk
    compiler-rt-23.1.6-r0.apk
    linux-headers-7.3.7-r0.apk
    busybox-1.38.0-r9.apk
)

for package in "${packages[@]}"; do
    if [ ! -s "$dest/$package" ]; then
        echo "fetching $package"
        curl --http1.1 -fLsS --retry 3 --max-time 600 -o "$dest/$package" \
            "$mirror/edge/main/riscv64/$package"
    fi
done
echo "packages in $dest"
