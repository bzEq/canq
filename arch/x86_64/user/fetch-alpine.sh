#!/usr/bin/env bash
# Fetch pinned Alpine x86_64 userland probes (static and dynamic BusyBox).
set -euo pipefail
cd "$(dirname "$0")"
root=$(cd .. && pwd)
dest=${1:-"$root/target/user"}
version=1.37.0-r15
musl_version=1.2.5-r12
jq_version=1.8.2-r0
onig_version=6.9.9-r0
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

fetch_verify "$base/jq-$jq_version.apk" \
    d3626f9ac6fd0f9c37d9241aca69814526bd97e64b9ddafb5eaffc405a7a5dc8 \
    "$tmp/jq.apk"
mkdir -p "$tmp/jq"
tar xzf "$tmp/jq.apk" -C "$tmp/jq" usr/bin/jq usr/lib/libjq.so.1.0.4 2>/dev/null
cp "$tmp/jq/usr/bin/jq" "$dest/jq"
cp "$tmp/jq/usr/lib/libjq.so.1.0.4" "$dest/libjq.so.1"
chmod +x "$dest/jq"

fetch_verify "$base/oniguruma-$onig_version.apk" \
    a8c4198e3951e66c4927c8915fc0fb10c628a73dbdb312c6b58f7e6452bfabe2 \
    "$tmp/onig.apk"
mkdir -p "$tmp/onig"
tar xzf "$tmp/onig.apk" -C "$tmp/onig" usr/lib/libonig.so.5.4.0 2>/dev/null
cp "$tmp/onig/usr/lib/libonig.so.5.4.0" "$dest/libonig.so.5"

echo "userland probes installed in $dest"
