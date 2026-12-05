# Interactive shell on Canq

**Status: implemented.**  The external initramfs boots BusyBox 1.38.0 as a
dynamically linked riscv64 musl `/bin/sh`.  The shell runs in U-mode with a
prompt, accepts keyboard input from the 16550 UART, executes BusyBox applets,
and creates pipelines and redirections.  This is the next milestone after
Clang; it turns the kernel into a usable interactive target rather than only
a fixed self-test.

## What works

- **Console input**: `read(0)` polls the UART, echoes typed characters,
  handles backspace, converts CR to newline, handles Ctrl-D as EOF and Ctrl-C
  as an interrupt line reset.  Input is line-buffered by the kernel.
- **Processes**: BusyBox `fork`/`vfork` arrive as Linux `clone`; Canq copies
  the address space and starts the child after the `ecall` with `a0 = 0`.
  `execve` preserves the working directory and inheritable file descriptors.
  `wait4` reports Linux-encoded exit statuses.
- **Paths**: per-address-space `chdir`/`fchdir`/`getcwd`, relative path
  resolution, `.`/`..`, and `openat`/`fstatat`/`faccessat`/`unlinkat`/
  `renameat2` support with a directory fd.
- **External commands**: `/bin/sh`, `/bin/busybox` and BusyBox applet names
  (`ls`, `cat`, `grep`, `pwd`, `cp`, `rm`, ...) are staged in the external
  initramfs.  `/bin/sh` is the BusyBox binary itself.
- **Pipelines**: Linux `pipe2`, `dup`/`dup3`, `F_DUPFD` and a fixed pool of
  eight 4 KiB pipes.  `cmd1 | cmd2` and input/output redirection work.
- **Directories**: `getdents64` enumerates archive-implied directories and
  the tmpfs; `ls`, `ls -l`, and `ls / | grep bin` work.
- **tmpfs**: `/tmp` supports create/truncate/append, write/read, rename,
  unlink and exec of a linked image.

## Running it

Build the external initramfs (Clang, `ld.lld`, BusyBox, musl development
files) and start QEMU with the shell boot argument:

```sh
scripts/fetch-clang.sh /tmp/opencode/clang-apks
CANQ_CLANG_APKS=/tmp/opencode/clang-apks \
    CANQ_CLANG_WORK=/tmp/opencode/canq-shell \
    scripts/clang-smoke.sh
CANQ_INITRD=/tmp/opencode/canq-shell/initramfs.cpio \
    CANQ_SHELL=1 ./run.sh
```

The first command builds and verifies the external archive; the second boots
it and waits at the shell prompt.

The automated driver prepares the same archive and drives the session over
QEMU stdin/stdout:

```sh
CANQ_CLANG_APKS=/tmp/opencode/clang-apks scripts/shell-smoke.sh
```

It sends a scripted session and checks the prompt, `cd`, redirection,
`ls -l`, a pipeline, `grep`, the exit status and `ALL TESTS PASSED`.

Observed output:

```text
[user] shell: interactive shell ready
sh: can't access tty; job control turned off
~ # echo shell-interactive-ok
shell-interactive-ok
~ # cd /tmp
/tmp # echo redirection-ok > test.txt
/tmp # cat < test.txt
redirection-ok
/tmp # ls -l /tmp
total 11
-rw-r--r--    1 0        0             8664 Jan  1 00:00 hello
-rw-r--r--    1 0        0             1736 Jan  1 00:00 hello.o
-rw-r--r--    1 0        0               15 Jan  1 00:00 test.txt
/tmp # echo pipeline-ok | cat
pipeline-ok
/tmp # ls / | grep bin
bin
/tmp # exit 0
[user] shell: interactive /bin/sh exited cleanly
ALL TESTS PASSED
```

## Kernel pieces

- `src/console.rs`: UART receive polling and canonical line input.
- `src/pipe.rs`: fixed pipe pool with reader/writer reference counts.
- `src/mm.rs`: directory fds, `getdents64` state, pipe refs, cwd, fd
  duplication/inheritance, and the descriptor table.
- `src/fs.rs`: archive-implied directory enumeration.
- `src/tmpfs.rs`: flat `/tmp` files and directory entries.
- `src/user.rs`: Linux `clone`/`pipe2`/`getdents64`/`chdir`/`wait4` and path
  resolution, plus the optional interactive-shell launch path.
- `run.sh` passes `canq.shell` through QEMU `-append`; `main.rs` starts the
  shell after the self-tests when that boot argument is present.

## Limitations

- The shell is only in the external initramfs; `make verify` uses the small
  embedded archive and skips it.
- There is no tty ioctl or job control.  BusyBox prints
  `can't access tty; job control turned off`; background jobs, Ctrl-Z and
  process groups are not implemented.
- There is no signal delivery, so Ctrl-C resets the input line instead of
  sending SIGINT to the foreground process.
- `clone` with `CLONE_VM`/`CLONE_VFORK` is modelled as a private fork.  That
  is sufficient for BusyBox process spawning but not for shared-mm threads.
- The fixed pool has eight 4 KiB pipes; a writer blocks/yields when a pipe is
  full, and a reader sees EOF when all write ends close.
- `mkdir`, `mount`, `/proc` and applets that need them (`ps`, `top`, ...) are
  not supported.  The root initramfs is read-only; `/tmp` is flat and is lost
  on reboot.
- The 64-entry VMA table and 1 GiB user window are unchanged limits.

## Next steps

1. Terminal `termios` ioctls plus process groups/signals for job control.
2. `mkdirat`, larger/growable tmpfs and a writable overlay if applets need it.
3. `clone` with actual shared memory for threads, and futex support.
4. `/proc` entries used by BusyBox (`/proc/self/exe`, `/proc/mounts`, ...).
5. Run a shell script and the BusyBox test suite under the external initramfs.
