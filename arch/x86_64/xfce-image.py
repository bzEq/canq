#!/usr/bin/env python3
"""Assemble a Canq initramfs with Xorg, D-Bus, GTK3 and XFCE.

The build starts from gtk-image.py (Xorg, D-Bus, GLib and GTK), unpacks the
XFCE packages on top and writes the direct-start XFCE session rcS.

Populate target/{xorg,gtk,legacy,xfce}-apks with fetch-apks.sh and the
package lists in this directory, or point the CANQ_*_APKS variables at other
package directories.
"""
import importlib.util
import os
import re
import shutil
import subprocess
import sys

ROOT_DIR = os.path.dirname(os.path.abspath(__file__))
WORK = os.environ.get("CANQ_XFCE_WORK", "/build/non-tmp/opencode/canq-xfce-x86_64")
INITRAMFS = os.environ.get(
    "CANQ_XFCE_INITRAMFS", os.path.join(ROOT_DIR, "target", "xfce-initramfs.cpio")
)
BASE_WORK = os.path.join(WORK, "gtk-base")
XFCE_APK_DIR = os.environ.get(
    "CANQ_XFCE_APKS", os.path.join(ROOT_DIR, "target", "xfce-apks")
)
CLANG_APK_DIR = os.environ.get(
    "CANQ_XFCE_CLANG_APKS", os.path.join(ROOT_DIR, "target", "xfce-clang-apks")
)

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
      <property name="background-style" type="uint" value="1"/>
      <property name="background-rgba" type="array">
        <value type="double" value="0.12"/>
        <value type="double" value="0.25"/>
        <value type="double" value="0.38"/>
        <value type="double" value="1.0"/>
      </property>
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

RCS = os.path.join(ROOT_DIR, "xfce-rcS.sh")


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def load_gtk_builder():
    os.environ["CANQ_GTK_WORK"] = BASE_WORK
    os.environ["CANQ_GTK_INITRAMFS"] = os.path.join(BASE_WORK, "initramfs.cpio")
    spec = importlib.util.spec_from_file_location(
        "gtk_initramfs", os.path.join(ROOT_DIR, "gtk-image.py")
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


def unpack_apks(directory, sysroot, root):
    if not os.path.isdir(directory):
        raise SystemExit(f"APK cache not found: {directory}")
    for name in sorted(os.listdir(directory)):
        if not name.endswith(".apk"):
            continue
        archive = os.path.join(directory, name)
        for dest in (sysroot, root):
            run(
                "tar",
                "xzf",
                archive,
                "-C",
                dest,
                stderr=subprocess.DEVNULL,
            )


def unpack_clang(sysroot, root):
    if not os.environ.get("CANQ_XFCE_CLANG"):
        return
    unpack_apks(CLANG_APK_DIR, sysroot, root)
    for dest in (sysroot, root):
        links = {
            "usr/bin/cc": "clang",
            "usr/bin/ld": "ld.lld",
            "usr/lib/libgcc_s.so": "libgcc_s.so.1",
            # musl keeps the other libc interfaces in libc itself.
            "usr/lib/libm.so": "libc.so",
            "usr/lib/libpthread.so": "libc.so",
            "usr/lib/libdl.so": "libc.so",
            "usr/lib/librt.so": "libc.so",
        }
        # binutils ships a real /usr/bin/ld (a hardlink to ld.bfd); replace
        # it so clang uses lld by default.  ld.bfd stays available for
        # `clang -fuse-ld=bfd`.
        forced = {"usr/bin/ld"}
        for name, target in links.items():
            path = os.path.join(dest, name)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            if os.path.lexists(path) and (name in forced or os.path.islink(path)):
                os.unlink(path)
            if not os.path.lexists(path):
                os.symlink(target, path)
    sample = os.path.join(root, "root", "pingpong.c")
    os.makedirs(os.path.dirname(sample), exist_ok=True)
    with open(sample, "w") as f:
        f.write(
            "#include <pthread.h>\n"
            "#include <stdio.h>\n"
            "\n"
            "#define ROUNDS 10\n"
            "\n"
            "static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;\n"
            "static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;\n"
            "static int turn;\n"
            "\n"
            "static void *ping(void *arg) {\n"
            "    (void)arg;\n"
            "    for (int i = 0; i < ROUNDS; i++) {\n"
            "        pthread_mutex_lock(&mutex);\n"
            "        while (turn != 0) pthread_cond_wait(&cond, &mutex);\n"
            '        printf("ping %d\\n", i + 1);\n'
            "        turn = 1;\n"
            "        pthread_cond_signal(&cond);\n"
            "        pthread_mutex_unlock(&mutex);\n"
            "    }\n"
            "    return NULL;\n"
            "}\n"
            "\n"
            "static void *pong(void *arg) {\n"
            "    (void)arg;\n"
            "    for (int i = 0; i < ROUNDS; i++) {\n"
            "        pthread_mutex_lock(&mutex);\n"
            "        while (turn != 1) pthread_cond_wait(&cond, &mutex);\n"
            '        printf("pong %d\\n", i + 1);\n'
            "        turn = 0;\n"
            "        pthread_cond_signal(&cond);\n"
            "        pthread_mutex_unlock(&mutex);\n"
            "    }\n"
            "    return NULL;\n"
            "}\n"
            "\n"
            "int main(void) {\n"
            "    pthread_t a, b;\n"
            "    if (pthread_create(&a, NULL, ping, NULL) != 0) return 1;\n"
            "    if (pthread_create(&b, NULL, pong, NULL) != 0) return 1;\n"
            "    pthread_join(a, NULL);\n"
            "    pthread_join(b, NULL);\n"
            '    puts("ping-pong done");\n'
            "    return 0;\n"
            "}\n"
        )


def prune_clang(root):
    """Drop symlink aliases that would duplicate large LLVM libraries.

    The initramfs writer resolves symlinks and stores a full copy under every
    name, so four aliases of libLLVM alone would add ~700 MiB.
    """
    if not os.environ.get("CANQ_XFCE_CLANG"):
        return
    lib = os.path.join(root, "usr/lib")
    llvm = os.path.join(lib, "llvm23/lib")
    for path in (
        os.path.join(lib, "libLLVM-23.so"),
        os.path.join(llvm, "libLLVM.so.23.1"),
        os.path.join(llvm, "libLLVM-23.so"),
        os.path.join(lib, "libclang-cpp.so.23.1"),
        os.path.join(llvm, "libclang-cpp.so"),
    ):
        if os.path.islink(path):
            os.unlink(path)


def unpack_xfce(sysroot, root):
    unpack_apks(XFCE_APK_DIR, sysroot, root)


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
        "--target=x86_64-linux-musl",
        f"--sysroot={gtk.APK}",
        "-fuse-ld=lld",
        "-fPIC",
        "-shared",
        "-nostartfiles",
        "-nodefaultlibs",
        "-O2",
        "-o",
        out,
        os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "xorg-helpers", "wnck-shim.c"),
        os.path.join(ROOT_DIR, "helpers", "gdkpixbuf-compat.c"),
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
    unpack_clang(gtk.APK, root)
    # The bring-up kernel cannot make libICE authentication succeed yet, and
    # xfwm4 otherwise blocks forever retrying its session-manager handshake.
    # Launch it with session management disabled.
    wm = os.path.join(root, "usr/bin/xfwm4")
    wm_real = os.path.join(root, "usr/bin/xfwm4.real")
    if os.path.isfile(wm) and not os.path.exists(wm_real):
        os.rename(wm, wm_real)
        clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
        if clang is None:
            raise SystemExit("clang not found; set CANQ_CLANG")
        gtk.run(
            clang,
            "--target=x86_64-linux-musl",
            "-nostdlib",
            "-static",
            "-no-pie",
            "-fno-stack-protector",
            "-O2",
            "-DREAL_PATH=\"/usr/bin/xfwm4.real\"",
            "-DEXTRA_ARG=\"--sm-client-disable\"",
            "-o",
            wm,
            os.path.join(ROOT_DIR, "helpers", "exec-wrapper.c"),
            "-Wl,-e,_start",
            "-Wl,--build-id=none",
        )
    panel = os.path.join(root, "usr/bin/xfce4-panel")
    panel_real = os.path.join(root, "usr/bin/xfce4-panel.real")
    if os.path.isfile(panel) and not os.path.exists(panel_real):
        os.rename(panel, panel_real)
        clang = os.environ.get("CANQ_CLANG") or shutil.which("clang")
        gtk.run(
            clang,
            "--target=x86_64-linux-musl",
            "-nostdlib",
            "-static",
            "-no-pie",
            "-fno-stack-protector",
            "-O2",
            "-DREAL_PATH=\"/usr/bin/xfce4-panel.real\"",
            "-DEXTRA_ARG=\"--disable-wm-check\"",
            "-o",
            panel,
            os.path.join(ROOT_DIR, "helpers", "exec-wrapper.c"),
            "-Wl,-e,_start",
            "-Wl,--build-id=none",
        )
    prune_desktop_services(root)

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
    # The image ships the native gdk-pixbuf build without an SVG loader, so
    # keep only the PNG sizes and GTK never picks a scalable icon.
    for theme in ("Adwaita", "hicolor"):
        shutil.rmtree(
            os.path.join(root, "usr/share/icons", theme, "scalable"),
            ignore_errors=True,
        )
    # GTK falls back to image-missing when an application icon is absent.
    # The image has no SVG loader; keep the same name but store PNG bytes so
    # gdk-pixbuf's PNG loader handles it normally.
    missing = os.path.join(
        root, "usr/share/icons/Adwaita/scalable/status/image-missing.svg"
    )
    if os.path.isfile(missing):
        for size in (48, 32, 24, 16):
            png = os.path.join(
                root,
                f"usr/share/icons/Adwaita/{size}x{size}/status/image-missing.png",
            )
            if os.path.isfile(png):
                shutil.copyfile(png, missing)
                break
    if shutil.which("gtk-update-icon-cache"):
        for theme in ("Adwaita", "hicolor"):
            path = os.path.join(root, "usr/share/icons", theme)
            if os.path.isdir(path):
                subprocess.run(
                    ["gtk-update-icon-cache", "-f", "-q", "-t", path],
                    check=False,
                )

    # A minimal panel (clock + separator) avoids the long icon-theme load
    # that the stock applications menu and launchers trigger under emulation.
    panel_cfg = os.path.join(
        root, "etc/xdg/xfce4/panel/default.xml"
    )
    os.makedirs(os.path.dirname(panel_cfg), exist_ok=True)
    with open(panel_cfg, "w") as f:
        f.write(PANEL_XML)
    # Text-only menus keep the applications menu from decoding an icon for
    # every entry while it opens.
    gtk_cfg = os.path.join(root, "etc/gtk-3.0/settings.ini")
    os.makedirs(os.path.dirname(gtk_cfg), exist_ok=True)
    with open(gtk_cfg, "w") as f:
        f.write("[Settings]\ngtk-menu-images=false\ngtk-button-images=false\n")
    # xfsettingsd publishes its own XSettings values and overrides the GTK
    # settings.ini above.  With MenuImages/ButtonImages left at their packaged
    # defaults, every menu item decodes an icon; under emulation that stalls
    # the applications menu and newly started clients.  Keep both image
    # options off in the xsettings channel as well.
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

    watchdog = os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "xfce-wm-watchdog.sh")
    shutil.copyfile(watchdog, os.path.join(root, "etc", "xfce-wm-watchdog.sh"))
    os.chmod(os.path.join(root, "etc", "xfce-wm-watchdog.sh"), 0o755)

    prune_clang(root)
    run(
        sys.executable,
        os.path.join(os.path.dirname(os.path.dirname(ROOT_DIR)), "scripts", "mkinitramfs.py"),
        root,
        INITRAMFS,
    )
    print("wrote", INITRAMFS)
    print("root size", subprocess.check_output(["du", "-sh", root], text=True).strip())


if __name__ == "__main__":
    main()
