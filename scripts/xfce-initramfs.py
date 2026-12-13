#!/usr/bin/env python3
"""Assemble a Canq initramfs with Xorg, D-Bus, GTK3 and XFCE.

The build starts from scripts/gtk-initramfs.py (which already carries Xorg,
D-Bus, GLib, GTK and the glycin loaders), unpacks the XFCE packages from
/tmp/opencode/xfce-apks on top and writes an XFCE session rcS.

Populate the caches with scripts/fetch-xorg.sh, scripts/fetch-gtk.sh and
scripts/fetch-xfce.sh, or point CANQ_*_APKS at other package directories.
"""
import importlib.util
import os
import re
import shutil
import subprocess
import sys

ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK = os.environ.get("CANQ_XFCE_WORK", "/tmp/opencode/canq-xfce")
INITRAMFS = os.environ.get(
    "CANQ_XFCE_INITRAMFS", os.path.join(WORK, "initramfs.cpio")
)
BASE_WORK = os.path.join(WORK, "gtk-base")
XFCE_APK_DIR = os.environ.get("CANQ_XFCE_APKS", "/tmp/opencode/xfce-apks")
CLANG_APK_DIR = os.environ.get("CANQ_XFCE_CLANG_APKS", "/tmp/opencode/clang-apks")

PANEL_XML = r"""<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfce4-panel" version="1.0">
  <property name="configver" type="int" value="2"/>
  <property name="panels" type="array">
    <value type="int" value="1"/>
    <property name="panel-1" type="empty">
      <property name="position" type="string" value="p=6;x=0;y=0"/>
      <property name="length" type="uint" value="100"/>
      <property name="position-locked" type="bool" value="true"/>
      <property name="size" type="uint" value="30"/>
      <property name="plugin-ids" type="array">
        <value type="int" value="1"/>
        <value type="int" value="2"/>
        <value type="int" value="3"/>
      </property>
    </property>
  </property>
  <property name="plugins" type="empty">
    <property name="plugin-1" type="string" value="applicationsmenu">
      <property name="show-button-title" type="bool" value="true"/>
      <property name="button-title" type="string" value="Applications"/>
      <property name="button-icon" type="string" value=""/>
    </property>
    <property name="plugin-2" type="string" value="separator">
      <property name="expand" type="bool" value="true"/>
    </property>
    <property name="plugin-3" type="string" value="clock"/>
  </property>
</channel>
"""

XFDESKTOP_XML = r"""<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfdesktop" version="1.0">
  <property name="desktop-icons" type="empty">
    <property name="file-icons" type="empty">
      <property name="show-home" type="bool" value="false"/>
      <property name="show-filesystem" type="bool" value="false"/>
      <property name="show-trash" type="bool" value="false"/>
    </property>
  </property>
</channel>
"""

XFWM4_XML = r"""<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfwm4" version="1.0">
  <property name="general" type="empty">
    <!-- Software compositing on ramfb leaves stale tiles behind moved
         windows.  The session uses plain X11 drawing instead. -->
    <property name="use_compositing" type="bool" value="false"/>
  </property>
</channel>
"""

RCS = os.path.join(ROOT_DIR, "scripts", "xfce-rcS.sh")


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def load_gtk_builder():
    os.environ["CANQ_GTK_WORK"] = BASE_WORK
    os.environ["CANQ_GTK_INITRAMFS"] = os.path.join(BASE_WORK, "initramfs.cpio")
    spec = importlib.util.spec_from_file_location(
        "gtk_initramfs", os.path.join(ROOT_DIR, "scripts", "gtk-initramfs.py")
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def is_elf(path):
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"\x7fELF"
    except OSError:
        return False


def unpack_clang(root):
    """Add the guest clang/lld toolchain and the pthread sample.

    The package set is scripts/fetch-clang.sh's riscv64 cache.  BusyBox is
    skipped so the desktop shell and its applet links stay untouched.
    """
    if not os.environ.get("CANQ_XFCE_CLANG"):
        return
    if not os.path.isdir(CLANG_APK_DIR):
        raise SystemExit(f"clang APK cache not found: {CLANG_APK_DIR}")
    for name in sorted(os.listdir(CLANG_APK_DIR)):
        if not name.endswith(".apk") or name.startswith("busybox-"):
            continue
        run(
            "tar",
            "xzf",
            os.path.join(CLANG_APK_DIR, name),
            "-C",
            root,
            stderr=subprocess.DEVNULL,
        )
    # Symlinks live under /usr/lib, so this target is relative to it.
    resource = "llvm23/lib/clang/23"
    builtins = (
        f"{resource}/lib/riscv64-alpine-linux-musl/"
        "libclang_rt.builtins-riscv64.a"
    )
    crtbegin = (
        f"{resource}/lib/riscv64-alpine-linux-musl/clang_rt.crtbegin-riscv64.o"
    )
    crtend = f"{resource}/lib/riscv64-alpine-linux-musl/clang_rt.crtend-riscv64.o"
    links = {
        "usr/bin/ld": "ld.lld",
        "usr/bin/cc": "clang",
        "usr/lib/libgcc_s.so": "libgcc_s.so.1",
        "usr/lib/libgcc.a": builtins,
        "usr/lib/libm.so": "libc.so",
        "usr/lib/libpthread.so": "libc.so",
        "usr/lib/libdl.so": "libc.so",
        "usr/lib/librt.so": "libc.so",
        "usr/lib/crtbegin.o": crtbegin,
        "usr/lib/crtbeginS.o": crtbegin,
        "usr/lib/crtend.o": crtend,
        "usr/lib/crtendS.o": crtend,
    }
    for name, target in links.items():
        path = os.path.join(root, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if os.path.lexists(path) and (name == "usr/bin/ld" or os.path.islink(path)):
            os.unlink(path)
        if not os.path.lexists(path):
            os.symlink(target, path)
    # The shell's PATH only contains /bin, and the initramfs writer drops
    # symlinks that point outside the root, so install real copies.
    for name, source in (
        ("clang", "usr/bin/clang"),
        ("ld", "usr/bin/ld.lld"),
        ("ld.lld", "usr/bin/ld.lld"),
    ):
        dest = os.path.join(root, "bin", name)
        shutil.copyfile(os.path.join(root, source), dest)
        os.chmod(dest, 0o755)
    # The initramfs writer resolves symlinks into full copies.  Drop the
    # aliases that would duplicate the large LLVM libraries or resource dir.
    for rel in (
        "usr/lib/libclang-cpp.so.23.1",
        "usr/lib/libLLVM-23.so",
        "usr/lib/llvm23/lib/libclang-cpp.so",
        "usr/lib/llvm23/lib/libLLVM-23.so",
        "usr/lib/llvm23/lib/libLLVM.so.23.1",
    ):
        path = os.path.join(root, rel)
        if os.path.islink(path):
            os.unlink(path)
    # Keep only the runtimes a normal link needs; the sanitizer archives
    # are large and the demo does not use them.
    target_lib = os.path.join(
        root, "usr/lib/llvm23/lib/clang/23/lib/riscv64-alpine-linux-musl"
    )
    keep = {
        "libclang_rt.builtins-riscv64.a",
        "clang_rt.crtbegin-riscv64.o",
        "clang_rt.crtend-riscv64.o",
    }
    if os.path.isdir(target_lib):
        for name in os.listdir(target_lib):
            if name not in keep:
                os.unlink(os.path.join(target_lib, name))
    # The driver's default resource dir is /usr/lib/clang/23, but the
    # initramfs writer does not expand directory symlinks; materialize it.
    src = os.path.join(root, "usr/lib/llvm23/lib/clang/23")
    dst = os.path.join(root, "usr/lib/clang/23")
    if os.path.islink(dst):
        os.unlink(dst)
    if not os.path.exists(dst):
        shutil.copytree(src, dst, symlinks=False)
    # The driver spawns -cc1 with hundreds of -target-feature arguments,
    # which exceeds the kernel's exec argument limit.  Run cc1 in-process.
    cfg = os.path.join(root, "etc/clang23/riscv64-alpine-linux-musl.cfg")
    if os.path.exists(cfg):
        with open(cfg) as f:
            options = f.read()
        if "-fintegrated-cc1" not in options:
            with open(cfg, "a") as f:
                f.write("-fintegrated-cc1\n")
    sample_dir = os.path.join(root, "root")
    os.makedirs(sample_dir, exist_ok=True)
    shutil.copyfile(
        os.path.join(ROOT_DIR, "scripts", "pingpong.c"),
        os.path.join(sample_dir, "pingpong.c"),
    )
    fallback = os.path.join(sample_dir, "build-pingpong.sh")
    with open(fallback, "w") as f:
        # The kernel's exec argv limit is 64 entries and the clang driver's
        # integrated compile avoids spawning -cc1 with hundreds of feature
        # flags.  A separate link-only driver invocation is below the limit.
        f.write(
            "#!/bin/sh\n"
            "set -e\n"
            "clang -fintegrated-cc1 -c /root/pingpong.c -o /tmp/pingpong.o\n"
            "clang -pthread /tmp/pingpong.o -o /tmp/pingpong\n"
            "exec /tmp/pingpong\n"
        )
    os.chmod(fallback, 0o755)


def unpack_xfce(sysroot, root):
    if not os.path.isdir(XFCE_APK_DIR):
        raise SystemExit(f"XFCE APK cache not found: {XFCE_APK_DIR}")
    for name in sorted(os.listdir(XFCE_APK_DIR)):
        if not name.endswith(".apk"):
            continue
        archive = os.path.join(XFCE_APK_DIR, name)
        for dest in (sysroot, root):
            run(
                "tar",
                "xzf",
                archive,
                "-C",
                dest,
                stderr=subprocess.DEVNULL,
            )


SYSTEM_DBUS_CONF = r"""<!DOCTYPE busconfig PUBLIC
 "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <user>root</user>
  <listen>unix:path=/run/dbus/system_bus_socket</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow user="*"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
    <allow send_type="signal"/>
    <allow receive_type="method_call"/>
    <allow receive_type="method_return"/>
    <allow receive_type="error"/>
    <allow receive_type="signal"/>
  </policy>
</busconfig>
"""

SESSION_DBUS_CONF = r"""<!DOCTYPE busconfig PUBLIC
 "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <servicedir>/usr/share/dbus-1/services</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"""

# The GVfs and Tumbler packages carry backends for remote mounts, video,
# PDF and e-book thumbnails.  Pulling those into the image would add a
# GStreamer/Poppler/WebKit stack, so keep only the local daemons and the
# gdk-pixbuf-backed thumbnailer plugins.
GVFS_KEEP_DAEMONS = ("gvfsd", "gvfsd-trash", "gvfsd-metadata")
GVFS_KEEP_SERVICES = ("org.gtk.vfs.Daemon.service", "org.gtk.vfs.Metadata.service")
GVFS_KEEP_MOUNTS = ("trash.mount",)
TUMBLER_KEEP_PLUGINS = (
    "tumbler-pixbuf-thumbnailer.so",
    "tumbler-desktop-thumbnailer.so",
    "tumbler-font-thumbnailer.so",
)

WINDOW_XPM = """/* XPM */
static char *canq[] = {
"1 1 1 1",
"a c #808080",
"a"
};
"""


def prune_desktop_services(root):
    """Drop optional GVfs/Tumbler backends that need large dependencies."""
    gvfs_exec = os.path.join(root, "usr/libexec/gvfs")
    if os.path.isdir(gvfs_exec):
        for name in os.listdir(gvfs_exec):
            if name not in GVFS_KEEP_DAEMONS:
                path = os.path.join(gvfs_exec, name)
                if os.path.isdir(path):
                    shutil.rmtree(path)
                else:
                    os.remove(path)

    gvfs_services = os.path.join(root, "usr/share/dbus-1/services")
    if os.path.isdir(gvfs_services):
        for name in os.listdir(gvfs_services):
            if name.startswith("org.gtk.vfs.") and name not in GVFS_KEEP_SERVICES:
                os.remove(os.path.join(gvfs_services, name))

    gvfs_mounts = os.path.join(root, "usr/share/gvfs/mounts")
    if os.path.isdir(gvfs_mounts):
        for name in os.listdir(gvfs_mounts):
            if name not in GVFS_KEEP_MOUNTS:
                os.remove(os.path.join(gvfs_mounts, name))

    monitors = os.path.join(root, "usr/share/gvfs/remote-volume-monitors")
    if os.path.isdir(monitors):
        shutil.rmtree(monitors)

    remote_module = os.path.join(
        root, "usr/lib/gio/modules/libgioremote-volume-monitor.so"
    )
    if os.path.isfile(remote_module):
        os.remove(remote_module)

    tumbler_plugins = os.path.join(root, "usr/lib/tumbler-1/plugins")
    if os.path.isdir(tumbler_plugins):
        for name in os.listdir(tumbler_plugins):
            path = os.path.join(tumbler_plugins, name)
            if os.path.isdir(path):
                continue
            # The cache plugins live in a subdirectory and are kept.
            if name not in TUMBLER_KEEP_PLUGINS:
                os.remove(path)


def shrink_window_theme(root):
    """Replace xfwm4 button images with a 1x1 placeholder.

    xfwm4 decodes each button through glycin, which starts one loader process
    per image.  Under emulation that delays the window manager by minutes, so
    the smoke image uses flat decorations.  Drop this once glycin reuses or
    caches loader processes.
    """
    themes = os.path.join(root, "usr/share/themes")
    if not os.path.isdir(themes):
        return
    for dirpath, _dirnames, filenames in os.walk(themes):
        if os.path.basename(dirpath) != "xfwm4":
            continue
        for name in filenames:
            if name.endswith(".xpm"):
                with open(os.path.join(dirpath, name), "w") as f:
                    f.write(WINDOW_XPM)


def build_wnck_shim(gtk, root):
    """Compile the libwnck default-icon fallback shim."""
    clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
    if clang is None:
        raise SystemExit("clang not found; set CANQ_CLANG")
    libs = [
        gtk.find_lib("libgdk_pixbuf-2.0.so.0"),
        gtk.find_lib("libgobject-2.0.so.0"),
        gtk.find_lib("libglib-2.0.so.0"),
    ]
    if any(lib is None for lib in libs):
        raise SystemExit("gdk-pixbuf libraries missing from the APK cache")
    out = os.path.join(root, "usr/lib", "libwnck-shim.so")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    run(
        clang,
        "--target=riscv64-linux-musl",
        f"--sysroot={gtk.APK}",
        "-fuse-ld=lld",
        "-fPIC",
        "-shared",
        "-nostartfiles",
        "-nodefaultlibs",
        "-O2",
        "-o",
        out,
        os.path.join(ROOT_DIR, "scripts", "xorg-helpers", "wnck-shim.c"),
        *libs,
        "-lc",
        "-Wl,-soname,libwnck-shim.so",
        "-Wl,--strip-debug",
    )


def main():
    gtk = load_gtk_builder()
    gtk.main()
    root = gtk.ROOT

    unpack_xfce(gtk.APK, root)
    prune_desktop_services(root)
    shrink_window_theme(root)

    system_dbus = os.path.join(root, "etc/dbus-1/canq-system.conf")
    os.makedirs(os.path.dirname(system_dbus), exist_ok=True)
    with open(system_dbus, "w") as f:
        f.write(SYSTEM_DBUS_CONF)
    session_dbus = os.path.join(root, "etc/dbus-1/canq-session.conf")
    with open(session_dbus, "w") as f:
        f.write(SESSION_DBUS_CONF)
    build_wnck_shim(gtk, root)
    shutil.copyfile(
        os.path.join(
            root,
            "usr/share/icons/Adwaita/16x16/mimetypes/application-x-executable.png",
        ),
        os.path.join(root, "usr/share/canq-icon.png"),
    )
    # libelogind is dlopen()ed by libxfce4util; the closure walk does not
    # always see its libcap dependency.
    libcap = gtk.find_lib("libcap.so.2")
    if libcap is not None:
        gtk.copy_file(libcap, os.path.join(root, "usr/lib/libcap.so.2"))
    # XFCE plugins and helpers are dlopen()ed, so walk every ELF file that
    # landed in the root and pull its DT_NEEDED closure from the merged
    # sysroot.  This also covers libraries the GTK helper list never used.
    elf_paths = []
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            path = os.path.join(dirpath, name)
            if os.path.isfile(path) and is_elf(path):
                elf_paths.append(path)
    gtk.copy_closure(elf_paths)

    # XFCE adds GSettings schemas, MIME types and icons; regenerate the
    # caches that gtk-initramfs.py built before these files existed.
    if shutil.which("glib-compile-schemas"):
        subprocess.run(
            [
                "glib-compile-schemas",
                os.path.join(root, "usr/share/glib-2.0/schemas"),
            ],
            check=True,
        )
    if shutil.which("update-mime-database"):
        subprocess.run(
            ["update-mime-database", os.path.join(root, "usr/share/mime")],
            check=True,
        )
    if shutil.which("gtk-update-icon-cache"):
        for theme in ("Adwaita", "hicolor"):
            path = os.path.join(root, "usr/share/icons", theme)
            if os.path.isdir(path):
                subprocess.run(
                    ["gtk-update-icon-cache", "-f", "-q", "-t", path],
                    check=False,
                )

    # A minimal panel (clock + separator) avoids the long icon-theme load
    # that the stock applications menu and launchers trigger through glycin.
    panel_cfg = os.path.join(
        root, "etc/xdg/xfce4/panel/default.xml"
    )
    os.makedirs(os.path.dirname(panel_cfg), exist_ok=True)
    with open(panel_cfg, "w") as f:
        f.write(PANEL_XML)
    # Text-only menus keep the applications menu from decoding an icon for
    # every entry through glycin while it opens.
    gtk_cfg = os.path.join(root, "etc/gtk-3.0/settings.ini")
    os.makedirs(os.path.dirname(gtk_cfg), exist_ok=True)
    with open(gtk_cfg, "w") as f:
        f.write("[Settings]\ngtk-menu-images=false\ngtk-button-images=false\n")
    # xfsettingsd publishes its own XSettings values and overrides the GTK
    # settings.ini above.  With MenuImages/ButtonImages left at their packaged
    # defaults, every menu item asks glycin for an icon; under emulation that
    # stalls the applications menu and newly started clients.  Keep both
    # image options off in the xsettings channel as well.
    xsettings = os.path.join(
        root, "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml"
    )
    if os.path.isfile(xsettings):
        with open(xsettings) as f:
            data = f.read()
        data = re.sub(
            r'(<property name="MenuImages" type="bool" value=")true(")',
            r"\1false\2",
            data,
        )
        data = re.sub(
            r'(<property name="ButtonImages" type="bool" value=")true(")',
            r"\1false\2",
            data,
        )
        with open(xsettings, "w") as f:
            f.write(data)
    desktop_cfg = os.path.join(
        root, "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfdesktop.xml"
    )
    os.makedirs(os.path.dirname(desktop_cfg), exist_ok=True)
    with open(desktop_cfg, "w") as f:
        f.write(XFDESKTOP_XML)
    wm_cfg = os.path.join(
        root, "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml"
    )
    os.makedirs(os.path.dirname(wm_cfg), exist_ok=True)
    with open(wm_cfg, "w") as f:
        f.write(XFWM4_XML)

    # The initramfs VFS keeps only directories that contain a file.
    for rel in (
        "run/dbus",
        "var/cache/fontconfig",
        "tmp/home/.config",
        "tmp/home/.cache",
        "tmp/home/Desktop",
        "tmp/run",
    ):
        path = os.path.join(root, rel)
        os.makedirs(path, exist_ok=True)
        keep = os.path.join(path, ".keep")
        if not os.path.isfile(keep):
            with open(keep, "w") as f:
                f.write("")

    rcs = os.environ.get("CANQ_XFCE_RCS")
    if rcs:
        shutil.copyfile(rcs, os.path.join(root, "etc", "rcS"))
        os.chmod(os.path.join(root, "etc", "rcS"), 0o755)
    else:
        shutil.copyfile(RCS, os.path.join(root, "etc", "rcS"))
        os.chmod(os.path.join(root, "etc", "rcS"), 0o755)

    watchdog = os.path.join(ROOT_DIR, "scripts", "xfce-wm-watchdog.sh")
    shutil.copyfile(watchdog, os.path.join(root, "etc", "xfce-wm-watchdog.sh"))
    os.chmod(os.path.join(root, "etc", "xfce-wm-watchdog.sh"), 0o755)

    unpack_clang(root)

    run(
        sys.executable,
        os.path.join(ROOT_DIR, "scripts", "mkinitramfs.py"),
        root,
        INITRAMFS,
    )
    print("wrote", INITRAMFS)
    print("root size", subprocess.check_output(["du", "-sh", root], text=True).strip())


if __name__ == "__main__":
    main()
