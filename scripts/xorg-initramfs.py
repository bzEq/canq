#!/usr/bin/env python3
"""Assemble a Canq initramfs with Xorg, fbdev, evdev, xterm and xeyes.

The default package directory is /tmp/opencode/xorg-apks; populate it with
scripts/fetch-xorg.sh (or point CANQ_XORG_APKS at another cache).
"""
import glob
import os
import re
import shutil
import subprocess
import sys

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK = os.environ.get("CANQ_XORG_WORK", "/tmp/opencode/canq-xorg")
INITRAMFS = os.environ.get(
    "CANQ_XORG_INITRAMFS", os.path.join(WORK, "initramfs.cpio")
)
APK_DIR = os.environ.get("CANQ_XORG_APKS", "/tmp/opencode/xorg-apks")
ROOT = os.path.join(WORK, "root")
APK = os.path.join(WORK, "apk")
HELPERS = os.path.join(ROOT_DIR, "scripts", "xorg-helpers")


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
    loader = os.path.realpath(os.path.join(APK, "lib/ld-musl-riscv64.so.1"))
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
    copy_file(loader, os.path.join(ROOT, "lib/ld-musl-riscv64.so.1"))
    copy_file(loader, os.path.join(ROOT, "lib/libc.musl-riscv64.so.1"))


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


def build_helpers():
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    scrt = os.path.join(APK, "usr/lib/Scrt1.o")
    libx11 = find_lib("libX11.so.6")
    if not os.path.isfile(scrt) or libx11 is None:
        raise SystemExit("musl-dev/libX11 missing from the APK cache")
    for source, binary in (
        ("xkey-test.c", "xkey-test"),
        ("xfocus.c", "xfocus"),
    ):
        out = os.path.join(ROOT, "bin", binary)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        run(
            clang,
            "--target=riscv64-linux-musl",
            f"--sysroot={APK}",
            "-fuse-ld=lld",
            "-O2",
            "-pie",
            "-nostartfiles",
            "-nodefaultlibs",
            "-o",
            out,
            scrt,
            os.path.join(HELPERS, source),
            libx11,
            "-lc",
            "-Wl,-dynamic-linker,/lib/ld-musl-riscv64.so.1",
            "-Wl,--strip-debug",
        )


def main():
    if not os.path.isdir(APK_DIR):
        raise SystemExit(f"APK cache not found: {APK_DIR}")
    cpios = glob.glob(
        os.path.join(
            ROOT_DIR,
            "target/riscv64gc-unknown-none-elf/release/build/canq-*/out/initramfs.cpio",
        )
    )
    if not cpios:
        raise SystemExit("embedded initramfs not found; run cargo build --release")
    base_cpio = max(cpios, key=os.path.getmtime)
    if os.path.exists(WORK):
        shutil.rmtree(WORK)
    os.makedirs(ROOT)
    os.makedirs(APK)
    with open(base_cpio, "rb") as f:
        run("cpio", "-idm", cwd=ROOT, stdin=f)

    # Unpack every cached package into one sysroot used for file lookup and
    # helper compilation.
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

    # BusyBox and applets.
    busybox = os.path.join(APK, "bin/busybox")
    copy_file(busybox, os.path.join(ROOT, "bin/busybox"))
    copy_file(busybox, os.path.join(ROOT, "bin/sh"))
    for applet in (
        "ls cat echo pwd mkdir rmdir rm cp mv ln mount ps grep sed awk find date "
        "uname whoami id env true false sleep test sh kill chmod chown"
    ).split():
        dst = os.path.join(ROOT, "bin", applet)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        if os.path.lexists(dst):
            os.unlink(dst)
        os.symlink("busybox", dst)

    bins = []
    for name in ("Xorg", "xterm", "xeyes", "xev", "xsetroot"):
        src = os.path.join(APK, "usr/bin", name)
        copy_file(src, os.path.join(ROOT, "usr/bin", name))
        bins.append(src)
    src = os.path.join(APK, "usr/bin/xkbcomp")
    copy_file(src, os.path.join(ROOT, "usr/bin/xkbcomp.real"))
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
    build_helpers()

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

    if shutil.which("mkfontdir"):
        for dirpath, _dirnames, filenames in os.walk(
            os.path.join(ROOT, "usr/share/fonts")
        ):
            if any(
                name.endswith((".pcf", ".pcf.gz", ".bdf", ".otf", ".ttf"))
                for name in filenames
            ):
                subprocess.run(
                    ["mkfontdir", dirpath],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

    os.makedirs(os.path.join(ROOT, "etc/X11"), exist_ok=True)
    with open(os.path.join(ROOT, "etc/X11/xorg.conf"), "w") as f:
        f.write(XORG_CONF)
    with open(os.path.join(ROOT, "etc/passwd"), "w") as f:
        f.write("root:x:0:0:root:/root:/bin/sh\n")
    with open(os.path.join(ROOT, "etc/group"), "w") as f:
        f.write("root:x:0:root\n")

    run(
        sys.executable,
        os.path.join(ROOT_DIR, "scripts", "mkinitramfs.py"),
        ROOT,
        INITRAMFS,
    )
    print("wrote", INITRAMFS)
    print("root size", subprocess.check_output(["du", "-sh", ROOT], text=True).strip())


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
    FontPath "/usr/share/fonts/cyrillic"
    FontPath "/usr/share/fonts/dejavu"
EndSection

Section "Module"
    Disable "glx"
    Disable "dri"
    Disable "dri2"
    Disable "dri3"
EndSection

Section "Device"
    Identifier "ramfb"
    Driver "fbdev"
    Option "fbdev" "/dev/fb0"
    Option "ShadowFB" "false"
EndSection

Section "Monitor"
    Identifier "monitor"
    HorizSync 31.5-48.5
    VertRefresh 50-70
    Modeline "1024x768" 65.00 1024 1048 1184 1344 768 771 777 806 -hsync -vsync
EndSection

Section "Screen"
    Identifier "screen"
    Device "ramfb"
    Monitor "monitor"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Modes "1024x768"
    EndSubSection
EndSection

Section "InputDevice"
    Identifier "keyboard"
    Driver "evdev"
    Option "Device" "/dev/event0"
    Option "GrabDevice" "true"
EndSection

Section "InputDevice"
    Identifier "tablet"
    Driver "evdev"
    Option "Device" "/dev/event1"
    Option "GrabDevice" "true"
    Option "Mode" "Absolute"
EndSection

Section "ServerLayout"
    Identifier "layout"
    Screen "screen"
    InputDevice "keyboard" "CoreKeyboard"
    InputDevice "tablet" "CorePointer"
EndSection
"""


if __name__ == "__main__":
    main()
