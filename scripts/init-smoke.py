#!/usr/bin/env python3
"""Boot Canq under /sbin/init twice and check init plus /persist survival."""
import os
import select
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
USER_DISK = os.environ.get("CANQ_DISK")
DISK = USER_DISK or "/tmp/opencode/canq-init-smoke.img"


def run_boot(commands, timeout):
    env = dict(os.environ)
    env["CANQ_INIT"] = "1"
    env["CANQ_DISK"] = DISK
    env.setdefault("CANQ_TIMEOUT", "120")
    proc = subprocess.Popen(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    out = bytearray()
    started = None
    index = 0
    next_command = None
    deadline = time.time() + timeout
    try:
        while True:
            if time.time() > deadline:
                print("init-smoke: timeout", file=sys.stderr)
                return None
            ready, _, _ = select.select([proc.stdout], [], [], 0.2)
            if ready:
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    break
                out.extend(chunk)
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
            if next_command is None and b"[init] starting shell" in out:
                started = time.time()
                next_command = started + 1.5
            if next_command is not None and index < len(commands):
                if time.time() >= next_command:
                    payload, delay = commands[index]
                    try:
                        proc.stdin.write(payload)
                        proc.stdin.flush()
                    except BrokenPipeError:
                        break
                    index += 1
                    next_command = time.time() + delay
            if proc.poll() is not None:
                break
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait()
    return out.decode(errors="replace"), proc.returncode


def main():
    if not os.environ.get("CANQ_INITRD"):
        sys.exit("set CANQ_INITRD to the external initramfs")
    if USER_DISK is None and os.path.exists(DISK):
        os.unlink(DISK)
    timeout = float(os.environ.get("CANQ_TIMEOUT", "120"))
    first = [
        (b"echo init-shell-ok\n", 0.8),
        (b"cat /etc/rcS\n", 0.8),
        (b"echo persist-one > /persist/boot.txt\n", 0.8),
        (b"cat /persist/boot.txt\n", 0.8),
        # Exercise the UART RX interrupt's signal path through the
        # foreground process group.
        (b"sleep 100\n", 1.5),
        (b"\x03", 0.8),
        # The command line echoes the expression, not the result; checking
        # after-42 proves the shell actually ran the post-interrupt command.
        (b"echo after-$((6*7))\n", 0.8),
        (b"exit 0\n", 1.0),
    ]
    second = [
        (b"cat /persist/boot.txt\n", 0.8),
        (b"echo second-boot-ok\n", 0.8),
        (b"exit 0\n", 1.0),
    ]
    result = run_boot(first, timeout)
    if result is None:
        return 1
    text1, status1 = result
    result = run_boot(second, timeout)
    if result is None:
        return 1
    text2, status2 = result
    ok = (
        status1 == 0
        and status2 == 0
        and "canq init: rcS" in text1
        and "init-shell-ok" in text1
        and "persist-one" in text1
        and "after-42" in text1
        and "persist-one" in text2
        and "second-boot-ok" in text2
        and "ALL TESTS PASSED" in text1
        and "ALL TESTS PASSED" in text2
        and "INIT FAILED" not in text1 + text2
    )
    if not ok:
        print("init-smoke: failed", file=sys.stderr)
        return 1
    print("init-smoke: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
