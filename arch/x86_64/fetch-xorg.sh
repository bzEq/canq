#!/usr/bin/env bash
# Fetch the pinned x86_64 Alpine packages used by xorg-image.py.
# Set CANQ_ALPINE_MIRROR to a closer mirror if the default is slow.
set -u
here=$(cd "$(dirname "$0")" && pwd)
dest=${1:-"$here/target/xorg-apks"}
mkdir -p "$dest"
mirror=${CANQ_ALPINE_MIRROR:-https://mirrors.tuna.tsinghua.edu.cn/alpine}
packages=(
    brotli-libs-1.2.1-r0.apk
    busybox-1.38.0-r9.apk
    encodings-1.1.0-r1.apk
    eudev-libs-3.2.15-r0.apk
    font-alias-1.0.6-r1.apk
    font-cursor-misc-1.0.4-r2.apk
    font-dejavu-2.37-r6.apk
    font-misc-misc-1.1.3-r2.apk
    fontconfig-2.18.4-r0.apk
    freetype-2.14.3-r0.apk
    gmp-6.3.0-r4.apk
    hwdata-pci-0.414-r0.apk
    libbsd-0.12.2-r0.apk
    libbz2-1.0.8-r6.apk
    libdrm-2.4.134-r0.apk
    libelf-0.195-r0.apk
    libepoxy-1.5.10-r1.apk
    libevdev-1.13.6-r0.apk
    libexpat-2.11.0-r0.apk
    libffi-3.8.2-r1.apk
    libfontenc-1.1.10-r0.apk
    libgcc-15.2.0-r9.apk
    libice-1.1.2-r0.apk
    libmd-1.3.0-r1.apk
    libncursesw-6.6_p20261114-r0.apk
    libpciaccess-0.19-r0.apk
    libpng-1.6.59-r0.apk
    libsm-1.2.6-r0.apk
    libstdc++-15.2.0-r9.apk
    libuuid-2.42.4-r4.apk
    libx11-1.8.14-r0.apk
    libxau-1.0.12-r0.apk
    libxaw-1.0.16-r1.apk
    libxcb-1.17.0-r2.apk
    libxcursor-1.2.3-r0.apk
    libxcvt-0.1.3-r0.apk
    libxdmcp-1.1.5-r1.apk
    libxext-1.3.7-r0.apk
    libxfixes-6.0.2-r0.apk
    libxfont2-2.0.10-r0.apk
    libxft-2.3.9-r0.apk
    libxi-1.8.4-r0.apk
    libxkbfile-1.2.0-r0.apk
    libxml2-2.13.9-r5.apk
    libxmu-1.3.1-r0.apk
    libxpm-3.5.20-r0.apk
    libxrandr-1.5.5-r0.apk
    libxrender-0.9.13-r0.apk
    libxshmfence-1.3.3-r0.apk
    libxt-1.3.1-r0.apk
    libxxf86vm-1.1.7-r0.apk
    mkfontscale-1.2.4-r0.apk
    mtdev-1.1.7-r0.apk
    musl-1.2.6-r7.apk
    ncurses-terminfo-base-6.6_p20261114-r0.apk
    nettle-3.10.2-r0.apk
    pixman-0.46.4-r0.apk
    util-macros-1.20.2-r0.apk
    xev-1.2.7-r0.apk
    xeyes-1.3.1-r0.apk
    xf86-input-evdev-2.11.0-r0.apk
    xf86-video-fbdev-0.5.0-r6.apk
    xkbcomp-1.5.0-r0.apk
    xkeyboard-config-2.49-r0.apk
    xorg-server-21.1.26-r0.apk
    xorg-server-common-21.1.26-r0.apk
    xsetroot-1.1.3-r1.apk
    xz-libs-5.8.5-r0.apk
    zlib-1.4-r0.apk
    zstd-libs-1.6.0-r1.apk
)
for p in "${packages[@]}"; do
    if [ -s "$dest/$p" ]; then continue; fi
    ok=0
    for repo in community main; do
        if curl --http1.1 -fLsS --retry 2 --max-time 300 -o "$dest/$p" "$mirror/edge/$repo/x86_64/$p"; then ok=1; break; fi
    done
    [ $ok = 1 ] || echo "MISSING $p"
done
echo "packages in $dest"
