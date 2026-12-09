#!/usr/bin/env bash
# Fetch Alpine x86_64 packages from a package list.
# Usage: fetch-apks.sh <list-file> <dest-dir> [branch]
set -u
here=$(cd "$(dirname "$0")" && pwd)
list=${1:?package list}
dest=${2:?destination}
branch=${3:-${CANQ_ALPINE_BRANCH:-edge}}
mirror=${CANQ_ALPINE_MIRROR:-https://mirrors.tuna.tsinghua.edu.cn/alpine}
mkdir -p "$dest"
missing=0
while read -r repo package; do
    [ -n "$package" ] || continue
    if [ -s "$dest/$package" ]; then
        continue
    fi
    if curl --http1.1 -fLsS --retry 2 --max-time 300 -o "$dest/$package" \
        "$mirror/$branch/$repo/x86_64/$package"; then
        continue
    fi
    echo "MISSING $repo/$package"
    missing=$((missing + 1))
done < "$list"
echo "packages in $dest (missing $missing)"
