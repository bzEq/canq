#!/usr/bin/env python3
"""Boot the x86_64 image, take a QMP screenshot and verify the colour bars."""
import json
import os
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
WORK = tempfile.mkdtemp(prefix="canq-x86-display-")
QMP = os.path.join(WORK, "qmp.sock")
SHOT = os.path.join(WORK, "shot.ppm")
SERIAL = os.path.join(WORK, "serial.log")


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(15.0)
        self.sock.connect(path)
        self.buf = b""
        self._read()  # greeting
        self.command("qmp_capabilities")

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


def pixel(width, height, data, x, y):
    offset = (y * width + x) * 3
    return tuple(data[offset : offset + 3])


def main():
    args = [
        "qemu-system-x86_64",
        "-machine",
        "q35",
        "-m",
        "2G",
        "-smp",
        "4",
        "-cdrom",
        os.path.join(ROOT, "target/canq-x86.iso"),
        "-boot",
        "d",
        "-display",
        "none",
        "-no-reboot",
        "-no-shutdown",
        "-serial",
        f"file:{SERIAL}",
        "-qmp",
        f"unix:{QMP},server=on,wait=off",
    ]
    if not os.environ.get("CANQ_NO_KVM") and os.access("/dev/kvm", os.R_OK):
        args += ["-enable-kvm", "-cpu", "host"]

    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.time() + 90
        while time.time() < deadline:
            if os.path.exists(SERIAL):
                text = open(SERIAL, errors="replace").read()
                if "boot stage trace complete" in text:
                    break
                if "PANIC" in text:
                    raise RuntimeError("kernel panic")
            time.sleep(0.5)
        else:
            raise RuntimeError("boot did not complete")

        qmp = Qmp(QMP)
        qmp.command("screendump", filename=SHOT)
        qmp.close()
        width, height, data = read_ppm(SHOT)
        if width < 640 or height < 480:
            raise RuntimeError(f"unexpected framebuffer size {width}x{height}")

        bars = [
            (width // 16, (255, 0, 0), "red"),
            (width * 3 // 16, (0, 255, 0), "green"),
            (width * 5 // 16, (0, 0, 255), "blue"),
            (width * 7 // 16, (255, 255, 0), "yellow"),
            (width * 9 // 16, (0, 255, 255), "cyan"),
            (width * 11 // 16, (255, 0, 255), "magenta"),
            (width * 13 // 16, (255, 255, 255), "white"),
        ]
        y = height // 2
        for x, expected, name in bars:
            got = pixel(width, height, data, x, y)
            if got != expected:
                raise RuntimeError(f"{name} bar at {x},{y}: got {got}, want {expected}")
        print(f"x86_64 display check: ok ({width}x{height}, colour bars)")
        return 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"x86_64 display check: FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
