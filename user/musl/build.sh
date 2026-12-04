#!/bin/sh
# Rebuild the static musl smoke-test binary.  The kernel embeds the checked-in
# `hello` fixture so a normal build needs no C toolchain; this script documents
# how to refresh it with a riscv64 musl sysroot (for example a musl.cc
# riscv64-linux-musl-cross toolchain) and is not run by build.rs.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cc=${CC:-riscv64-linux-musl-gcc}
sysroot=${MUSL_SYSROOT:?set MUSL_SYSROOT to the riscv64 musl prefix}
builtins=${COMPILER_RT_BUILTINS:-$sysroot/lib/libclang_rt.builtins-riscv64.a}
"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -O2 -c "$here/hello.c" -o "$here/hello.o"
"$cc" --sysroot="$sysroot" -march=rv64gc -mabi=lp64d -static -nostdlib \
    -Wl,--image-base=0x100000000 -Wl,--defsym=_DYNAMIC=0x100000000 \
    -Wl,--build-id=none -Wl,-e,_start \
    "$sysroot/lib/crt1.o" "$here/hello.o" "$sysroot/lib/libc.a" \
    "$builtins" -o "$here/hello"
rm -f "$here/hello.o"
