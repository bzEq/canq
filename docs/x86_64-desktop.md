# XFCE on x86_64: enablement plan

**Status:** milestone M1 is in place and the first VFS layer works.  The
x86_64 boot path has a process table with `fork`/`wait4`/`execve`/`exit`, a
Linux x86_64 syscall ABI, COW address spaces, per-CPU scheduling and TLB
shootdown, and loads a static ELF64 `/init` from a Limine initramfs with a
Linux-style initial stack.  A read-only initramfs VFS with per-process
descriptors serves `openat`/`read`/`close`/`lseek`/`fstat`/`getdents64`, and
`execve` loads ELF files by path.  Anonymous `mmap`, lazy page allocation,
`mprotect`/`munmap`, file-backed private mappings and `brk` work.  `execve`
passes real `argv`/`envp` and
an unhandled user fault only kills the task.  Alpine's static musl BusyBox
runs through the VFS, prints `echo` output and executes `sh -c 'echo
shell-ok'`, which validates the initial Linux process ABI and the shell
startup path.  A second probe loads Alpine's dynamic PIE BusyBox with musl's
`ld-musl-x86_64.so.1` as PT_INTERP, so the real dynamic loader path works.
A `jq --version` probe then loads `libjq` and `libonig` as shared libraries
through file-backed `MAP_FIXED` mappings.  Anonymous faults return zeroed
pages and each task has its own FXSAVE area, matching Linux allocator and
floating-point expectations.  The Limine framebuffer is mapped and painted
with colour bars; `x86_64/display-check.py` verifies the QMP screenshot.
`/dev/fb0` provides the fbdev ioctls and a shared physical mapping, which is
the display interface Xorg's fbdev driver expects.  A writable overlay
provides `/tmp`, `/run`, `/var` and `/dev` files with `mkdir`/`rmdir`/
`unlink`, and `/dev/null`/`/dev/zero` behave as expected.  Threads created
with `clone` share the address space and file table, and futex wait/wake
backs musl's pthread primitives.  Signal handlers receive a Linux x86_64
`rt_sigframe` and `rt_sigreturn` restores the interrupted context.  AF_UNIX
sockets, pipes, poll/select/epoll and nonblocking descriptors work, and
Xorg 21.1 runs with the fbdev driver on `/dev/fb0`.  `xorg-check.py` starts
Xorg, sets a red root with `xsetroot` and verifies an `xev` window in a QMP
screenshot.  Input drivers and the XFCE/GTK stack are still missing, so the
XFCE image cannot run yet.

The RISC-V port already boots a session-managed XFCE 4.20 desktop; see
[`desktop.md`](desktop.md).  The x86_64 goal is the same desktop with x86_64
Alpine packages.  This document tracks the missing layers and their
acceptance tests.

## Workstreams

### 1. Initial userland

- Parse the Limine module list and expose the initramfs as a boot module.
- Extract an uncompressed `newc` CPIO archive into an in-memory tmpfs.
- Load a statically linked ELF64 image: validate the header, map `PT_LOAD`
  segments with the right permissions, build `argv`/`envp`/`auxv` and enter
  at `e_entry`.
- Generate an x86_64 initramfs with a static musl init, a shell and coreutils.

Acceptance: a Linux ABI `init` writes to the serial console and starts a
shell; `x86_64/check.sh` still passes.

Current state: `build.sh` builds a no_std Rust `/init` plus an assembly
`/hello`, packs them and `/motd` in a newc CPIO module and boots it.  The init
reads `/motd`, forks, execs `/hello`, waits for status 7 and exits with status
42; the smoke test checks all of it.  Anonymous mappings and `brk` are in
place, and the optional `user/fetch-alpine.sh` probe runs static and dynamic
musl BusyBox.  The dynamic loader and file-backed mappings work, a writable
overlay covers the directories Xorg expects, `/dev/fb0` is available, and
clone/futex threads, signals, sockets and poll/epoll work.  Xorg's fbdev
driver runs and clients can draw windows.  The next steps are evdev input,
PTYs for xterm, and the D-Bus/GTK/XFCE stack.

### 2. Linux syscall ABI

The x86_64 `syscall` instruction uses the Linux register convention
(`rax` = number, `rdi`/`rsi`/`rdx`/`r10`/`r8`/`r9` = arguments).  Required
groups, roughly in dependency order:

- Memory: `brk`, `mmap`, `munmap`, `mprotect`, `mremap`, `madvise`,
  `membarrier`, `arch_prctl` (FS/GS base), `set_tid_address`, `rseq`.
- Descriptors: `openat`, `read`, `write`, `readv`/`writev`, `close`, `lseek`,
  `fstat`/`newfstatat`, `getdents64`, `fcntl`, `dup3`, `pipe2`, `ioctl`.
- Processes: `fork`/`vfork`/`clone`, `execve`, `wait4`, `exit_group`,
  `getpid`/`getppid`, `getuid`/`getgid`, `kill`.
- Time and waiting: `clock_gettime`, `nanosleep`, `poll`/`ppoll`,
  `epoll_create1`/`epoll_ctl`/`epoll_pwait`, `eventfd2`, `timerfd_create`,
  `futex`, `sched_yield`.
- Signals: `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `tgkill`.
- IPC: AF_UNIX sockets, `sendmsg`/`recvmsg`, `shutdown`, `socketpair`, and
  memfd/shm for Xorg and D-Bus.

Acceptance: the RISC-V syscall smoke programs compile for x86_64 and pass.

### 3. Filesystems

- Initramfs-backed tmpfs with create/unlink/mkdir/rename/hard-link support.
  The x86_64 overlay currently supports regular files, directories,
  `mkdir`/`rmdir`/`unlink` and truncate; symlinks and rename are pending.
- `/dev` nodes for the console, framebuffer, evdev and PTYs.  `/dev/fb0`,
  `/dev/null` and `/dev/zero` are present.
- A procfs subset for `/proc/self`, `/proc/cmdline` and `/proc/mounts`.

The platform-neutral VFS, tmpfs, devfs, procfs and socket code in `src/`
should be moved behind an x86_64 arch layer rather than reimplemented.

### 4. Devices

- `/dev/fb0` on the Limine framebuffer with the fbdev ioctls and shared mmap.
  Xorg's fbdev driver probes and drives it today.
- Virtual evdev nodes (`/dev/event0`, `/dev/event1`) with the EVIOC
  capability ioctls and an event ring, plus `/dev/input` enumeration.  The
  Xorg `evdev` driver is already in the image but has no nodes to open.
- PTYs for `xterm` and terminal applications.
- PCI enumeration on q35 and virtio-input (modern or legacy PCI) as a later
  alternative to virtual evdev; PS/2 keyboard/mouse as a fallback.
- UART RX interrupts, PIT/HPET/LAPIC timekeeping and an RTC.
- Block storage later; the desktop image can boot entirely from the initramfs.

### 5. Desktop

- Xorg with the fbdev driver, XKB data, fonts and the `gtk-window` helper.
- Session D-Bus, xfconfd, xfwm4, xfce4-panel, xfdesktop, Thunar and
  xfce4-terminal from the x86_64 package set.
- Port `scripts/xfce-initramfs.py` and `scripts/xfce-smoke.py` to select an
  architecture, then add `x86_64/Makefile` targets mirroring `make
  xfce-smoke`/`xfce-interactive`.

Acceptance: `scripts/xfce-smoke.py` under QEMU q35 photographs the XFCE
desktop, and the interactive test types into xfce4-terminal.

## Milestones

| Milestone | Kernel/userland | Test |
| --- | --- | --- |
| M1 | Limine initramfs + ELF64 + serial init | `x86_64/check.sh` |
| M2 | descriptors, VFS, shell | `shell-smoke` equivalent |
| M3 | ramfb + evdev + Xorg | `xorg-smoke` equivalent |
| M4 | D-Bus + GLib + GTK | `gtk-smoke` equivalent |
| M5 | XFCE session, panel, WM, terminal | `xfce-smoke` equivalent |

## Order of work

1. Keep the current embedded-image tests green while the ELF/initramfs path
   is built beside them.
2. Add user-memory validation and the Linux syscall table on x86_64.
3. Port the minimum VFS/tmpfs layer and run a static musl `init`.
4. Add ramfb and virtio-input, then bring up Xorg.
5. Reuse the RISC-V desktop image scripts with x86_64 Alpine packages.
