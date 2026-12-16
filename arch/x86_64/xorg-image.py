#!/usr/bin/env python3
"""Assemble an x86_64 initramfs with Xorg, fbdev, xeyes and the desktop init."""
import glob
import os
import re
import shutil
import subprocess
import sys

ROOT_DIR = os.path.dirname(os.path.abspath(__file__))
WORK = os.environ.get("CANQ_XORG_WORK", "/build/non-tmp/opencode/canq-xorg-x86_64")
INITRAMFS = os.environ.get(
    "CANQ_XORG_INITRAMFS", os.path.join(ROOT_DIR, "target", "xorg-initramfs.cpio")
)
APK_DIR = os.environ.get(
    "CANQ_XORG_APKS", os.path.join(ROOT_DIR, "target", "xorg-apks")
)
ROOT = os.path.join(WORK, "root")
APK = os.path.join(WORK, "apk")
BASE_CPIO = os.path.join(ROOT_DIR, "target", "user", "initramfs.cpio")
DESKTOP_INIT = os.path.join(
    ROOT_DIR,
    "desktop",
    "target",
    "x86_64-unknown-linux-gnu",
    "release",
    "canq-desktop-init",
)


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def copy_file(src, dst, mode=None):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copyfile(src, dst)
    if mode is None:
        mode = 0o755 if os.access(src, os.X_OK) else 0o644
    os.chmod(dst, mode)


def needed(path):
    out = subprocess.run(
        ["readelf", "-d", path], capture_output=True, text=True
    ).stdout
    return re.findall(r"Shared library: \[(.+?)\]", out)


def find_lib(name):
    for base in ("usr/lib", "lib"):
        path = os.path.join(APK, base, name)
        if os.path.isfile(path):
            return os.path.realpath(path)
    return None


def copy_closure(binaries):
    pending = list(binaries)
    copied = set()
    loader = os.path.realpath(os.path.join(APK, "lib/ld-musl-x86_64.so.1"))
    while pending:
        path = pending.pop()
        if not os.path.isfile(path):
            print("missing binary", path)
            continue
        for name in needed(path):
            if name in copied:
                continue
            copied.add(name)
            if name.startswith("libc.musl"):
                copy_file(loader, os.path.join(ROOT, "lib", name))
                continue
            src = find_lib(name)
            if src is None:
                print("missing library", name, "for", path)
                continue
            copy_file(src, os.path.join(ROOT, "usr/lib", name))
            pending.append(src)
    copy_file(loader, os.path.join(ROOT, "lib/ld-musl-x86_64.so.1"))
    copy_file(loader, os.path.join(ROOT, "lib/libc.musl-x86_64.so.1"))


def copy_tree(src, dst):
    if not os.path.isdir(src):
        return
    for dirpath, _dirnames, filenames in os.walk(src):
        rel = os.path.relpath(dirpath, src)
        for name in filenames:
            path = os.path.join(dirpath, name)
            real = os.path.realpath(path)
            if not os.path.isfile(real):
                continue
            copy_file(real, os.path.join(dst, rel, name))


XORG_CONF = r"""
Section "ServerFlags"
    Option "AutoAddDevices" "false"
    Option "AutoEnableDevices" "false"
    Option "DontVTSwitch" "true"
    Option "DontZap" "false"
EndSection

Section "Files"
    FontPath "/usr/share/fonts/misc"
    FontPath "/usr/share/fonts/75dpi"
    FontPath "/usr/share/fonts/100dpi"
    FontPath "/usr/share/fonts/dejavu"
EndSection

Section "Module"
    Disable "glx"
    Disable "dri"
    Disable "dri2"
    Disable "dri3"
EndSection

Section "Device"
    Identifier "framebuffer"
    Driver "fbdev"
    Option "fbdev" "/dev/fb0"
    Option "ShadowFB" "false"
EndSection

Section "Monitor"
    Identifier "monitor"
    HorizSync 31.5-100.0
    VertRefresh 50.0-90.0
    Modeline "1280x800" 83.50 1280 1352 1480 1680 800 803 809 831 -hsync +vsync
EndSection

Section "Screen"
    Identifier "screen"
    Device "framebuffer"
    Monitor "monitor"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Modes "1280x800"
    EndSubSection
EndSection

Section "ServerLayout"
    Identifier "layout"
    Screen "screen"
EndSection
"""


def main():
    if not os.path.isdir(APK_DIR):
        raise SystemExit(f"APK cache not found: {APK_DIR}")
    if not os.path.isfile(BASE_CPIO):
        raise SystemExit(f"base initramfs not found: {BASE_CPIO}")
    if not os.path.isfile(DESKTOP_INIT):
        raise SystemExit("desktop init not built; run cargo in arch/x86_64/desktop")
    if os.path.exists(WORK):
        shutil.rmtree(WORK)
    os.makedirs(ROOT)
    os.makedirs(APK)
    with open(BASE_CPIO, "rb") as f:
        run("cpio", "-idm", cwd=ROOT, stdin=f)

    for name in sorted(os.listdir(APK_DIR)):
        if not name.endswith(".apk"):
            continue
        run(
            "tar",
            "xzf",
            os.path.join(APK_DIR, name),
            "-C",
            APK,
            stderr=subprocess.DEVNULL,
        )

    busybox = os.path.join(APK, "bin/busybox")
    copy_file(busybox, os.path.join(ROOT, "bin/busybox"))
    copy_file(busybox, os.path.join(ROOT, "bin/sh"))
    for applet in ("ls cat echo mount ps grep sed awk find date uname kill chmod").split():
        copy_file(busybox, os.path.join(ROOT, "bin", applet))

    bins = []
    for name in ("Xorg", "xeyes", "xev", "xsetroot"):
        src = os.path.join(APK, "usr/bin", name)
        copy_file(src, os.path.join(ROOT, "usr/bin", name))
        bins.append(src)
    src = os.path.join(APK, "usr/bin/xkbcomp")
    copy_file(src, os.path.join(ROOT, "usr/bin/xkbcomp"))
    bins.append(src)
    src = os.path.join(APK, "usr/libexec/Xorg")
    copy_file(src, os.path.join(ROOT, "usr/libexec/Xorg"))
    bins.append(src)

    modules = (
        "drivers/fbdev_drv.so",
        "input/evdev_drv.so",
        "libfbdevhw.so",
        "libshadow.so",
        "libshadowfb.so",
        "libwfb.so",
        "libexa.so",
    )
    for rel in modules:
        path = os.path.join(APK, "usr/lib/xorg/modules", rel)
        copy_file(path, os.path.join(ROOT, "usr/lib/xorg/modules", rel))
        bins.append(path)

    copy_closure(bins)

    copy_tree(os.path.join(APK, "etc/terminfo"), os.path.join(ROOT, "etc/terminfo"))
    copy_tree(
        os.path.join(APK, "usr/share/X11/xkb"),
        os.path.join(ROOT, "usr/share/X11/xkb"),
    )
    copy_tree(
        os.path.join(APK, "usr/share/fonts"), os.path.join(ROOT, "usr/share/fonts")
    )
    copy_tree(os.path.join(APK, "etc/fonts"), os.path.join(ROOT, "etc/fonts"))
    copy_tree(
        os.path.join(APK, "usr/share/fontconfig"),
        os.path.join(ROOT, "usr/share/fontconfig"),
    )

    os.makedirs(os.path.join(ROOT, "etc/X11"), exist_ok=True)
    with open(os.path.join(ROOT, "etc/X11/xorg.conf"), "w") as f:
        f.write(XORG_CONF)
    with open(os.path.join(ROOT, "etc/passwd"), "w") as f:
        f.write("root:x:0:0:root:/root:/bin/sh\n")
    with open(os.path.join(ROOT, "etc/group"), "w") as f:
        f.write("root:x:0:root\n")
    with open(os.path.join(ROOT, "desktop"), "w") as f:
        f.write("desktop\n")

    copy_file(DESKTOP_INIT, os.path.join(ROOT, "init"))

    run(
        sys.executable,
        os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "mkinitramfs.py"),
        ROOT,
        INITRAMFS,
    )
    print("wrote", INITRAMFS)
    print("root size", subprocess.check_output(["du", "-sh", ROOT], text=True).strip())


if __name__ == "__main__":
    main()
