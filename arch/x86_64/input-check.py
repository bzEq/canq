#!/usr/bin/env python3
"""Boot the x86_64 XFCE image, type into xfce4-terminal, and verify output.

The check sends keystrokes through QMP, captures the framebuffer before and
after, and requires the terminal area to change.  That exercises the whole
PS/2 -> evdev -> Xorg -> VTE -> PTY -> shell path.
"""
import json
import os
import socket
import subprocess
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
WORK = os.environ.get(
    "CANQ_INPUT_WORK", "/build/non-tmp/opencode/canq-input-check"
)
QMP = os.path.join(WORK, "qmp.sock")
SERIAL = os.path.join(WORK, "serial.log")
BEFORE = os.path.join(WORK, "before.ppm")
AFTER = os.path.join(WORK, "after.ppm")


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


def key(code):
    return [
        {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": code}}},
        {"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": code}}},
    ]


def main():
    os.makedirs(WORK, exist_ok=True)
    for name in (QMP, SERIAL, BEFORE, AFTER):
        if os.path.exists(name):
            os.unlink(name)
    args = [
        "qemu-system-x86_64",
        "-machine",
        "q35",
        "-m",
        "2G",
        "-smp",
        "4",
        "-cdrom",
        os.path.join(ROOT, "target/canq-x86-xfce.iso"),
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
        deadline = time.time() + 240
        while time.time() < deadline:
            if os.path.exists(SERIAL):
                text = open(SERIAL, errors="replace").read()
                if "xfce-smoke: ready" in text:
                    break
                if "PANIC" in text:
                    raise RuntimeError("kernel panic")
            time.sleep(0.5)
        else:
            raise RuntimeError("desktop did not start")
        time.sleep(15)
        qmp = Qmp(QMP)
        qmp.command("screendump", filename=BEFORE)
        for char in "echo input-check":
            qmp.command(
                "input-send-event",
                events=key("spc" if char == " " else ("minus" if char == "-" else char)),
            )
            time.sleep(0.05)
        qmp.command("input-send-event", events=key("ret"))
        time.sleep(3)
        qmp.command("screendump", filename=AFTER)
        qmp.close()

        width, height, before = read_ppm(BEFORE)
        _, _, after = read_ppm(AFTER)
        changed = 0
        # The demo terminal tiles the right column; sample its text area.
        for y in range(80, min(400, height), 2):
            for x in range(640, min(1260, width), 2):
                offset = (y * width + x) * 3
                if before[offset : offset + 3] != after[offset : offset + 3]:
                    changed += 1
        if changed < 200:
            raise RuntimeError(f"terminal output did not change: {changed} samples")
        print(f"x86_64 input check: ok (terminal changed {changed} samples)")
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
        print(f"input check: FAIL: {error}", flush=True)
        raise SystemExit(1)
