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


WINDOW_XPM = """/* XPM */
static char *canq[] = {
"1 1 1 1",
"a c #808080",
"a"
};
"""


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
    shrink_window_theme(root)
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
    desktop_cfg = os.path.join(
        root, "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfdesktop.xml"
    )
    os.makedirs(os.path.dirname(desktop_cfg), exist_ok=True)
    with open(desktop_cfg, "w") as f:
        f.write(XFDESKTOP_XML)

    # The initramfs VFS keeps only directories that contain a file.
    for rel in (
        "run/dbus",
        "var/cache/fontconfig",
        "tmp/home/.config",
        "tmp/home/.cache",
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
