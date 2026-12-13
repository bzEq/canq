#!/usr/bin/env python3
"""Boot Canq with an external initramfs and drive the interactive /bin/sh."""
import hashlib
import os
import select
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
USER_ELF = os.path.join(
    ROOT, "user", "target", "riscv64gc-unknown-none-elf", "release", "canq-user"
)


def check_initramfs_user(initrd):
    """Reject an external image whose /bin/canq-user predates the kernel.

    The kernel self-test execs /bin/canq-user, so a stale test binary can
    make an old ABI check (for example the pre-JIT W|X negative test) fail
    long before the shell starts.  shell-smoke.sh always rebuilds the image;
    this check turns a confusing kernel panic into a clear harness error.
    """
    if not os.path.isfile(USER_ELF):
        return True
    with open(initrd, "rb") as archive:
        result = subprocess.run(
            ["cpio", "-i", "--to-stdout", "bin/canq-user"],
            stdin=archive,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    if result.returncode != 0:
        return True
    with open(USER_ELF, "rb") as current:
        expected = hashlib.sha256(current.read()).digest()
    if hashlib.sha256(result.stdout).digest() == expected:
        return True
    print(
        "shell-smoke: initramfs /bin/canq-user does not match the current build",
        file=sys.stderr,
    )
    print(
        "shell-smoke: rebuild it with scripts/shell-smoke.sh before booting",
        file=sys.stderr,
    )
    return False


def main():
    initrd = os.environ.get("CANQ_INITRD")
    if not initrd:
        sys.exit("set CANQ_INITRD to the external initramfs")
    if not check_initramfs_user(initrd):
        return 2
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
    # (payload, delay before the next command)
    commands = [
        (b"echo shell-interactive-ok\n", 0.9),
        (b"cd /tmp\n", 0.9),
        (b"echo redirection-ok > test.txt\n", 0.9),
        (b"cat < test.txt\n", 0.9),
        (b"ls -l /tmp\n", 0.9),
        (b"echo pipeline-ok | cat\n", 0.9),
        (b"ls / | grep bin\n", 0.9),
        (b"sleep 100\n", 0.9),
        (b"\x03", 0.9),
        (b"echo after-int\n", 0.9),
        (b"sleep 100\n", 0.9),
        (b"\x1a", 0.9),
        (b"bg\n", 0.9),
        (b"jobs\n", 0.9),
        (b"fg\n", 0.9),
        (b"\x03", 1.2),
        (b"echo after-fg\n", 0.9),
        (b"/bin/sh -c \"trap 'echo caught-int' INT; sleep 100\"\n", 2.0),
        (b"\x03", 0.9),
        (b"echo after-trap\n", 0.9),
        (b"cat /proc/version\n", 0.9),
        (b"cat /proc/meminfo\n", 0.9),
        (b"cat /proc/slabinfo\n", 0.9),
        (b"cat /proc/self/status\n", 0.9),
        (b"cat /proc/mounts\n", 0.9),
        (b"ls /dev\n", 0.9),
        (b"ps\n", 1.5),
        (b"mkdir /tmp/vfsdir\n", 0.9),
        (b"cd /tmp/vfsdir\n", 0.9),
        (b"pwd\n", 0.9),
        (b"cd /tmp\n", 0.9),
        (b"echo link-content > /tmp/link-target\n", 0.9),
        (b"ln -s link-target /tmp/link\n", 0.9),
        (b"cat /tmp/link\n", 0.9),
        (b"ls -l /tmp/link\n", 0.9),
        (b"rm /tmp/link /tmp/link-target\n", 0.9),
        (b"rmdir /tmp/vfsdir\n", 0.9),
        (b"echo write-full > /dev/full\n", 0.9),
        (b"mount\n", 0.9),
        (b"echo persist-ok > /persist/shell.txt\n", 0.9),
        (b"cat /persist/shell.txt\n", 0.9),
        (b"mkdir /persist/shelldir\n", 0.9),
        (b"echo persist-nested > /persist/shelldir/file.txt\n", 0.9),
        (b"cat /persist/shelldir/file.txt\n", 0.9),
        (b"ls -l /persist\n", 0.9),
        (b"/bin/sh /test-pthread.sh\n", 6.0),
        (b"echo after-pthread\n", 0.9),
        (b"exit 0\n", 0.9),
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
                    payload, delay = commands[command_index]
                    try:
                        proc.stdin.write(payload)
                        proc.stdin.flush()
                    except BrokenPipeError:
                        break
                    command_index += 1
                    next_command = time.time() + delay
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
        and "Stopped" in shell_output
        and "after-int" in shell_output
        and "after-fg" in shell_output
        and "caught-int" in shell_output
        and "Linux version" in shell_output
        and "Slab:" in shell_output
        and "slabinfo - version: 2.1" in shell_output
        and "size-64" in shell_output
        and "VmallocUsed:" in shell_output
        and "VmRSS:" in shell_output
        and "VmSize:" in shell_output
        and "proc /proc proc" in shell_output
        and "console" in shell_output
        and "PID" in shell_output
        and "/bin/ps" in shell_output
        and "/tmp/vfsdir" in shell_output
        and "link-content" in shell_output
        and "-> link-target" in shell_output
        and "No space left on device" in shell_output
        and "/dev/root on / type initramfs" in shell_output
        and "persist-ok" in shell_output
        and "persist-nested" in shell_output
        and "pfs on /persist type pfs" in shell_output
        and "pthread ok: counter=4 sum=10" in shell_output
        and "after-pthread" in shell_output
        and "can't access tty" not in shell_output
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
