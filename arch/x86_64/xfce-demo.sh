#!/usr/bin/env bash
# Boot the x86_64 XFCE image for a human demo.
#
# The guest opens the panel, xfwm4, xfdesktop, Thunar, a GTK window and
# xfce4-terminal.  The default display is VNC; use CANQ_DEMO_DISPLAY=gtk (or
# another QEMU backend) for a local window.
set -euo pipefail
cd "$(dirname "$0")"

display=${CANQ_DEMO_DISPLAY:-vnc}
vnc=${CANQ_DEMO_VNC:-0.0.0.0:1}

if [ "${CANQ_XFCE_CLANG:-}" = 1 ]; then
    ./fetch-apks.sh xfce-clang-packages.txt target/xfce-clang-apks
fi
CANQ_XFCE=1 ./build.sh

DISK=target/x86-demo-persist.img
[ -f "$DISK" ] || truncate -s 8M "$DISK"

qemu=(qemu-system-x86_64 -machine q35 -m 3G -smp 4
      -cdrom target/canq-x86-xfce.iso -boot d -no-reboot
      -drive "file=$DISK,if=none,id=persist,format=raw"
      -device virtio-blk-pci,drive=persist)
if [ -z "${CANQ_NO_KVM:-}" ] && [ -r /dev/kvm ]; then
    qemu+=(-enable-kvm -cpu host)
fi
if [ "$display" = vnc ]; then
    qemu+=(-vnc "$vnc")
    echo "Canq x86_64 XFCE demo"
    echo "  VNC:  $vnc (all interfaces, no password)"
    echo "  view: vncviewer <this-host-lan-ip>:1"
else
    qemu+=(-display "$display")
    echo "Canq x86_64 XFCE demo (display $display)"
fi
echo "  stop: Ctrl-C in this terminal or close the QEMU window"
exec "${qemu[@]}"
