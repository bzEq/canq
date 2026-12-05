#!/usr/bin/env python3
"""Boot Canq with an external initramfs and drive the interactive /bin/sh."""
import os
import select
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def main():
    initrd = os.environ.get("CANQ_INITRD")
    if not initrd:
        sys.exit("set CANQ_INITRD to the external initramfs")
    env = dict(os.environ)
    env["CANQ_INITRD"] = initrd
    env["CANQ_SHELL"] = "1"
    env.setdefault("CANQ_TIMEOUT", "180")
    timeout = float(env["CANQ_TIMEOUT"])
    proc = subprocess.Popen(
        [os.path.join(ROOT, "run.sh")],
        cwd=ROOT,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    out = bytearray()
    commands = [
        b"echo shell-interactive-ok\n",
        b"cd /tmp\n",
        b"echo redirection-ok > test.txt\n",
        b"cat < test.txt\n",
        b"ls -l /tmp\n",
        b"echo pipeline-ok | cat\n",
        b"ls / | grep bin\n",
        b"exit 0\n",
    ]
    deadline = time.time() + timeout
    next_command = None
    command_index = 0
    try:
        while True:
            if time.time() > deadline:
                print("shell-smoke: timeout", file=sys.stderr)
                return 1
            ready, _, _ = select.select([proc.stdout], [], [], 0.2)
            if ready:
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    break
                out.extend(chunk)
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
            if next_command is None and b"interactive shell ready" in out:
                next_command = time.time() + 1.0
            if next_command is not None and command_index < len(commands):
                if time.time() >= next_command:
                    try:
                        proc.stdin.write(commands[command_index])
                        proc.stdin.flush()
                    except BrokenPipeError:
                        break
                    command_index += 1
                    next_command = time.time() + 0.7
            if proc.poll() is not None:
                break
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait()
    text = out.decode(errors="replace")
    shell_output = text.split("interactive shell ready", 1)[-1]
    ok = (
        "shell-interactive-ok" in shell_output
        and "redirection-ok" in shell_output
        and "pipeline-ok" in shell_output
        and "-rw-r--r--" in shell_output
        and "\nbin" in shell_output
        and "interactive /bin/sh exited cleanly" in shell_output
        and "ALL TESTS PASSED" in shell_output
        and proc.returncode == 0
    )
    if ok:
        print("shell-smoke: ok")
        return 0
    print(f"shell-smoke: failed (exit {proc.returncode})", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
