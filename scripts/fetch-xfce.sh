#!/usr/bin/env bash
# Fetch the pinned Alpine riscv64 packages used by scripts/xfce-initramfs.py.
# Only packages that are not already part of the GTK cache are listed.
set -euo pipefail
dest=${1:-/tmp/opencode/xfce-apks}
# In mainland China use e.g.
#   CANQ_ALPINE_MIRROR=https://mirrors.ustc.edu.cn/alpine scripts/fetch-xfce.sh
mirror=${CANQ_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
list=$(dirname "$0")/xfce-packages.txt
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
