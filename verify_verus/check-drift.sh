#!/usr/bin/env bash
# check-drift.sh — flag kernel sources that changed under annotated copies.
#
# Each annotated file records a machine-readable marker:
#
#     // canq-source: <repo-relative path> blob=<git hash-object>
#
# This script re-hashes the live sources and fails when a copy has
# drifted; the annotations in the affected file must then be reviewed and
# updated (and the recorded blob refreshed).
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
status=0
while IFS= read -r line; do
    rel_file="${line#"$root"/}"
    rel_file="${rel_file%%:*}"
    rest="${line#*:}"
    rest="${rest#*:}"
    src="$(printf '%s' "$rest" | sed -E 's|^ *// canq-source: ([^ ]+) blob=.*|\1|')"
    recorded="$(printf '%s' "$rest" | sed -E 's|^.*blob=([0-9a-f]+).*|\1|')"
    current="$(git -C "$root" hash-object "$root/$src" 2>/dev/null || echo MISSING)"
    if [ "$current" != "$recorded" ]; then
        echo "DRIFT  $rel_file"
        echo "  source:   $src"
        echo "  recorded: $recorded"
        echo "  current:  $current"
        status=1
    fi
done < <(grep -rn "^// canq-source:" "$root/verify_verus" --include='*.rs')
if [ "$status" -eq 0 ]; then
    echo "OK: no source drift"
fi
exit "$status"
