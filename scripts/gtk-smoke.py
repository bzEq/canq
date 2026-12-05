#!/usr/bin/env python3
"""Boot Canq with Xorg, D-Bus and a GTK3 window, then check the screenshot."""
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK = tempfile.mkdtemp(prefix="canq-gtk-smoke-")
QMP = os.path.join(WORK, "qmp.sock")
SHOT = os.path.join(WORK, "shot.ppm")
INITRAMFS = os.path.join(WORK, "initramfs.cpio")
GTK_WORK = os.environ.get("CANQ_GTK_WORK", "/tmp/opencode/canq-gtk")
GTK_ROOT = os.path.join(GTK_WORK, "root")

RCS = r"""echo "gtk-smoke: start"
mkdir -p /tmp/.X11-unix /run/dbus
/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset -logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM > /tmp/xorg.out 2> /tmp/xorg.err &
i=0
while [ $i -lt 20 ]; do
    if DISPLAY=:0 /usr/bin/xsetroot -solid red; then
        echo "gtk-smoke: xorg-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
if [ $i -eq 20 ]; then
    echo "gtk-smoke: xorg-failed"
    cat /tmp/xorg.out
    cat /tmp/xorg.err
    cat /tmp/Xorg.0.log
fi
/usr/bin/dbus-daemon --session --fork --print-address=1 --print-pid=1 > /tmp/dbus.out 2>&1
export DBUS_SESSION_BUS_ADDRESS=$(sed -n 1p /tmp/dbus.out)
echo "gtk-smoke: dbus-address=$DBUS_SESSION_BUS_ADDRESS"
/usr/bin/dbus-send --session --dest=org.freedesktop.DBus --type=method_call --print-reply / org.freedesktop.DBus.ListNames
export DISPLAY=:0
export HOME=/tmp
export XDG_CACHE_HOME=/tmp
export NO_AT_BRIDGE=1
export GLYCIN_DISABLE_SANDBOX=i-know-the-risks
export GSETTINGS_SCHEMA_DIR=/usr/share/glib-2.0/schemas
/usr/bin/gdk-pixbuf-pixdata /usr/share/icons/hicolor/48x48/apps/gtk3-demo.png /tmp/glycin-png.pixdata
echo "gtk-smoke: pixdata-png=$?"
/usr/bin/gdk-pixbuf-pixdata /usr/share/icons/Adwaita/scalable/status/image-missing.svg /tmp/glycin-svg.pixdata
echo "gtk-smoke: pixdata-svg=$?"
/bin/gtk-window < /dev/null > /tmp/gtk.out 2>&1 &
echo "gtk-smoke: gtk-pid=$!"
sleep 8
/bin/xlist
echo "gtk-smoke: gtk-output:"
cat /tmp/gtk.out
echo "gtk-smoke: ready"
"""


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(path)
        self.buf = b""
        self._read()

    def _read(self):
        while b"\r\n" not in self.buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("QMP closed")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\r\n", 1)
        return json.loads(line)

    def command(self, name, **args):
        payload = {"execute": name}
        if args:
            payload["arguments"] = args
        self.sock.sendall(json.dumps(payload).encode() + b"\r\n")
        while True:
            reply = self._read()
            if "return" in reply or "error" in reply:
                if "error" in reply:
                    raise RuntimeError(f"{name}: {reply['error']}")
                return reply

    def close(self):
        self.sock.close()


def read_ppm(path):
    data = open(path, "rb").read()
    parts = data.split(b"\n", 3)
    if len(parts) != 4 or parts[0] != b"P6":
        raise RuntimeError("not a binary PPM")
    width, height = map(int, parts[1].split())
    if parts[2] != b"255":
        raise RuntimeError("unexpected PPM depth")
    return width, height, parts[3]


def prepare() -> None:
    if not os.path.isfile(os.path.join(GTK_ROOT, "bin", "gtk-window")):
        print("building GTK initramfs...")
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "scripts", "gtk-initramfs.py")],
            cwd=ROOT,
            check=True,
        )
    root = os.path.join(WORK, "root")
    shutil.copytree(GTK_ROOT, root, symlinks=True)
    with open(os.path.join(root, "etc", "rcS"), "w") as f:
        f.write(RCS)
    os.chmod(os.path.join(root, "etc", "rcS"), 0o755)
    subprocess.run(
        [
            sys.executable,
            os.path.join(ROOT, "scripts", "mkinitramfs.py"),
            root,
            INITRAMFS,
        ],
        cwd=ROOT,
        check=True,
        stdout=subprocess.DEVNULL,
    )


def main():
    prepare()
    env = dict(os.environ)
    env.update(
        CANQ_INITRD=INITRAMFS,
        CANQ_RAMFB="1",
        CANQ_DISPLAY="none",
        CANQ_INIT="1",
        CANQ_QMP=QMP,
        CANQ_TIMEOUT=os.environ.get("CANQ_TIMEOUT", "120"),
    )
    proc = subprocess.Popen(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    out = bytearray()

    def reader():
        while True:
            chunk = os.read(proc.stdout.fileno(), 4096)
            if not chunk:
                return
            out.extend(chunk)
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()

    threading.Thread(target=reader, daemon=True).start()

    deadline = time.time() + 90
    while time.time() < deadline and b"gtk-smoke: ready" not in out:
        if proc.poll() is not None:
            break
        time.sleep(0.1)

    if not os.path.exists(QMP):
        print("gtk-smoke: QMP socket missing", file=sys.stderr)
        return 1
    qmp = Qmp(QMP)
    qmp.command("qmp_capabilities")
    qmp.command("screendump", filename=SHOT)
    width, height, pixels = read_ppm(SHOT)

    non_red = 0
    light = 0
    for i in range(0, len(pixels), 3):
        r, g, b = pixels[i], pixels[i + 1], pixels[i + 2]
        if (r, g, b) != (255, 0, 0):
            non_red += 1
        if r > 200 and g > 200 and b > 200:
            light += 1
    center = pixels[((height // 2) * width + width // 2) * 3:]
    center = tuple(center[:3])

    qmp.close()
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait()

    text = out.decode(errors="replace")
    checks = {
        "xorg started": "gtk-smoke: xorg-ok" in text,
        "dbus started": "gtk-smoke: dbus-address=unix:path=" in text,
        "dbus replied": "org.freedesktop.DBus" in text,
        "gtk window mapped": "640x480" in text and "Canq GTK3" in text,
        "gtk icon loaded": "gtk-window: icon-ok" in text,
        "glycin png loader": "gtk-smoke: pixdata-png=0" in text,
        "glycin svg loader": "gtk-smoke: pixdata-svg=0" in text,
        "no gtk errors": "Bail out!" not in text and "Gtk-ERROR" not in text,
        "screenshot has a window": non_red > 50_000,
        "window is light": sum(center) > 300,
    }
    for name, ok in checks.items():
        print(f"gtk-smoke: {name}: {'ok' if ok else 'FAILED'}")
    print(
        f"gtk-smoke: screenshot {width}x{height}, "
        f"non-red={non_red}, light={light}, center={center}"
    )
    if not all(checks.values()):
        return 1
    print("gtk-smoke: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
