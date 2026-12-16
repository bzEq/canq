# Interactive shell on Canq

**Status: implemented.**  The external initramfs boots BusyBox 1.38.0 as a
dynamically linked riscv64 musl `/bin/sh`.  The shell runs in U-mode with a
prompt, accepts keyboard input from the 16550 UART, executes BusyBox applets,
creates pipelines and redirections, and has working job control.  The VFS
provides `/dev`, `/proc`, tmpfs directories and symlinks, so `ps`, `mount`,
`mkdir -p` and `ln -s` also work.  When `/bin/sh` is missing, the embedded
user program falls back to a small built-in command shell (`help`, `echo`,
`pwd`, `cd`, `ls`, `cat`, `uname`, `ps`, external ELF execution and `exit`);
on VisionFive 2 the kernel restarts the interactive shell if it exits.  See
[`vf2.md`](vf2.md).

## What works

- **Terminal**: `ioctl` implements `TCGETS`, `TCSETS`, `TCSETSW`, `TCSETSF`,
  `TIOCGPGRP`, `TIOCSPGRP` and `TIOCGWINSZ`.  The line discipline supports
  canonical and raw modes, `ECHO`, `ECHOE`, `ECHOK`, `ISIG`, `ICRNL`,
  `VERASE`, `VKILL`, `VEOF`, `VINTR`, `VQUIT` and `VSUSP`.  Software flow
  control and `VMIN`/`VTIME` are not implemented.  A timer-side
  input poll keeps Ctrl-C and Ctrl-Z working even when no task is blocked in
  `read(0)`.  BusyBox's `ESC[6n` cursor query is answered with a fixed
  top-left position.
- **Signals**: `rt_sigaction`, `rt_sigprocmask`, `sigaltstack` and
  `rt_sigreturn`, with a small kernel-installed user trampoline at
  `USER_VDSO_VA`.  Custom handlers run in U-mode and return through the
  trampoline; default actions cover terminate, stop, ignore and continue.
  SIGINT, SIGQUIT, SIGKILL, SIGSEGV, SIGPIPE, SIGCHLD, SIGCONT, SIGSTOP,
  SIGTSTP, SIGTTIN and SIGTTOU are defined.  Blocking console/pipe reads,
  `nanosleep`, `ppoll` and `wait4` return `EINTR` so handlers can run;
  `nanosleep` parks inline on default stop signals so it resumes with the
  remaining time after `bg`.
- **Process groups**: `setpgid`, `getpgid`, `setsid`, `getsid`, `getppid`,
  `kill`, `tkill` and `tgkill`; `kill` accepts positive pids, the caller's
  group (`0`), and negative process-group ids.  The console tracks its
  foreground process group and `SIGTTIN` stops background readers.
- **Console input**: `read(0)` consumes the kernel input queue, echoes typed
  characters, converts CR to newline, and reports EOF for Ctrl-D.
- **Processes**: BusyBox `fork`/`vfork` arrive as Linux `clone`; Canq copies
  the address space and starts the child after the `ecall` with `a0 = 0`.
  `execve` preserves the working directory and inheritable file descriptors,
  and resets handled signal dispositions.  `wait4` reports Linux-encoded
  exit, stop (`WUNTRACED`) and continue (`WCONTINUED`) statuses and wakes on
  SIGCHLD.
- **Paths**: per-address-space `chdir`/`fchdir`/`getcwd`, relative path
  resolution, `.`/`..`, and `openat`/`fstatat`/`faccessat`/`unlinkat`/
  `renameat2` support with a directory fd.
- **External commands**: `/bin/sh`, `/bin/busybox` and BusyBox applet names
  (`ls`, `cat`, `grep`, `pwd`, `cp`, `rm`, ...) are staged in the external
  initramfs.  `/bin/sh` is the BusyBox binary itself.
- **Pipelines**: Linux `pipe2`, `dup`/`dup3`, `F_DUPFD` and a fixed pool of
  eight 4 KiB pipes.  `cmd1 | cmd2` and input/output redirection work.
- **Threads**: Linux `clone` with `CLONE_THREAD` shares the address space,
  TLS, fd table and cwd; `futex` WAIT/WAKE/REQUEUE, `exit_group` and
  `CLONE_CHILD_CLEARTID` support musl pthread mutexes, condition variables
  and joins.  The external test builds and runs a four-thread C program.
- **Virtual filesystems**: `/dev/null`, `/dev/zero`, `/dev/full`,
  `/dev/console`, `/dev/tty`, `/dev/random` and `/dev/urandom`; generated
  `/proc/{version,cpuinfo,meminfo,mounts,stat,uptime}` and per-pid
  `stat`/`cmdline`/`status`/`comm`, `exe`/`cwd`/`fd` symlinks, and a
  `task` directory listing every group thread.  `mkdirat`, `unlinkat`,
  `symlinkat` and `readlinkat` operate on a tmpfs with explicit directories
  and symlinks.  `/persist` is a disk-backed store that survives reboots and
  supports the same operations.  See [`docs/vfs.md`](vfs.md) and
  [`docs/persist.md`](persist.md).
- **Display**: `canq.gfx` starts a ramfb/input test; `CANQ_GFX=1 ./run.sh`
  exposes QEMU's VNC display and virtio keyboard/tablet.  See
  [`docs/desktop.md`](desktop.md).
- **IPC mounts**: `/run` and `/dev/shm` are writable tmpfs mounts; Unix
  sockets can be bound below `/tmp` and are visible to `stat`/`unlink`.
  See [`ipc.md`](ipc.md).
- **Init**: the `canq.init` boot argument starts `/sbin/init`, which reads
  `/etc/init.conf`, runs `sysinit`/`once` commands through fork/exec/wait,
  starts an interactive shell, and exits with its status.  `/etc` comes from
  the initramfs; `/persist` is the writable persistent area.
- **Job control**: `cmd &`, Ctrl-Z, `jobs`, `fg`, `bg` and `kill %1` work.
  A stopped job is reported through `wait4` and resumed with SIGCONT; Ctrl-C
  terminates the foreground group, and shell pipelines get their own group.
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
`ls -l`, a pipeline, `grep`, Ctrl-C, Ctrl-Z, `bg`, `jobs`, `fg`, a custom
SIGINT handler, `/dev`, `/proc`, `ps`, `mount`, `mkdir -p`, symlinks,
`/persist` nesting, a musl pthread program, the exit status and
`ALL TESTS PASSED`.  It then runs two init boots against the same disk image
and checks that a file written through `/persist` survives the reboot.

The external archive embeds `/bin/canq-user`, which the kernel self-test
execs.  Rebuild the archive with `scripts/shell-smoke.sh` after changing the
user test ABI; `shell-smoke.py` rejects an archive whose copy does not match
the current build, rather than letting a stale negative test fail inside the
kernel.

Observed output:

```text
[user] shell: interactive shell ready
[user] shell: starting interactive /bin/sh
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
/tmp # sleep 100
^C
/tmp # echo after-int
after-int
/tmp # sleep 100
^Z
[1]+  Stopped                    sleep 100
/tmp # bg
[1] sleep 100
/tmp # jobs
[1]+  Running                    sleep 100
/tmp # fg
sleep 100
^C
/tmp # echo after-fg
after-fg
/tmp # exit 0
[user] shell: interactive /bin/sh exited cleanly
ALL TESTS PASSED
```

## Kernel pieces

- `arch/riscv64/src/console.rs`: UART RX top half and software ring, a HIGH-priority
  `console-rx` kernel thread for termios and signal characters, the input
  queue, canonical/raw line discipline, polled TX and the terminal-query
  reply.
- `arch/riscv64/src/tty.rs`: termios defaults and the foreground process group.
- `arch/riscv64/src/signal.rs`: signal state, delivery, the custom signal frame and
  `rt_sigreturn`.
- `arch/riscv64/src/pipe.rs`: fixed pipe pool with reader/writer reference counts and
  poll readiness.
- `arch/riscv64/src/mm.rs`: directory fds, `getdents64` state, pipe refs, cwd, fd
  duplication/inheritance, and the descriptor table.
- `arch/riscv64/src/fs.rs`: archive-implied directory enumeration.
- `arch/riscv64/src/tmpfs.rs`: 16-entry tmpfs with files, directories and symlinks.
- `arch/riscv64/src/vfs.rs`: mount dispatch, path normalization, symlink following.
- `arch/riscv64/src/devfs.rs`: `/dev` device nodes.
- `arch/riscv64/src/procfs.rs`: generated `/proc` system and per-pid files.
- `arch/riscv64/src/sched.rs`: task registry, process-group ids, stopped-task state,
  signal dispositions and SIGCHLD generation.
- `arch/riscv64/src/user.rs`: Linux syscall dispatch, `ioctl`, signal syscalls,
  process-group syscalls, `ppoll`, `nanosleep`, `wait4` options, path
  resolution, and the optional interactive-shell launch path.
- `run.sh` passes `canq.shell` through QEMU `-append`; `main.rs` starts the
  shell after the self-tests when that boot argument is present.

## Limitations

- The full POSIX shell is only in the external initramfs; `make verify` uses
  the small embedded archive.  The built-in fallback shell supports single
  commands only (no pipelines, redirection, scripts or job control).
- The signal frame is Canq's compact format, not the Linux `ucontext`; it
  carries general registers, `sepc`, `sstatus` and the saved mask.  Floating
  point state is preserved by the scheduler across the handler, but is not
  placed in the frame.  `SA_SIGINFO`, `SA_RESTART`, `SA_ONSTACK` and
  `sigaltstack` storage are not implemented.
- A stopped process that receives SIGTERM keeps the signal pending until it
  is continued, matching Linux; use `kill -9` to destroy a stopped job.
  SIGTTOU/TOSTOP is not implemented, so background writes are allowed.
- There is one global console and termios state.  `console`/`tty` opens use
  the same line discipline as fd 0..2, including `O_RDWR`.
- Linux `CLONE_THREAD` shares the address space and runs musl pthreads.
  BusyBox `vfork` (`CLONE_VM|CLONE_VFORK` without `CLONE_THREAD`) is modelled
  as a private fork.  `fork`/`execve` reject multithreaded processes.  Signal
  dispositions are copied per thread rather than shared, and the group
  leader is reapable before the last thread exits.
- The fixed pool has eight 4 KiB pipes; a writer blocks/yields when a pipe is
  full, and a reader sees EOF when all write ends close.
- Mounts are fixed at boot (no `mount(2)`); BusyBox `mount` lists
  `/proc/mounts`.  `/tmp` is volatile; `/persist` survives reboots but holds
  only 16 entries of 64 KiB in a fixed image and has no journal.  Directory
  renames are not implemented.  `/proc/<pid>/cwd` and `fd` links are readable
  only for the current process.
- The 256-entry VMA table and 1 GiB user window are the current limits.

## Next steps

1. Shared signal dispositions and full Linux thread-group lifetime
   (leader zombie until the last thread exits), plus `fork` from threads.
2. A growable `/persist`, a journal or fsync, hard links on `/persist` and
   directory renames; a writable overlay for `/etc`.
3. Reparent orphans to init and give it full PID-1 lifetime semantics.
4. `SA_SIGINFO`, `SA_RESTART`, alternate signal stacks and Linux-compatible
   signal frames for more demanding userland.
