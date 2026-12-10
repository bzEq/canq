#!/usr/bin/env python3
"""Boot the x86_64 XFCE image and capture the screen after the session starts."""
import json
import os
import socket
import subprocess
import tempfile
import time

ROOT = os.path.dirname(os.path.abspath(__file__))
WORK = "/build/non-tmp/opencode/canq-xfce-check"
if os.path.isdir(WORK):
    import shutil
    shutil.rmtree(WORK)
os.makedirs(WORK, exist_ok=True)
QMP = os.path.join(WORK, "qmp.sock")
SERIAL = os.path.join(WORK, "serial.log")
SHOT = os.path.join(WORK, "shot.ppm")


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

    def close(self):
        self.sock.close()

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


def read_ppm(path):
    data = open(path, "rb").read()
    parts = data.split(b"\n", 3)
    width, height = map(int, parts[1].split())
    return width, height, parts[3]


def main():
    args = [
        "qemu-system-x86_64", "-machine", "q35", "-m", "2G", "-smp", "4",
        "-cdrom", os.path.join(ROOT, "target/canq-x86-xfce.iso"),
        "-boot", "d", "-display", "none", "-no-reboot", "-no-shutdown",
        "-serial", f"file:{SERIAL}",
        "-qmp", f"unix:{QMP},server=on,wait=off",
    ]
    if not os.environ.get("CANQ_NO_KVM") and os.access("/dev/kvm", os.R_OK):
        args += ["-enable-kvm", "-cpu", "host"]
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.time() + float(os.environ.get("CANQ_XFCE_BOOT_TIMEOUT", "240"))
        while time.time() < deadline:
            if os.path.exists(SERIAL):
                text = open(SERIAL, errors="replace").read()
                if "xfce-smoke: ready" in text:
                    break
                if "PANIC" in text:
                    raise RuntimeError("kernel panic")
            time.sleep(0.5)
        else:
            raise RuntimeError("session did not start")
        time.sleep(float(os.environ.get("CANQ_XFCE_DELAY", "40")))
        log = open(SERIAL, errors="replace").read()
        if "sigchld-check: ok" not in log:
            raise RuntimeError("SIGCHLD/poll regression check failed")
        if "block-check: ok" not in log:
            raise RuntimeError("poll/epoll/wait4 blocking check failed")
        for needle in ("fork denied", "fork_child failed", "Failed to fork"):
            if needle in log:
                raise RuntimeError(f"fork regression: {needle}")
        if "xfce-smoke: ls-failed" in log:
            raise RuntimeError("ls of the current directory failed")
        qmp = Qmp(QMP)
        qmp.command("screendump", filename=SHOT)
        qmp.close()
        width, height, data = read_ppm(SHOT)
        print(f"screenshot {width}x{height}")
        with open(os.path.join(ROOT, "target", "xfce-shot.ppm"), "wb") as f:
            f.write(open(SHOT, "rb").read())

        def pixel(x, y):
            offset = (y * width + x) * 3
            return tuple(data[offset:offset + 3])

        colors = {}
        for y in range(0, height, 4):
            for x in range(0, width, 4):
                colors[pixel(x, y)] = colors.get(pixel(x, y), 0) + 1
        top = sorted(colors.items(), key=lambda item: -item[1])[:8]
        print("top colors:", top)
        if len(colors) < 8:
            raise RuntimeError("screen is nearly uniform; no desktop drawn")
        panel = colors.get((31, 64, 97), 0)
        window = colors.get((246, 245, 244), 0)
        terminal = colors.get((255, 255, 255), 0)
        desktop = colors.get((32, 64, 96), 0) + colors.get((0, 0, 0), 0)
        # The terminal tiles the right column; its text area must be white.
        # Counting the whole screen alone would also pass when it is missing
        # and Thunar supplies the white pixels.
        terminal_region = 0
        for y in range(120, 300, 4):
            for x in range(660, 1240, 4):
                if pixel(x, y) == (255, 255, 255):
                    terminal_region += 1
        if terminal_region < 2000:
            raise RuntimeError(f"terminal window missing: {terminal_region} samples")
        # Thunar tiles the upper-left; its content pane is white.  The
        # desktop icons live in the far-left column and the terminal starts
        # at x=632, so this region is empty without the file manager.
        thunar_region = 0
        for y in range(120, 200, 2):
            for x in range(200, 580, 2):
                # GTK3 draws view backgrounds #ffffff when focused and
                # #fcfcfc in the backdrop state.
                if pixel(x, y) in ((255, 255, 255), (252, 252, 252)):
                    thunar_region += 1
        if thunar_region < 2000:
            raise RuntimeError(f"Thunar window missing: {thunar_region} samples")
        if panel < 1200 or window < 2000 or terminal < 8000 or desktop < 1500:
            raise RuntimeError(
                "desktop incomplete: "
                f"panel={panel} window={window} terminal={terminal} "
                f"desktop={desktop}"
            )
        print(
            f"x86_64 XFCE check: ok ({width}x{height}, {len(colors)} colors, "
            f"panel={panel}, window={window}, terminal={terminal})"
        )
        return 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()


if __name__ == "__main__":
    raise SystemExit(main())
