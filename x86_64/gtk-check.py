#!/usr/bin/env python3
"""Boot the x86_64 Xorg image, wait for init, and capture the screen."""
import json
import os
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
WORK = tempfile.mkdtemp(prefix="canq-xorg-")
QMP = os.path.join(WORK, "qmp.sock")
SERIAL = os.path.join(WORK, "serial.log")


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(20.0)
        self.sock.connect(path)
        self.buf = b""
        self._read()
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
    width, height = map(int, parts[1].split())
    return width, height, parts[3]


def main():
    shot = os.path.join(WORK, "shot.ppm")
    args = [
        "qemu-system-x86_64",
        "-machine",
        "q35",
        "-m",
        "2G",
        "-smp",
        "4",
        "-cdrom",
        os.path.join(ROOT, "target/canq-x86-gtk.iso"),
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
                if "gtk-rcS: ready" in text:
                    break
                if "PANIC" in text:
                    raise RuntimeError("kernel panic")
            time.sleep(0.5)
        else:
            raise RuntimeError("desktop init did not start")
        time.sleep(3)
        qmp = Qmp(QMP)
        qmp.command("screendump", filename=shot)
        qmp.close()
        width, height, data = read_ppm(shot)
        print(f"screenshot {width}x{height}")
        with open(os.path.join(ROOT, "target", "xorg-shot.ppm"), "wb") as f:
            f.write(open(shot, "rb").read())

        def pixel(x, y):
            offset = (y * width + x) * 3
            return tuple(data[offset : offset + 3])

        red = light = 0
        for y in range(0, height, 4):
            for x in range(0, width, 4):
                value = pixel(x, y)
                if value == (255, 0, 0):
                    red += 1
                elif min(value) >= 235:
                    # GTK's default theme background is not pure white.
                    light += 1
        # The GTK demo is positioned at the top-left corner when no window
        # manager is running, so sample the opposite corner of the root.
        if pixel(1023, 767) != (255, 0, 0):
            raise RuntimeError(f"root window is not red: {pixel(1023, 767)}")
        if red < 3000 or light < 100:
            raise RuntimeError(f"GTK window missing: red={red} light={light}")
        print(f"x86_64 GTK check: ok ({width}x{height}, red root, window visible)")

        text = open(SERIAL, errors="replace").read()
        for line in text.splitlines():
            if any(
                key in line
                for key in (
                    "desktop-init",
                    "unimplemented",
                    "Fatal",
                    "(EE)",
                    "user fault",
                    "Xorg log",
                )
            ):
                print(line)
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
        print(f"xorg check: FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
