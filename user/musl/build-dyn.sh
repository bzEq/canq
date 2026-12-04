#!/bin/sh
# Rebuild the dynamically linked musl fixtures used by the ET_DYN/shared
# library tests.  Needs a shared musl sysroot (libc.so and Scrt1.o) plus
# compiler-rt builtins; the checked-in binaries keep normal builds toolchain
# free.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cc=${CC:-/tmp/opencode/riscv64-tools/riscv64-linux-musl-gcc}
sysroot=${MUSL_DYN_SYSROOT:?set MUSL_DYN_SYSROOT to a shared riscv64 musl prefix}
builtins=${COMPILER_RT_BUILTINS:?set COMPILER_RT_BUILTINS}
tmp=${TMPDIR:-/tmp}/canq-musl-dyn
mkdir -p "$tmp"

"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -O2 -fPIC \
    -c "$here/libfoo.c" -o "$tmp/libfoo.o"
"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -shared -nostdlib \
    -Wl,-soname,libfoo.so -Wl,-e,0 "$tmp/libfoo.o" -o "$here/libfoo.so"

"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -O2 -fPIE \
    -c "$here/hello.c" -o "$tmp/hello-pie.o"
"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -static -nostdlib \
    -Wl,--dynamic-linker=/lib/ld-musl-riscv64.so.1 -Wl,--build-id=none \
    -Wl,-e,_start "$sysroot/lib/Scrt1.o" "$sysroot/lib/crti.o" \
    "$tmp/hello-pie.o" "$sysroot/lib/libc.so" "$sysroot/lib/crtn.o" \
    "$builtins" -o "$here/hello-dyn"

"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -O2 -fPIE \
    -c "$here/hello-shared.c" -o "$tmp/hello-shared.o"
"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -static -nostdlib \
    -Wl,--dynamic-linker=/lib/ld-musl-riscv64.so.1 -Wl,--build-id=none \
    -Wl,-e,_start "$sysroot/lib/Scrt1.o" "$sysroot/lib/crti.o" \
    "$tmp/hello-shared.o" -L"$here" -lfoo "$sysroot/lib/libc.so" \
    "$sysroot/lib/crtn.o" "$builtins" -o "$here/hello-shared"
