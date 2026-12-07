#!/usr/bin/env python3
"""Boot Canq with Xorg, D-Bus and XFCE, then check the session and screenshot."""
import atexit
import collections
import json
import os
import re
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
atexit.register(shutil.rmtree, WORK, ignore_errors=True)
QMP = os.path.join(WORK, "qmp.sock")
SHOT = os.path.join(WORK, "shot.ppm")
INITRAMFS = os.path.join(WORK, "initramfs.cpio")
XFCE_WORK = os.environ.get("CANQ_XFCE_WORK", "/tmp/opencode/canq-xfce")
XFCE_ROOT = os.path.join(XFCE_WORK, "gtk-base", "root")
INTERACTIVE = os.environ.get("CANQ_XFCE_INTERACTIVE") == "1"

RCS = os.path.join(
    ROOT,
    "scripts",
    "xfce-interactive-rcS.sh" if INTERACTIVE else "xfce-rcS.sh",
)


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(15.0)
        self.sock.connect(path)
        self.buf = b""
        try:
            self._read()
        except Exception:
            self.sock.close()
            raise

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


def key(qmp, name, hold=50, delay=0.2):
    qmp.command(
        "human-monitor-command",
        **{"command-line": f"sendkey {name} {hold}"},
    )
    time.sleep(delay)


def pointer(qmp, x, y):
    qmp.command(
        "input-send-event",
        events=[
            {"type": "abs", "data": {"axis": "x", "value": x * 32767 // 1023}},
            {"type": "abs", "data": {"axis": "y", "value": y * 32767 // 767}},
        ],
    )
    time.sleep(0.2)


def button(qmp, name, down):
    qmp.command(
        "input-send-event",
        events=[{"type": "btn", "data": {"down": down, "button": name}}],
    )
    time.sleep(0.2)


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
        shutil.copyfile(RCS, os.path.join(root, "etc", "rcS"))
    os.chmod(os.path.join(root, "etc", "rcS"), 0o755)
    # The cached root may predate watchdog changes; always refresh it so the
    # smoke exercises the script in the current checkout.
    watchdog = os.path.join(ROOT, "scripts", "xfce-wm-watchdog.sh")
    shutil.copyfile(watchdog, os.path.join(root, "etc", "xfce-wm-watchdog.sh"))
    os.chmod(os.path.join(root, "etc", "xfce-wm-watchdog.sh"), 0o755)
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
        CANQ_TIMEOUT=os.environ.get("CANQ_TIMEOUT", "780"),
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

    qmp = None
    # Connect before the desktop gets busy.  QMP can take a while to greet
    # when several guests are competing for the host CPU.
    for _ in range(50):
        if os.path.exists(QMP):
            try:
                qmp = Qmp(QMP)
                qmp.command("qmp_capabilities")
                break
            except (OSError, RuntimeError):
                qmp = None
        time.sleep(0.2)
    terminal_typed = False
    desktop_clicked = False
    desktop_closed = False
    thunar_geom = None
    thunar_clicks = 0
    thunar_last_click = 0.0
    thunar_clicked = False
    try:
        deadline = time.time() + float(os.environ.get("CANQ_XFCE_DEADLINE", "720"))
        while time.time() < deadline and b"xfce-smoke: ready" not in out:
            if (
                not terminal_typed
                and b"xfce-smoke: terminal-ready" in out
                and os.path.exists(QMP)
            ):
                qmp.command(
                    "input-send-event",
                    events=[
                        {"type": "abs", "data": {"axis": "x", "value": 10240}},
                        {"type": "abs", "data": {"axis": "y", "value": 10068}},
                    ],
                )
                for name in (
                    "m",
                    "k",
                    "d",
                    "i",
                    "r",
                    "spc",
                    "slash",
                    "t",
                    "m",
                    "p",
                    "slash",
                    "x",
                    "f",
                    "c",
                    "e",
                    "k",
                    "e",
                    "y",
                    "ret",
                ):
                    key(qmp, name)
                terminal_typed = True
            if INTERACTIVE:
                if (
                    not desktop_clicked
                    and b"xfce-smoke: desktop-mouse-ready" in out
                    and os.path.exists(QMP)
                ):
                    if qmp is None:
                        qmp = Qmp(QMP)
                        qmp.command("qmp_capabilities")
                    pointer(qmp, 900, 700)
                    button(qmp, "right", True)
                    button(qmp, "right", False)
                    desktop_clicked = True
                if (
                    desktop_clicked
                    and not desktop_closed
                    and b"xfce-smoke: desktop-menu-ok" in out
                ):
                    key(qmp, "esc")
                    desktop_closed = True
                if (
                    thunar_geom is None
                    and b"xfce-smoke: thunar-ready" in out
                    and qmp is not None
                ):
                    matches = re.findall(
                        rb"xfocus-geom:(-?\d+),(-?\d+),(\d+),(\d+)", out
                    )
                    if matches:
                        thunar_geom = tuple(int(v) for v in matches[-1])
                        gx, gy, gw, gh = thunar_geom
                        print(
                            f"xfce-smoke: thunar-geom={gx},{gy},{gw},{gh}",
                            flush=True,
                        )
                if (
                    thunar_geom is not None
                    and not thunar_clicked
                    and time.monotonic() - thunar_last_click > 1.0
                ):
                    gx, gy, gw, gh = thunar_geom
                    pointer(qmp, gx + 320, gy + 160)
                    button(qmp, "left", True)
                    button(qmp, "left", False)
                    thunar_clicked = True
                    thunar_last_click = time.monotonic()
            if proc.poll() is not None:
                break
            time.sleep(0.1)

        if qmp is None:
            if not os.path.exists(QMP):
                print("xfce-smoke: QMP socket missing", file=sys.stderr)
                return 1
            qmp = Qmp(QMP)
            qmp.command("qmp_capabilities")
        # Pause the guest before reading the framebuffer; a running guest
        # can keep the display surface busy and QMP screendump may not return.
        try:
            qmp.command("stop")
            qmp.command("screendump", filename=SHOT)
        except (OSError, RuntimeError) as error:
            print(f"xfce-smoke: screenshot failed: {error}", file=sys.stderr)
            return 1
        shot_copy = os.environ.get("CANQ_XFCE_SHOT", "/tmp/opencode/xfce-smoke.ppm")
        shutil.copyfile(SHOT, shot_copy)
        width, height, pixels = read_ppm(SHOT)

        counts = collections.Counter(
            (pixels[i], pixels[i + 1], pixels[i + 2])
            for i in range(0, len(pixels), 3)
        )
        background, background_pixels = counts.most_common(1)[0]
        non_background = width * height - background_pixels
    finally:
        if qmp is not None:
            qmp.close()
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        proc.wait()

    text = out.decode(errors="replace")
    checks = {
        "xorg started": "xfce-smoke: xorg-ok" in text,
        "dbus started": "xfce-smoke: dbus-address=unix:path=" in text,
        "system bus started": "xfce-smoke: system-dbus-address=unix:path=" in text,
        "gvfs started": "xfce-smoke: gvfs-ready" in text,
        "thumbnailer started": "xfce-smoke: thumbnailer-ready" in text,
        "window manager ready": "xfce-smoke: wm-ready" in text,
        "panel mapped": any(
            ("xfce4-panel" in line and "state=2" in line)
            or "state=2:1024x31" in line
            for line in text.splitlines()
        ),
        "no fatal errors": "Bail out!" not in text
        and "Segmentation fault" not in text
        and "fatal trap" not in text
        and "Failed to setup the ICE authentication data" not in text
        and "Authentication Rejected" not in text,
        "desktop painted": background != (32, 64, 96)
        and non_background > 20_000,
        "wm watchdog started": "xfce-smoke: wm-watchdog-pid=" in text,
    }
    if INTERACTIVE:
        checks["terminal mapped"] = "xfce-smoke: terminal-mapped" in text
        checks["terminal decorated"] = "xfocus-decorated" in text
        checks["terminal focused"] = "xfocus-ok" in text
        checks["terminal keyboard"] = "xfce-smoke: terminal-key-ok" in text
        checks["desktop mouse menu"] = "xfce-smoke: desktop-menu-ok" in text
        checks["thunar mapped"] = "xfce-smoke: thunar-mapped" in text
        checks["thunar click"] = "xfce-smoke: thunar-click-ok" in text
        checks["wm watchdog"] = "xfce-smoke: wm-watchdog-ok" in text
        checks["panel watchdog"] = "xfce-smoke: panel-watchdog-ok" in text
    else:
        checks["ICE auth configured"] = "xfce-smoke: iceauth-ok" in text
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
