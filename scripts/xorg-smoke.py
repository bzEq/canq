#!/usr/bin/env python3
"""Boot Xorg, verify a visible screenshot, xterm and keyboard input with QMP."""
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
INITRD = os.environ.get(
    "CANQ_XORG_INITRAMFS", "/tmp/opencode/canq-xorg/initramfs.cpio"
)
WORK = tempfile.mkdtemp(prefix="canq-xorg-smoke-")
QMP = os.path.join(WORK, "qmp.sock")
SHOT1 = os.path.join(WORK, "shot1.ppm")
SHOT2 = os.path.join(WORK, "shot2.ppm")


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


def key(qmp, name, hold=50, delay=0.2):
    qmp.command(
        "human-monitor-command",
        **{"command-line": f"sendkey {name} {hold}"},
    )
    time.sleep(delay)


COMMANDS = [
    (b"echo xorg-shell-ok\n", 0.5),
    (b"mkdir -p /tmp/.X11-unix\n", 0.5),
    (
        b"/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset "
        b"-logfile /tmp/Xorg.0.log -extension GLX -extension MIT-SHM "
        b"> /tmp/xorg.out 2> /tmp/xorg.err &\n",
        11.0,
    ),
    (b"/bin/busybox cat /tmp/xorg.err\n", 0.5),
    (b"DISPLAY=:0 /usr/bin/xsetroot -solid red &\n", 2.0),
    (b"/bin/busybox cat /tmp/Xorg.0.log\n", 1.0),
    (b"DISPLAY=:0 /usr/bin/xeyes &\n", 2.0),
    (
        b"TERM=xterm DISPLAY=:0 /usr/bin/xterm -geometry 60x18+20+20 &\n",
        3.0,
    ),
    (
        b"DISPLAY=:0 /usr/bin/xev -geometry 200x120+300+300 "
        b"> /tmp/xev.out 2>&1 &\n",
        2.0,
    ),
    (b"/bin/busybox tail -n 25 /tmp/Xorg.0.log\n", 0.7),
    (b"ps\n", 1.0),
]


def main():
    if not os.path.exists(INITRD):
        sys.exit(f"missing initramfs: {INITRD}")
    env = dict(os.environ)
    env.update(
        CANQ_INITRD=INITRD,
        CANQ_RAMFB="1",
        CANQ_DISPLAY="none",
        CANQ_SHELL="1",
        CANQ_QMP=QMP,
        CANQ_TIMEOUT=os.environ.get("CANQ_TIMEOUT", "180"),
    )
    proc = subprocess.Popen(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdin=subprocess.PIPE,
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
    deadline = time.time() + 300
    idx = 0
    next_at = None
    qmp = None
    try:
        while time.time() < deadline:
            if next_at is None and b"interactive shell ready" in out:
                next_at = time.time() + 1.0
            if next_at is not None and idx < len(COMMANDS) and time.time() >= next_at:
                payload, delay = COMMANDS[idx]
                try:
                    proc.stdin.write(payload)
                    proc.stdin.flush()
                except BrokenPipeError:
                    break
                idx += 1
                next_at = time.time() + delay
            if idx == len(COMMANDS) and proc.poll() is None and time.time() > next_at + 3:
                break
            if proc.poll() is not None:
                break
            time.sleep(0.05)

        if os.path.exists(QMP):
            qmp = Qmp(QMP)
            qmp.command("qmp_capabilities")
            qmp.command("screendump", filename=SHOT1)

            proc.stdin.write(b"DISPLAY=:0 /usr/bin/xsetroot -solid blue\n")
            proc.stdin.flush()
            time.sleep(1.0)
            qmp.command("screendump", filename=SHOT2)

            # Focus xterm and type a command through the X server and pty.
            proc.stdin.write(b"DISPLAY=:0 /bin/xfocus xterm\n")
            proc.stdin.flush()
            time.sleep(1.0)
            qmp.command(
                "input-send-event",
                events=[
                    {"type": "abs", "data": {"axis": "x", "value": 6400}},
                    {"type": "abs", "data": {"axis": "y", "value": 4266}},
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
                "o",
                "k",
                "ret",
            ):
                key(qmp, name)
            time.sleep(1.0)

            # Verify a focused X client receives a core key event.
            proc.stdin.write(b"DISPLAY=:0 /bin/xkey-test > /tmp/xkey.out 2>&1 &\n")
            proc.stdin.flush()
            time.sleep(1.8)
            proc.stdin.write(b"DISPLAY=:0 /bin/xfocus xkey\n")
            proc.stdin.flush()
            time.sleep(0.8)
            qmp.command(
                "input-send-event",
                events=[
                    {"type": "abs", "data": {"axis": "x", "value": 3200}},
                    {"type": "abs", "data": {"axis": "y", "value": 2560}},
                ],
            )
            key(qmp, "a", hold=50, delay=0.5)
            time.sleep(1.0)

            # xev is a second, ordinary Xlib client.
            proc.stdin.write(b"DISPLAY=:0 /bin/xfocus Event\n")
            proc.stdin.flush()
            time.sleep(0.8)
            key(qmp, "b", hold=50, delay=1.0)

        proc.stdin.write(b"/bin/busybox cat /tmp/xkey.out\n")
        proc.stdin.flush()
        time.sleep(0.5)
        proc.stdin.write(b"/bin/busybox ls -d /tmp/xok\n")
        proc.stdin.flush()
        time.sleep(0.5)
        proc.stdin.write(b"/bin/busybox cat /tmp/xev.out\n")
        proc.stdin.flush()
        time.sleep(1.5)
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
    print("\n=== summary ===")
    shell = "interactive shell ready" in text
    xorg = "/usr/libexec/Xorg" in text and "Fatal server error" not in text
    xterm = "/usr/bin/xterm" in text
    xkey = "xkey-press" in text
    xterm_cmd = re.search(r"(?m)^/tmp/xok\r?$", text) is not None
    xev = "KeyPress" in text and "keysym 0x62" in text
    width = height = nonbg = diff = 0
    if os.path.exists(SHOT1) and os.path.exists(SHOT2):
        width, height, pixels = read_ppm(SHOT1)
        bg = pixels[0:3]
        nonbg = sum(
            1 for i in range(0, len(pixels), 3) if pixels[i : i + 3] != bg
        )
        a = open(SHOT1, "rb").read()
        b = open(SHOT2, "rb").read()
        diff = sum(1 for i in range(0, min(len(a), len(b)), 3) if a[i : i + 3] != b[i : i + 3])
    print("shell:", shell)
    print("xorg:", xorg)
    print("xterm:", xterm)
    print("screenshot:", width, height, "nonbg", nonbg, "diff", diff)
    print("xkey:", xkey)
    print("xterm-command:", xterm_cmd)
    print("xev-key:", xev)
    ok = (
        shell
        and xorg
        and xterm
        and xkey
        and xterm_cmd
        and xev
        and width == 1024
        and height == 768
        and nonbg > 10_000
        and diff > 10_000
    )
    print("xorg-smoke:", "ok" if ok else "failed")
    shutil.rmtree(WORK, ignore_errors=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
