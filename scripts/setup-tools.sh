#!/usr/bin/env bash
# Fetch the local, unprivileged toolchain used by run.sh/check.sh.
# Safe to re-run; skips work when the tools already exist.
set -euo pipefail
cd "$(dirname "$0")/.."

need_qemu=1
[ -x tools/sysroot/usr/bin/qemu-system-riscv64 ] && need_qemu=0
need_java=1
[ -x tools/jdk/bin/java ] && need_java=0
need_tla=1
[ -f tools/tla2tools.jar ] && need_tla=0

# Optional proxy for github/adoptium; direct access usually works with
# the configured cargo/apt mirrors.
CURL=(curl -sSL)
if [ -n "${PROXY:-}" ]; then
    CURL=(curl -sSL --proxy "$PROXY")
fi

if [ "$need_qemu" = 1 ]; then
    echo "== fetching qemu-system-riscv64 (Debian packages, no root) =="
    mkdir -p tools/debs
    ( cd tools/debs
      apt-get download qemu-system-riscv qemu-system-common qemu-system-data \
          libfdt1 libcapstone5 libibverbs1 libpmem1 librdmacm1t64 \
          libslirp0 libvdeplug2t64 opensbi libndctl6 libdaxctl1
      for f in *.deb; do dpkg-deb -x "$f" ../sysroot; done )
fi

if [ "$need_java" = 1 ]; then
    echo "== fetching Temurin JDK 21 =="
    curl_cmd=("${CURL[@]}" -o tools/jdk.tar.gz \
        "https://api.adoptium.net/v3/binary/latest/21/ga/linux/x64/jdk/hotspot/normal/eclipse")
    "${curl_cmd[@]}"
    mkdir -p tools/jdk
    tar xzf tools/jdk.tar.gz -C tools/jdk --strip-components=1
fi

if [ "$need_tla" = 1 ]; then
    echo "== fetching tla2tools.jar =="
    "${CURL[@]}" -o tools/tla2tools.jar \
        "https://github.com/tlaplus/tlaplus/releases/latest/download/tla2tools.jar"
fi

rustup target add riscv64gc-unknown-none-elf
echo "tools ready"
