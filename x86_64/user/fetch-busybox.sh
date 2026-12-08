#!/usr/bin/env bash
# Fetch the pinned static BusyBox used by the optional x86_64 userland probe.
set -euo pipefail
cd "$(dirname "$0")"
root=$(cd .. && pwd)
dest=${1:-"$root/target/user/busybox"}
version=1.37.0-r15
sha256=70b3e33622ef605102f3d0d589ff8bc3aa7f7b10438348f7e78b867225f5f92c
mirror=${CANQ_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
apk="$mirror/v3.21/main/x86_64/busybox-static-$version.apk"

mkdir -p "$(dirname "$dest")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "fetching $apk"
curl --http1.1 -fLsS --retry 3 --max-time 300 -o "$tmp/busybox.apk" "$apk"
echo "$sha256  $tmp/busybox.apk" | sha256sum -c -
tar xzf "$tmp/busybox.apk" -C "$tmp" bin/busybox.static 2>/dev/null
cp "$tmp/bin/busybox.static" "$dest"
chmod +x "$dest"
echo "busybox installed at $dest"
