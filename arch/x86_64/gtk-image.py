#!/usr/bin/env python3
"""Assemble a Canq initramfs with Xorg, D-Bus, GLib and a GTK3 demo.

The default package directories are target/xorg-apks and target/gtk-apks;
populate them with scripts/fetch-xorg.sh, fetch-apks.sh and the package
lists in this directory, or point the CANQ_*_APKS variables at other
caches.  target/legacy-apks overlays the native gdk-pixbuf build used by the
desktop images.
"""
import glob
import os
import re
import shutil
import subprocess
import sys

ROOT_DIR = os.path.dirname(os.path.abspath(__file__))
WORK = os.environ.get("CANQ_GTK_WORK", "/build/non-tmp/opencode/canq-gtk-x86_64")
INITRAMFS = os.environ.get(
    "CANQ_GTK_INITRAMFS", os.path.join(ROOT_DIR, "target", "gtk-initramfs.cpio")
)
XORG_APK_DIR = os.environ.get(
    "CANQ_XORG_APKS", os.path.join(ROOT_DIR, "target", "xorg-apks")
)
GTK_APK_DIR = os.environ.get(
    "CANQ_GTK_APKS", os.path.join(ROOT_DIR, "target", "gtk-apks")
)
LEGACY_APK_DIR = os.environ.get(
    "CANQ_LEGACY_APKS", os.path.join(ROOT_DIR, "target", "legacy-apks")
)
ROOT = os.path.join(WORK, "root")
APK = os.path.join(WORK, "apk")
HELPERS = os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "xorg-helpers")
DESKTOP_INIT = os.path.join(
    ROOT_DIR,
    "desktop",
    "target",
    "x86_64-unknown-linux-gnu",
    "release",
    "canq-desktop-init",
)
DEFAULT_RCS = os.path.join(ROOT_DIR, "gtk-rcS.sh")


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
    for base in ("usr/lib", "usr/lib/gvfs", "lib"):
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
        ("xplace.c", "xplace"),
        ("xlist.c", "xlist"),
        ("xviewable.c", "xviewable"),
        ("xrootprop.c", "xrootprop"),
    ):
        out = os.path.join(ROOT, "bin", binary)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        run(
            clang,
            "--target=x86_64-linux-musl",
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
            "-Wl,-dynamic-linker,/lib/ld-musl-x86_64.so.1",
            "-Wl,--strip-debug",
        )


def build_ps_helper():
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    for source, binary in (
        ("canq-ps.c", "canq-ps"),
        ("sigchld-check.c", "sigchld-check"),
        ("block-check.c", "block-check"),
    ):
        out = os.path.join(ROOT, "bin", binary)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        run(
            clang,
            "--target=x86_64-linux-musl",
            "-nostdlib",
            "-static",
            "-no-pie",
            "-fno-stack-protector",
            "-fno-builtin",
            "-O2",
            "-o",
            out,
            os.path.join(ROOT_DIR, "helpers", source),
            "-Wl,-e,_start",
            "-Wl,--build-id=none",
        )


def build_trace_helper():
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    out = os.path.join(ROOT, "bin", "canq-trace")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    run(
        clang,
        "--target=x86_64-linux-musl",
        "-nostdlib",
        "-static",
        "-no-pie",
        "-fno-stack-protector",
        "-O2",
        "-o",
        out,
        os.path.join(ROOT_DIR, "helpers", "canq-trace.c"),
        "-Wl,-e,_start",
        "-Wl,--build-id=none",
    )


def build_gtk_helper():
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    scrt = os.path.join(APK, "usr/lib/Scrt1.o")
    libs = [
        find_lib("libgtk-3.so.0"),
        find_lib("libgobject-2.0.so.0"),
        find_lib("libglib-2.0.so.0"),
    ]
    if not os.path.isfile(scrt) or any(lib is None for lib in libs):
        raise SystemExit("GTK development libraries missing from the APK cache")
    out = os.path.join(ROOT, "bin", "gtk-window")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    run(
        clang,
        "--target=x86_64-linux-musl",
        f"--sysroot={APK}",
        "-fuse-ld=lld",
        "-O2",
        "-pie",
        "-nostartfiles",
        "-nodefaultlibs",
        "-o",
        out,
        scrt,
        os.path.join(HELPERS, "gtk-window.c"),
        *libs,
        "-lc",
        "-Wl,-dynamic-linker,/lib/ld-musl-x86_64.so.1",
        "-Wl,--strip-debug",
    )


def build_compat_shim():
    """Compile the gdk-pixbuf helper shims used with the legacy library."""
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    libs = [
        find_lib("libgdk_pixbuf-2.0.so.0"),
        find_lib("libgobject-2.0.so.0"),
        find_lib("libglib-2.0.so.0"),
    ]
    if any(lib is None for lib in libs):
        raise SystemExit("gdk-pixbuf libraries missing from the APK cache")
    out = os.path.join(ROOT, "usr/lib", "libgdkpixbuf-shim.so")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    run(
        clang,
        "--target=x86_64-linux-musl",
        f"--sysroot={APK}",
        "-fuse-ld=lld",
        "-fPIC",
        "-shared",
        "-nostartfiles",
        "-nodefaultlibs",
        "-fno-stack-protector",
        "-O2",
        "-o",
        out,
        os.path.join(ROOT_DIR, "helpers", "gdkpixbuf-compat.c"),
        *libs,
        "-lc",
        "-Wl,-soname,libgdkpixbuf-shim.so",
        "-Wl,--strip-debug",
    )


def main():
    apk_dirs = [XORG_APK_DIR, GTK_APK_DIR]
    if os.path.isdir(LEGACY_APK_DIR):
        # Extracted last so the native gdk-pixbuf/JPEG build replaces the
        # glycin-backed one from edge.
        apk_dirs.append(LEGACY_APK_DIR)
    for directory in apk_dirs:
        if not os.path.isdir(directory):
            raise SystemExit(f"APK cache not found: {directory}")
    base_cpio = os.path.join(ROOT_DIR, "target", "user", "initramfs.cpio")
    if not os.path.isfile(base_cpio):
        raise SystemExit("base initramfs not found; run ./build.sh")
    if os.path.exists(WORK):
        shutil.rmtree(WORK)
    os.makedirs(ROOT)
    os.makedirs(APK)
    with open(base_cpio, "rb") as f:
        run("cpio", "-idm", cwd=ROOT, stdin=f)

    # Unpack every cached package into one sysroot used for file lookup and
    # helper compilation.
    for directory in apk_dirs:
        for name in sorted(os.listdir(directory)):
            if not name.endswith(".apk"):
                continue
            run(
                "tar",
                "xzf",
                os.path.join(directory, name),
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
    # gdk-pixbuf delegates all image decoding to glycin, which runs these
    # helpers as separate processes.
    for name in ("glycin-image-rs", "glycin-svg"):
        src = os.path.join(APK, "usr/libexec/glycin-loaders/2+", name)
        if os.path.isfile(src):
            copy_file(src, os.path.join(ROOT, "usr/libexec/glycin-loaders/2+", name))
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

    # GTK and D-Bus applications.
    for name in (
        "gtk3-demo",
        "gtk3-demo-application",
        "gtk3-widget-factory",
        "gdk-pixbuf-pixdata",
        "dbus-daemon",
        "dbus-send",
        "dbus-run-session",
        "gdbus",
    ):
        src = os.path.join(APK, "usr/bin", name)
        copy_file(src, os.path.join(ROOT, "usr/bin", name))
        bins.append(src)

    copy_closure(bins)
    build_helpers()
    build_ps_helper()
    build_trace_helper()
    build_gtk_helper()

    copy_tree(os.path.join(APK, "etc/terminfo"), os.path.join(ROOT, "etc/terminfo"))
    copy_tree(
        os.path.join(APK, "usr/share/X11/xkb"),
        os.path.join(ROOT, "usr/share/X11/xkb"),
    )
    # Only ship fonts GTK needs.  Fontconfig probes every file in every font
    # directory (and several macOS resource-fork aliases), which is very slow
    # in the emulated guest.  The bitmap X11 fonts are not needed for an Xft
    # application; keep only the cursor font for the X server.
    copy_tree(
        os.path.join(APK, "usr/share/fonts/dejavu"),
        os.path.join(ROOT, "usr/share/fonts/dejavu"),
    )
    os.makedirs(os.path.join(ROOT, "usr/share/fonts/misc"), exist_ok=True)
    for name in ("cursor.pcf.gz", "fonts.alias"):
        src = os.path.join(APK, "usr/share/fonts/misc", name)
        if os.path.isfile(src):
            copy_file(src, os.path.join(ROOT, "usr/share/fonts/misc", name))
    copy_tree(os.path.join(APK, "etc/fonts"), os.path.join(ROOT, "etc/fonts"))
    copy_tree(
        os.path.join(APK, "usr/share/fontconfig"),
        os.path.join(ROOT, "usr/share/fontconfig"),
    )

    # GTK, GIO, icon and D-Bus runtime data.
    for rel in (
        "etc/dbus-1",
        "usr/lib/gtk-3.0",
        "usr/lib/gdk-pixbuf-2.0",
        "usr/lib/gio",
        "usr/share/glib-2.0",
        "usr/share/glycin-loaders",
        "usr/share/icons",
        "usr/share/mime",
        "usr/share/dbus-1",
        "usr/share/gtk-3.0",
        "usr/share/applications",
    ):
        copy_tree(os.path.join(APK, rel), os.path.join(ROOT, rel))

    # copy_tree() only copies files; D-Bus and GIO expect these directories
    # to exist even when the package ships no files in them.
    dbus_dirs = (
        "etc/dbus-1/session.d",
        "etc/dbus-1/system.d",
        "usr/share/dbus-1/session.d",
        "usr/share/dbus-1/system.d",
    )
    for rel in (
        *dbus_dirs,
        "usr/share/dbus-1/services",
        "usr/share/dbus-1/system-services",
        "usr/lib/gio/modules",
        "usr/lib/gtk-3.0/3.0.0/immodules",
        "usr/lib/gtk-3.0/3.0.0/printbackends",
        "var/cache/fontconfig",
        "tmp/fontconfig",
    ):
        os.makedirs(os.path.join(ROOT, rel), exist_ok=True)
        # Canq's initramfs VFS only keeps directories that contain a file.
        if rel not in dbus_dirs:
            with open(os.path.join(ROOT, rel, ".keep"), "w") as f:
                f.write("")
    for rel in dbus_dirs:
        with open(os.path.join(ROOT, rel, "empty.conf"), "w") as f:
            f.write('<?xml version="1.0"?>\n<busconfig></busconfig>\n')

    # Generate the caches normally produced by Alpine's package triggers.
    if shutil.which("glib-compile-schemas"):
        subprocess.run(
            ["glib-compile-schemas", os.path.join(ROOT, "usr/share/glib-2.0/schemas")],
            check=True,
        )
    if shutil.which("update-mime-database"):
        subprocess.run(
            ["update-mime-database", os.path.join(ROOT, "usr/share/mime")],
            check=True,
        )
    if shutil.which("gtk-update-icon-cache"):
        for theme in ("Adwaita", "hicolor"):
            path = os.path.join(ROOT, "usr/share/icons", theme)
            if os.path.isdir(path):
                subprocess.run(
                    ["gtk-update-icon-cache", "-f", "-q", "-t", path],
                    check=False,
                )
    xpm = os.path.join(
        ROOT,
        "usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-xpm.so",
    )
    if os.path.isfile(xpm):
        with open(
            os.path.join(ROOT, "usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"),
            "w",
        ) as f:
            f.write(
                '"%s"\n'
                '"xpm" 4 "gdk-pixbuf" "XPM" "LGPL"\n'
                '"image/x-xpixmap" ""\n'
                '"xpm" ""\n'
                '"/* XPM */" "" 100\n'
                % "/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-xpm.so"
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

    rcs = os.environ.get("CANQ_GTK_RCS", DEFAULT_RCS)
    if rcs and os.path.isfile(rcs):
        copy_file(rcs, os.path.join(ROOT, "etc/rcS"), mode=0o755)
    if not os.path.isfile(DESKTOP_INIT):
        raise SystemExit("desktop init not built; run cargo in arch/x86_64/desktop")
    copy_file(DESKTOP_INIT, os.path.join(ROOT, "init"))
    with open(os.path.join(ROOT, "desktop"), "w") as f:
        f.write("desktop\n")

    os.makedirs(os.path.join(ROOT, "etc/X11"), exist_ok=True)
    with open(os.path.join(ROOT, "etc/X11/xorg.conf"), "w") as f:
        f.write(XORG_CONF)
    with open(os.path.join(ROOT, "etc/passwd"), "w") as f:
        f.write("root:x:0:0:root:/root:/bin/sh\n")
    with open(os.path.join(ROOT, "etc/group"), "w") as f:
        f.write("root:x:0:root\n")
    with open(os.path.join(ROOT, "etc/hosts"), "w") as f:
        f.write("127.0.0.1 localhost\n")
    with open(os.path.join(ROOT, "etc/nsswitch.conf"), "w") as f:
        f.write("hosts: files\n")
    machine_id = "0123456789abcdef0123456789abcdef\n"
    for rel in ("etc/machine-id", "var/lib/dbus/machine-id"):
        path = os.path.join(ROOT, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(machine_id)
    os.makedirs(os.path.join(ROOT, "run/dbus"), exist_ok=True)

    build_compat_shim()

    run(
        sys.executable,
        os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "mkinitramfs.py"),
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
    HorizSync 31.5-100.0
    VertRefresh 50.0-90.0
    Modeline "1280x800" 83.50 1280 1352 1480 1680 800 803 809 831 -hsync +vsync
EndSection

Section "Screen"
    Identifier "screen"
    Device "ramfb"
    Monitor "monitor"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Modes "1280x800"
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
