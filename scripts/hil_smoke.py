#!/usr/bin/env python3
"""Hardware-in-the-loop smoke test for the canq RTOS on Pico 2 W.

Captures UART0 output after a flash/reset, asserts boot keywords, then drives
the shell over serial and checks replies. Exits 0 when every check passes.

Usage:
    python3 scripts/hil_smoke.py [--port /dev/ttyUSB0] [--baud 115200]
                                 [--timeout 60]

The board must already be running the firmware (or flash it first with
scripts/hil_flash.py and press reset). Serial settings are 115200 8N1.
"""

import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path

DEFAULT_PORT = "/dev/ttyUSB0"
BAUD = 115200

# Boot sequence: self-test must pass, shell must come up, Wi-Fi must join and
# DHCP must finish. Anchored on keywords; leading garbage bytes tolerated.
BOOT_CHECKS = [
    ("self-test passed", re.compile(r"ALL TESTS PASSED")),
    ("shell ready", re.compile(r"canq shell ready")),
    ("cyw43 joined", re.compile(r"cyw43 async joined '([^']+)'")),
    ("DHCP up", re.compile(r"net DHCP up ip=(\d+\.\d+\.\d+\.\d+) gw=")),
    ("net ready", re.compile(r"net ready; TCP echo on port (\d+)")),
]

# Shell commands to send once the prompt is up, with expected reply regexes.
SHELL_CHECKS = [
    ("mem", "slab:", re.compile(r"slab: free=\d+ allocated=\d+ slabs=\d+ bytes=\d+")),
    ("uart", "uart:", re.compile(r"uart: irqs=\d+ rx_irqs=\d+ tx_irqs=\d+")),
    ("tasks", "cpu0 online=1", re.compile(r"cpu0 online=1 current=\S+ prio=\d+ queued=\d+ ticks=\d+")),
    ("net", "net: ip=", re.compile(r"net: ip=(\d+\.\d+\.\d+\.\d+) gw=")),
    ("wifi", "joined=yes", re.compile(r"wifi: ssid=\S+ joined=yes event_irqs=\d+")),
]


def open_port(port, baud):
    """Open the serial port via stty + raw fd (no pyserial dependency)."""
    subprocess.run(
        ["stty", "-F", port, str(baud), "cs8", "-parenb", "-istrip",
         "clocal", "-crtscts", "-ixon", "-ixoff", "raw", "-echo"],
        check=True,
    )
    fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    return fd


def read_until(fd, pattern, deadline, buf=b""):
    """Read from fd until regex matches; returns (match, text)."""
    while time.monotonic() < deadline:
        try:
            chunk = os.read(fd, 4096)
        except BlockingIOError:
            chunk = b""
        if chunk:
            buf += chunk
            m = pattern.search(buf.decode("utf-8", errors="replace"))
            if m:
                return m, buf
        else:
            time.sleep(0.05)
    return None, buf


def send(fd, text):
    os.write(fd, (text + "\r\n").encode())


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--port", default=DEFAULT_PORT)
    ap.add_argument("--baud", type=int, default=BAUD)
    ap.add_argument("--timeout", type=int, default=60,
                    help="seconds to wait for each boot keyword")
    ap.add_argument("--skip-boot", action="store_true",
                    help="skip boot keyword checks; assume board is already running")
    args = ap.parse_args()

    if not os.path.exists(args.port):
        print(f"error: serial port {args.port} not found", file=sys.stderr)
        return 1

    fd = open_port(args.port, args.baud)
    failures = []
    text_all = b""

    if args.skip_boot:
        # Board is already running; just wait for prompt and run shell checks.
        print(f"capturing {args.port} @ {args.baud}; skipping boot checks (--skip-boot)")
        deadline = time.monotonic() + 5
        m, buf = read_until(fd, re.compile(r"canq> "), deadline)
        text_all += buf
        if m is None:
            # Try sending a newline to wake up the shell
            send(fd, "")
            m, buf = read_until(fd, re.compile(r"canq> "), time.monotonic() + 3)
            text_all += buf
        if m is None:
            os.close(fd)
            print("error: shell prompt 'canq> ' never seen (try without --skip-boot after reset)", file=sys.stderr)
            return 1
        print(f"  ok   shell prompt found")
    else:
        # Normal mode: capture fresh boot. User must press reset when prompted.
        print(f"capturing {args.port} @ {args.baud}; press board reset now...")
        deadline = time.monotonic() + args.timeout

        for name, pattern in BOOT_CHECKS:
            m, buf = read_until(fd, pattern, deadline)
            text_all += buf
            if m is None:
                failures.append(f"boot keyword never seen: {name} ({pattern.pattern})")
                print(f"  FAIL {name}")
                break
            print(f"  ok   {name}: {m.group(0).strip()}")
            deadline = time.monotonic() + args.timeout

        if failures:
            os.close(fd)
            for f in failures:
                print(f"error: {f}", file=sys.stderr)
            return 1

        # Wait for the shell prompt, then run the command checks.
        m, buf = read_until(fd, re.compile(r"canq> "), deadline)
        text_all += buf
        if m is None:
            os.close(fd)
            print("error: shell prompt 'canq> ' never seen", file=sys.stderr)
            return 1

    # Run shell command checks.
    for cmd, expect_name, pattern in SHELL_CHECKS:
        send(fd, cmd)
        deadline = time.monotonic() + args.timeout
        m, buf = read_until(fd, pattern, deadline)
        text_all += buf
        if m is None:
            failures.append(f"shell '{cmd}': expected {expect_name}")
            print(f"  FAIL shell {cmd}")
        else:
            print(f"  ok   shell {cmd}: {m.group(0).strip()}")

    os.close(fd)

    # Dump the full capture for evidence.
    out = Path("/build/non-tmp/opencode/hil_smoke_capture.log")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_bytes(text_all)
    print(f"capture written to {out}")

    if failures:
        for f in failures:
            print(f"error: {f}", file=sys.stderr)
        return 1
    print("HIL smoke test PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
