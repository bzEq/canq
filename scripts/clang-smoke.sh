#!/usr/bin/env bash
# Build an external initramfs from Alpine riscv64 musl packages and run the
# kernel with QEMU's -initrd.  The package directory must contain:
#   clang23, clang23-libs, llvm23-libs, libstdc++, libgcc, musl
# The kernel self-test runs first and then execs /bin/clang --version.
set -euo pipefail
cd "$(dirname "$0")/.."

apks=${CANQ_CLANG_APKS:-/tmp/opencode/clang-apks}
work=${CANQ_CLANG_WORK:-/tmp/opencode/canq-clang}
root="$work/root"
if ! ls "$apks"/*.apk >/dev/null 2>&1; then
    scripts/fetch-clang.sh "$apks"
fi
rm -rf "$work"
mkdir -p "$root/bin" "$root/lib" "$work/apk"

cargo build --release
cpio_file=$(find "$PWD/target/riscv64gc-unknown-none-elf/release/build" -name initramfs.cpio -printf '%s %p\n' | sort -n | tail -1 | cut -d' ' -f2-)
if [ -z "$cpio_file" ]; then
    echo "embedded initramfs not found" >&2
    exit 1
fi
( cd "$root" && cpio -idm < "$cpio_file" 2>/dev/null )

for apk in "$apks"/*.apk; do
    tar xzf "$apk" -C "$work/apk"
done

clang_bin=$(find "$work/apk" -path "*/llvm23/bin/clang-23" -type f | head -1)
test -n "$clang_bin"
cp "$clang_bin" "$root/bin/clang"

copy_lib() {
    local name=$1
    local src
    src=$(find "$work/apk" -name "$name" | head -1)
    if [ -z "$src" ]; then
        echo "missing library: $name" >&2
        exit 1
    fi
    cp -L "$src" "$root/lib/$name"
}
copy_lib libclang-cpp.so.23.1
copy_lib libLLVM.so.23.1
copy_lib libstdc++.so.6
copy_lib libgcc_s.so.1
copy_lib libffi.so.8
copy_lib libz.so.1
copy_lib libzstd.so.1
copy_lib libxml2.so.2
copy_lib liblzma.so.5
copy_lib liblldCOFF.so.23.1
copy_lib liblldCommon.so.23.1
copy_lib liblldELF.so.23.1
copy_lib liblldMachO.so.23.1
copy_lib liblldMinGW.so.23.1
copy_lib liblldWasm.so.23.1
copy_lib libscudo.so

lld=$(find "$work/apk" -path "*/usr/bin/ld.lld" -type f | head -1)
test -n "$lld"
cp "$lld" "$root/bin/ld.lld"

musl=$(find "$work/apk" -name "libc.musl-riscv64.so.1" | head -1)
test -n "$musl"
cp "$musl" "$root/lib/ld-musl-riscv64.so.1"
cp "$musl" "$root/lib/libc.so"
cp "$musl" "$root/lib/libc.musl-riscv64.so.1"

include_dir=$(find "$work/apk" -maxdepth 6 -type d -path "*/lib/clang/23/include" | head -1)
if [ -n "$include_dir" ]; then
    mkdir -p "$root/usr/lib/clang/23"
    cp -a "$include_dir" "$root/usr/lib/clang/23/"
fi
cat > "$root/hello_world.c" <<'EOF'
static long syscall3(long nr, long a0, long a1, long a2) {
    register long x10 asm("a0") = a0;
    register long x11 asm("a1") = a1;
    register long x12 asm("a2") = a2;
    register long x17 asm("a7") = nr;
    asm volatile("ecall" : "+r"(x10) : "r"(x11), "r"(x12), "r"(x17) : "memory");
    return x10;
}

void _start(void) {
    static const char msg[] = "hello from clang on canq\n";
    syscall3(64, 1, (long)msg, sizeof(msg) - 1);
    syscall3(93, 0, 0, 0);
    for (;;) {
    }
}
EOF

python3 scripts/mkinitramfs.py "$root" "$work/initramfs.cpio"
CANQ_INITRD="$work/initramfs.cpio" CANQ_TIMEOUT=${CANQ_TIMEOUT:-600} ./run.sh
