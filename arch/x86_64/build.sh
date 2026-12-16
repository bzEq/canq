#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

LIMINE_DIR=${LIMINE_DIR:-}
if [ -z "$LIMINE_DIR" ]; then
    for candidate in \
        "$PWD/../../limine-binary" \
        "/build/non-tmp/opencode/limine-12.11.3/limine-binary"
    do
        if [ -x "$candidate/limine" ] && [ -f "$candidate/limine-bios.sys" ]; then
            LIMINE_DIR=$candidate
            break
        fi
    done
fi
if [ -z "$LIMINE_DIR" ]; then
    echo "set LIMINE_DIR to the directory containing limine and limine-bios.sys" >&2
    exit 1
fi

KERNEL=target/x86_64-unknown-none/release/canq-x86
ISO_ROOT=target/iso-root
ISO=target/canq-x86.iso
INITRAMFS=target/user/initramfs.cpio
if [ -n "${CANQ_XORG:-}" ]; then
    ISO=target/canq-x86-xorg.iso
    INITRAMFS=target/xorg-initramfs.cpio
fi
if [ -n "${CANQ_GTK:-}" ]; then
    ISO=target/canq-x86-gtk.iso
    INITRAMFS=target/gtk-initramfs.cpio
fi
if [ -n "${CANQ_XFCE:-}" ]; then
    ISO=target/canq-x86-xfce.iso
    INITRAMFS=target/xfce-initramfs.cpio
fi

cargo build --release

mkdir -p target/user
(cd user && cargo build --release)
cp user/target/x86_64-unknown-linux-gnu/release/canq-user target/user/init
as --64 -o target/user/hello.o user/init.S
ld -nostdlib -static -z max-page-size=0x1000 -T user/user.ld \
    -o target/user/hello target/user/hello.o
extra=()
if [ -f target/user/busybox ]; then
    extra+=(bin/busybox target/user/busybox)
fi
if [ -f target/user/busybox.dyn ] && [ -f target/user/ld-musl ]; then
    extra+=(bin/busybox.dyn target/user/busybox.dyn)
    extra+=(lib/ld-musl-x86_64.so.1 target/user/ld-musl)
fi
if [ -f target/user/jq ]; then
    extra+=(usr/bin/jq target/user/jq)
    extra+=(usr/lib/libjq.so.1 target/user/libjq.so.1)
    extra+=(usr/lib/libonig.so.5 target/user/libonig.so.5)
fi
python3 user/mkcpio.py target/user/initramfs.cpio \
    init target/user/init \
    hello target/user/hello \
    motd user/motd.txt \
    "${extra[@]}"

(cd desktop && cargo build --release)
if [ -n "${CANQ_XORG:-}" ]; then
    python3 xorg-image.py
fi
if [ -n "${CANQ_GTK:-}" ]; then
    python3 gtk-image.py
fi
if [ -n "${CANQ_XFCE:-}" ]; then
    python3 xfce-image.py
fi

rm -rf "$ISO_ROOT"
mkdir -p "$ISO_ROOT/boot" "$ISO_ROOT/EFI/BOOT"
cp "$KERNEL" "$ISO_ROOT/boot/canq-x86"
cp "$INITRAMFS" "$ISO_ROOT/boot/initramfs.cpio"
cp limine.conf "$ISO_ROOT/limine.conf"
printf '    MODULE_PATH: boot():/boot/initramfs.cpio\n' >> "$ISO_ROOT/limine.conf"
if [ -n "${CANQ_CMDLINE:-}" ]; then
    printf '    cmdline: %s\n' "$CANQ_CMDLINE" >> "$ISO_ROOT/limine.conf"
fi
cp "$LIMINE_DIR/limine-bios.sys" "$ISO_ROOT/boot/"
cp "$LIMINE_DIR/limine-bios-cd.bin" "$ISO_ROOT/boot/"
cp "$LIMINE_DIR/limine-uefi-cd.bin" "$ISO_ROOT/boot/"
cp "$LIMINE_DIR/BOOTX64.EFI" "$ISO_ROOT/EFI/BOOT/"

xorriso -as mkisofs -R -r -J \
    -b boot/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 \
    -boot-info-table -hfsplus -apm-block-size 2048 \
    --efi-boot boot/limine-uefi-cd.bin -efi-boot-part --efi-boot-image \
    --protective-msdos-label \
    "$ISO_ROOT" -o "$ISO"

"$LIMINE_DIR/limine" bios-install "$ISO"
echo "built $ISO"
