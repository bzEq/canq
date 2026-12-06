#!/usr/bin/env bash
# Host-only line coverage for architecture-independent modules.
#
# The bare-metal kernel cannot use LLVM's profiler runtime directly, so this
# script instruments the host test builds only. It covers frame_alloc,
# paging_core and intrusive_heap; QEMU/kernel coverage is separate.
set -euo pipefail
cd "$(dirname "$0")/.."

host=$(rustc -vV | sed -n 's/^host: //p')
: "${host:?could not determine the host target}"
target_dir="${CARGO_TARGET_DIR:-$PWD/target/host-coverage}"
out="$target_dir/coverage"
rm -rf "$out"
mkdir -p "$out"

sysroot="$(rustc --print sysroot)"
llvm_bin="$sysroot/lib/rustlib/$host/bin"
profdata="$llvm_bin/llvm-profdata"
cov="$llvm_bin/llvm-cov"
for tool in "$profdata" "$cov"; do
    test -x "$tool" || {
        echo "missing $tool; install the llvm-tools component" >&2
        exit 1
    }
done

export CARGO_TARGET_DIR="$target_dir"
export CARGO_INCREMENTAL=0
export RUSTFLAGS="-C instrument-coverage"

test_binary() {
    local dir=$1
    local name=$2
    local log="$out/$name-build.log"
    local line
    if ! (cd "$dir" && cargo test --target "$host" --no-run) >"$log" 2>&1; then
        cat "$log" >&2
        exit 1
    fi
    line=$(sed -n 's/.*Executable.*(\(.*\))$/\1/p' "$log" | tail -1)
    if [[ -z "$line" ]]; then
        echo "could not find the $name test binary" >&2
        exit 1
    fi
    if [[ "$line" = /* ]]; then
        printf '%s\n' "$line"
    else
        printf '%s\n' "$dir/$line"
    fi
}

run_coverage() {
    local name=$1
    local dir=$2
    local prefix=$3
    local exe
    exe=$(test_binary "$dir" "$name")

    echo "== $name =="
    LLVM_PROFILE_FILE="$out/$prefix-%m.profraw" "$exe"
    "$profdata" merge -sparse "$out/$prefix"-*.profraw -o "$out/$prefix.profdata"
    "$cov" report "$exe" -instr-profile="$out/$prefix.profdata" \
        -ignore-filename-regex='(rustc|/registry/)/'
    echo
}

# intrusive_heap is a separate crate with its own host unit tests.
run_coverage intrusive_heap intrusive_heap ih

# frame_alloc and paging_core are included by path in this test crate.
run_coverage host-tests host-tests core

echo "raw profiles and reports: $out"
