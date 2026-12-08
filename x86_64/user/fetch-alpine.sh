#!/usr/bin/env bash
# Fetch pinned Alpine x86_64 userland probes (static and dynamic BusyBox).
set -euo pipefail
cd "$(dirname "$0")"
root=$(cd .. && pwd)
dest=${1:-"$root/target/user"}
version=1.37.0-r15
musl_version=1.2.5-r12
mirror=${CANQ_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
base="$mirror/v3.21/main/x86_64"

mkdir -p "$dest"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fetch_verify() {
    local url=$1 sha=$2 out=$3
    if [ -s "$out" ]; then
        echo "$sha  $out" | sha256sum -c - >/dev/null
        return
    fi
    echo "fetching $url"
    curl --http1.1 -fLsS --retry 3 --max-time 300 -o "$tmp/$(basename "$url")" "$url"
    echo "$sha  $tmp/$(basename "$url")" | sha256sum -c -
    cp "$tmp/$(basename "$url")" "$out"
}

fetch_verify "$base/busybox-static-$version.apk" \
    70b3e33622ef605102f3d0d589ff8bc3aa7f7b10438348f7e78b867225f5f92c \
    "$tmp/busybox-static.apk"
tar xzf "$tmp/busybox-static.apk" -C "$tmp" bin/busybox.static 2>/dev/null
cp "$tmp/bin/busybox.static" "$dest/busybox"
chmod +x "$dest/busybox"

fetch_verify "$base/busybox-$version.apk" \
    67e1e173513bb4d066b8961c3c3c445822567a744d5ed3b3a2c1eb384077cd5c \
    "$tmp/busybox.apk"
mkdir -p "$tmp/dyn"
tar xzf "$tmp/busybox.apk" -C "$tmp/dyn" bin/busybox 2>/dev/null
cp "$tmp/dyn/bin/busybox" "$dest/busybox.dyn"
chmod +x "$dest/busybox.dyn"

fetch_verify "$base/musl-$musl_version.apk" \
    abfcfe822d37bb6fa621d7d682e26eba95152c642dc5619b768b4e4a9789133e \
    "$tmp/musl.apk"
mkdir -p "$tmp/musl"
tar xzf "$tmp/musl.apk" -C "$tmp/musl" lib/ld-musl-x86_64.so.1 2>/dev/null
cp "$tmp/musl/lib/ld-musl-x86_64.so.1" "$dest/ld-musl"

echo "userland probes installed in $dest"
