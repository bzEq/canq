#!/usr/bin/env bash
# Fetch the pinned Alpine riscv64 packages used by scripts/gtk-initramfs.py.
# The GTK packages are in edge/community; their dependencies are in edge/main.
set -euo pipefail
dest=${1:-/tmp/opencode/gtk-apks}
mirror=${CANQ_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
list=$(dirname "$0")/gtk-packages.txt
mkdir -p "$dest"

while read -r repo package; do
    [ -n "$package" ] || continue
    if [ -s "$dest/$package" ]; then
        continue
    fi
    echo "fetching $repo/$package"
    curl --http1.1 -fLsS --retry 3 --max-time 600 -o "$dest/$package" \
        "$mirror/edge/$repo/riscv64/$package"
done < "$list"
echo "packages in $dest"
