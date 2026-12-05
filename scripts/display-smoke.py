#!/usr/bin/env python3
"""Boot the ramfb/virtio-input test, screenshot it, and inject a key."""
import json
import os
import select
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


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
                return reply
            # Ignore asynchronous events.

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


def main():
    socket_path = tempfile.mktemp(prefix="canq-qmp-", suffix=".sock")
    ppm_path = tempfile.mktemp(prefix="canq-screen-", suffix=".ppm")
    env = dict(os.environ)
    env.update(
        CANQ_GFX="1",
        CANQ_DISPLAY="none",
        CANQ_QMP=socket_path,
        CANQ_TIMEOUT="60",
    )
    proc = subprocess.Popen(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    out = bytearray()
    qmp = None
    ok = False
    try:
        deadline = time.time() + 90
        while time.time() < deadline:
            if os.path.exists(socket_path) and qmp is None:
                try:
                    qmp = Qmp(socket_path)
                    qmp.command("qmp_capabilities")
                except OSError:
                    qmp = None
            ready, _, _ = select.select([proc.stdout], [], [], 0.1)
            if ready:
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    break
                out.extend(chunk)
            if b"[user] gfx: framebuffer ready" in out and qmp is not None:
                break
            if proc.poll() is not None:
                break
        else:
            print("display-smoke: timeout waiting for framebuffer", file=sys.stderr)
            return 1
        if qmp is None:
            print("display-smoke: QMP unavailable", file=sys.stderr)
            return 1

        time.sleep(0.3)
        reply = qmp.command("screendump", filename=ppm_path)
        if "return" not in reply:
            raise RuntimeError(f"screendump failed: {reply}")
        width, height, pixels = read_ppm(ppm_path)
        if (width, height) != (1024, 768) or len(pixels) != width * height * 3:
            raise RuntimeError("unexpected screenshot size")

        def pixel(x, y):
            off = (y * width + x) * 3
            return tuple(pixels[off : off + 3])

        expected = [
            (0xFF, 0x00, 0x00),
            (0x00, 0xFF, 0x00),
            (0x00, 0x00, 0xFF),
            (0xFF, 0xFF, 0x00),
            (0xFF, 0x00, 0xFF),
            (0x00, 0xFF, 0xFF),
            (0xFF, 0xFF, 0xFF),
            (0x20, 0x40, 0x80),
        ]
        for band, color in enumerate(expected):
            got = pixel(100, band * 96 + 40)
            if got != color:
                raise RuntimeError(f"band {band}: got {got}, want {color}")

        reply = qmp.command(
            "human-monitor-command", **{"command-line": "sendkey a"}
        )
        if "return" not in reply:
            raise RuntimeError(f"sendkey failed: {reply}")

        while time.time() < deadline and proc.poll() is None:
            ready, _, _ = select.select([proc.stdout], [], [], 0.1)
            if ready:
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    break
                out.extend(chunk)
            if b"[user] gfx: key event" in out and b"ALL TESTS PASSED" in out:
                break
        text = out.decode(errors="replace")
        ok = (
            proc.wait(timeout=10) == 0
            and "[user] gfx: key event" in text
            and "GFX FAILED" not in text
            and "ALL TESTS PASSED" in text
        )
        if not ok:
            print("display-smoke: failed", file=sys.stderr)
            print(text[-2000:], file=sys.stderr)
        return 0 if ok else 1
    finally:
        if qmp is not None:
            qmp.close()
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for path in (socket_path, ppm_path):
            try:
                os.unlink(path)
            except FileNotFoundError:
                pass


if __name__ == "__main__":
    sys.exit(main())
