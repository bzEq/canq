#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

LIMINE_DIR=${LIMINE_DIR:-}
if [ -z "$LIMINE_DIR" ]; then
    for candidate in \
        "$PWD/../limine-binary" \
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

cargo build --release

rm -rf "$ISO_ROOT"
mkdir -p "$ISO_ROOT/boot" "$ISO_ROOT/EFI/BOOT"
cp "$KERNEL" "$ISO_ROOT/boot/canq-x86"
cp limine.conf "$ISO_ROOT/limine.conf"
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
