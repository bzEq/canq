#!/usr/bin/env python3
"""Boot Canq with Xorg, D-Bus and XFCE, then check the session and screenshot."""
import collections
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
WORK = tempfile.mkdtemp(prefix="canq-xfce-smoke-")
QMP = os.path.join(WORK, "qmp.sock")
SHOT = os.path.join(WORK, "shot.ppm")
INITRAMFS = os.path.join(WORK, "initramfs.cpio")
XFCE_WORK = os.environ.get("CANQ_XFCE_WORK", "/tmp/opencode/canq-xfce")
XFCE_ROOT = os.path.join(XFCE_WORK, "gtk-base", "root")

RCS = r"""echo "xfce-smoke: start"
mkdir -p /tmp/.X11-unix /run/dbus
mkdir -p /tmp/home/.config /tmp/home/.cache /tmp/run
chmod 700 /tmp/run
/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset -logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM > /tmp/xorg.out 2> /tmp/xorg.err &
i=0
while [ $i -lt 20 ]; do
    if DISPLAY=:0 /usr/bin/xsetroot -solid '#204060'; then
        echo "xfce-smoke: xorg-ok"
        break
    fi
    i=$((i + 1))
    sleep 1
done
/usr/bin/dbus-daemon --session --fork --print-address=1 --print-pid=1 > /tmp/dbus.out 2>&1
export DBUS_SESSION_BUS_ADDRESS=$(sed -n 1p /tmp/dbus.out)
echo "xfce-smoke: dbus-address=$DBUS_SESSION_BUS_ADDRESS"
export DISPLAY=:0
export HOME=/tmp/home
export XDG_CONFIG_HOME=/tmp/home/.config
export XDG_CACHE_HOME=/tmp/home/.cache
export XDG_RUNTIME_DIR=/tmp/run
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export NO_AT_BRIDGE=1
export GLYCIN_DISABLE_SANDBOX=i-know-the-risks
export GSETTINGS_SCHEMA_DIR=/usr/share/glib-2.0/schemas
/usr/lib/xfce4/xfconf/xfconfd > /tmp/xfconfd.out 2>&1 &
echo "xfce-smoke: xfconfd-pid=$!"
sleep 1
# Map the panel before xfwm4 starts: the WM needs about a minute to load its
# theme and publish _NET_CURRENT_DESKTOP under emulation, and a panel mapped
# afterwards would wait for those properties.
/usr/bin/xfce4-panel > /tmp/panel.out 2>&1 &
echo "xfce-smoke: panel-pid=$!"
sleep 2
/usr/bin/xfwm4 --compositor=off > /tmp/xfwm4.out 2>&1 &
echo "xfce-smoke: wm-pid=$!"
i=0
while [ $i -lt 30 ]; do
    if /bin/xrootprop 2>/dev/null | grep -q "_NET_CURRENT_DESKTOP: format"; then
        echo "xfce-smoke: wm-ready"
        break
    fi
    i=$((i + 1))
    sleep 5
done
/usr/bin/xfdesktop > /tmp/desktop.out 2>&1 &
echo "xfce-smoke: desktop-pid=$!"
sleep 20
echo "xfce-smoke: xviewable:"
/bin/xviewable
echo "xfce-smoke: panel-output:"
cat /tmp/panel.out
echo "xfce-smoke: desktop-output:"
cat /tmp/desktop.out
echo "xfce-smoke: ready"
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
    if not os.path.isfile(os.path.join(XFCE_ROOT, "usr/bin/xfce4-session")):
        print("building XFCE initramfs...")
        subprocess.run(
            [sys.executable, os.path.join(ROOT, "scripts", "xfce-initramfs.py")],
            cwd=ROOT,
            check=True,
        )
    root = os.path.join(WORK, "root")
    shutil.copytree(XFCE_ROOT, root, symlinks=True)
    rcs = os.environ.get("CANQ_XFCE_RCS")
    if rcs:
        shutil.copyfile(rcs, os.path.join(root, "etc", "rcS"))
    else:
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
        CANQ_TIMEOUT=os.environ.get("CANQ_TIMEOUT", "420"),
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

    deadline = time.time() + 360
    while time.time() < deadline and b"xfce-smoke: ready" not in out:
        if proc.poll() is not None:
            break
        time.sleep(0.1)

    if not os.path.exists(QMP):
        print("xfce-smoke: QMP socket missing", file=sys.stderr)
        return 1
    qmp = Qmp(QMP)
    qmp.command("qmp_capabilities")
    qmp.command("screendump", filename=SHOT)
    shot_copy = os.environ.get("CANQ_XFCE_SHOT", "/tmp/opencode/xfce-smoke.ppm")
    shutil.copyfile(SHOT, shot_copy)
    width, height, pixels = read_ppm(SHOT)

    counts = collections.Counter(
        (pixels[i], pixels[i + 1], pixels[i + 2])
        for i in range(0, len(pixels), 3)
    )
    background, background_pixels = counts.most_common(1)[0]
    non_background = width * height - background_pixels

    qmp.close()
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait()

    text = out.decode(errors="replace")
    checks = {
        "xorg started": "xfce-smoke: xorg-ok" in text,
        "dbus started": "xfce-smoke: dbus-address=unix:path=" in text,
        "window manager ready": "xfce-smoke: wm-ready" in text,
        "panel mapped": "state=2" in text and "xfce4-panel" in text,
        "no fatal errors": "Bail out!" not in text
        and "Segmentation fault" not in text
        and "fatal trap" not in text,
        "desktop painted": background != (32, 64, 96)
        and non_background > 20_000,
    }
    for name, ok in checks.items():
        print(f"xfce-smoke: {name}: {'ok' if ok else 'FAILED'}")
    print(
        f"xfce-smoke: screenshot {width}x{height}, "
        f"background={background}, non-background={non_background}, "
        f"file={shot_copy}"
    )
    if not all(checks.values()):
        return 1
    print("xfce-smoke: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
