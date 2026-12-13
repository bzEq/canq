#!/usr/bin/env bash
# Boot the XFCE image for a human demo.  The guest opens Thunar and a terminal
# after the session is ready; use a VNC viewer (default) or a local QEMU
# display backend to interact with it.
set -euo pipefail
cd "$(dirname "$0")/.."

work=${CANQ_DEMO_WORK:-/tmp/opencode/canq-xfce-demo}
initrd="$work/initramfs.cpio"
display=${CANQ_DEMO_DISPLAY:-vnc}
vnc=${CANQ_DEMO_VNC:-127.0.0.1:1}

if [ "${CANQ_XFCE_CLANG:-}" = 1 ]; then
    clang_apks=${CANQ_XFCE_CLANG_APKS:-/tmp/opencode/clang-apks}
    scripts/fetch-clang.sh "$clang_apks"
    export CANQ_XFCE_CLANG_APKS="$clang_apks"
fi

cargo build --release
if [ ! -f "$initrd" ] \
    || [ "$PWD/scripts/xfce-demo-rcS.sh" -nt "$initrd" ] \
    || [ "$PWD/scripts/xfce-initramfs.py" -nt "$initrd" ]; then
    echo "building XFCE demo initramfs in $work ..."
    CANQ_XFCE_WORK="$work" \
    CANQ_XFCE_RCS="$PWD/scripts/xfce-demo-rcS.sh" \
        python3 scripts/xfce-initramfs.py
fi

echo
echo "Canq XFCE demo"
echo "  guest: 1024x768, panel, xfdesktop, Thunar and a terminal"
if [ "$display" = vnc ]; then
    echo "  VNC:   $vnc"
    echo "  view:  vncviewer $vnc"
else
    echo "  display backend: $display"
fi
echo "  stop:  Ctrl-C in this terminal or close the QEMU window"
echo

CANQ_INITRD="$initrd" \
CANQ_RAMFB=1 \
CANQ_INIT=1 \
CANQ_DISPLAY="$display" \
CANQ_VNC="$vnc" \
CANQ_TIMEOUT="${CANQ_DEMO_TIMEOUT:-86400}" \
    exec ./run.sh
