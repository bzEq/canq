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
with colour bars; `arch/x86_64/display-check.py` verifies the QMP screenshot.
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
screenshot.  A GTK3 demo and the full XFCE stack also run: the panel,
xfwm4, xfdesktop, a decorated GTK window, a Thunar file manager and
xfce4-terminal with a working PTY are all visible on the framebuffer.  Xorg
uses the full 1280x800 Limine mode, and the demo tiles Thunar and the GTK
window on the left with the terminal filling the right column.  PS/2 evdev input (`/dev/event0/1`)
drives the Xorg evdev driver, and `/dev/ptmx` plus `/dev/pts/N` back
xfce4-terminal and shell jobs.  `xfce-check.py` verifies the panel, window and terminal colours in a
QMP screenshot.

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
shell; `arch/x86_64/check.sh` still passes.

Current state: `build.sh` builds a no_std Rust `/init` plus an assembly
`/hello`, packs them and `/motd` in a newc CPIO module and boots it.  The init
reads `/motd`, forks, execs `/hello`, waits for status 7 and exits with status
42; the smoke test checks all of it.  Anonymous mappings and `brk` are in
place, and the optional `user/fetch-alpine.sh` probe runs static and dynamic
musl BusyBox.  The dynamic loader and file-backed mappings work, a writable
overlay covers the directories Xorg expects, `/dev/fb0` is available, and
clone/futex threads, signals, sockets and poll/epoll work.  Xorg's fbdev
driver runs and clients can draw windows.  Evdev input, PTYs and the
D-Bus/GTK/XFCE stack followed; the remaining desktop work is listed below.

Blocking waits no longer spin: `poll`, `select`, `epoll_wait`, `wait4`,
socket accept/read and `nanosleep` register a wait generation and sleep until
a socket, PTY, PS/2, eventfd/timerfd, signal or child-exit notification, with
timeouts armed in PIT ticks.  After starting the desktop the BSP enters the
scheduler idle loop instead of yielding in a busy loop, so an idle demo no
longer keeps a host core busy.  `/bin/block-check` runs at boot and verifies
the poll/epoll/wait4 wakeups and timed sleeps.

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

The platform-neutral VFS, tmpfs, devfs, procfs and socket code in `arch/riscv64/src/`
should be moved behind an x86_64 arch layer rather than reimplemented.

### 4. Devices

- `/dev/fb0` on the Limine framebuffer with the fbdev ioctls and shared mmap.
  Xorg's fbdev driver probes and drives it today.
- Evdev nodes (`/dev/event0`, `/dev/event1`) with the EVIOC capability
  ioctls and per-device event rings.  The x86_64 backend is the q35 i8042
  PS/2 controller: the keyboard reports EV_KEY and the mouse reports absolute
  EV_ABS coordinates plus buttons, matching the virtio-tablet setup used by
  the RISC-V desktop.  `/dev/input` enumeration is still missing.
- PTYs for `xterm` and terminal applications.  `/dev/ptmx` allocates a
  master, `/dev/pts/N` opens the slave, and `/dev/tty` follows the process
  controlling terminal (set by `TIOCSCTTY` or by opening a slave without
  `O_NOCTTY`).  There is no full line discipline yet; a minimal ECHO path
  covers terminals that leave echo enabled.
- PCI enumeration on q35 and virtio-input (modern or legacy PCI) as a later
  alternative to PS/2 input.
- UART RX interrupts, PIT/HPET/LAPIC timekeeping and an RTC.
- Block storage later; the desktop image can boot entirely from the initramfs.

### 5. Desktop

- Xorg with the fbdev driver, XKB data, fonts and the `gtk-window` helper.
- Session D-Bus, xfconfd, xfwm4, xfce4-panel, xfdesktop and the GTK stack
  from the x86_64 package set.  `arch/x86_64/xfce-image.py` builds the image and
  `arch/x86_64/xfce-check.py` runs the QMP screenshot check.
- `arch/x86_64/xfce-rcS.sh` starts the panel, WM and desktop directly instead of
  through `xfce4-session`: the session manager tears its ICE session down
  after the emulated startup timeout and takes the panel and WM with it.
- gdk-pixbuf on Alpine edge delegates decoding to glycin, whose helper needs
  `SCM_RIGHTS` descriptor passing that the x86_64 port does not implement
  yet.  The image overlays Alpine 3.21 gdk-pixbuf (native PNG/JPEG loaders)
  and preloads `helpers/gdkpixbuf-compat.c` for the two cairo/X11 helpers
  that build omits.
- `xfce4-terminal` runs through VTE: the demo session types into a real shell
  over a PTY.  Thunar opens a file manager window over `/tmp/home/Desktop`.
  `xplace` sets each window's geometry after it is reparented, so the demo
  has a fixed tiled layout instead of cascading placements.
  Drag/drop and clipboard fd passing still need `SCM_RIGHTS` support.

Acceptance: `scripts/xfce-smoke.py` under QEMU q35 photographs the XFCE
desktop, and the interactive test types into xfce4-terminal.

## Milestones

| Milestone | Kernel/userland | Test | Status |
| --- | --- | --- | --- |
| M1 | Limine initramfs + ELF64 + serial init | `arch/x86_64/check.sh` | done |
| M2 | descriptors, VFS, shell | `shell-smoke` equivalent | done |
| M3 | ramfb + evdev + Xorg | `CANQ_XORG=1 ./build.sh` + `xorg-check.py` | done |
| M4 | D-Bus + GLib + GTK | `CANQ_GTK=1 ./build.sh` + `gtk-check.py` | done |
| M5 | XFCE panel, WM, desktop, Thunar, xfce4-terminal | `CANQ_XFCE=1 ./build.sh` + `xfce-check.py` | done |

## Building the desktop images

The package caches live under `arch/x86_64/target/*-apks`.  On a fresh tree,
populate them with the shared xorg fetcher plus the package lists:

```sh
scripts/fetch-xorg.sh
cd x86_64
./fetch-apks.sh gtk-packages.txt target/gtk-apks
./fetch-apks.sh xfce-packages.txt target/xfce-apks
./fetch-apks.sh legacy-packages.txt target/legacy-apks v3.21
```

Then build and run the checks:

```sh
CANQ_XORG=1 ./build.sh && python3 xorg-check.py
CANQ_GTK=1 ./build.sh && python3 gtk-check.py
CANQ_XFCE=1 ./build.sh && CANQ_XFCE_DELAY=25 python3 xfce-check.py
CANQ_XFCE=1 ./build.sh && python3 input-check.py
./check.sh
```

For an interactive demo, `./xfce-demo.sh` boots the same ISO with a VNC
display on `0.0.0.0:1` by default, so another machine on the LAN can
connect without a password (override with `CANQ_DEMO_DISPLAY=gtk` or
`CANQ_DEMO_VNC`).

### Guest clang toolchain

`CANQ_XFCE_CLANG=1 ./xfce-demo.sh` adds Alpine's clang/LLVM/lld packages
from `xfce-clang-packages.txt` and points `/usr/bin/ld` at `ld.lld`; the
binutils package also provides `ld.bfd` as a fallback.  The pinned musl
headers and `libc.a` let the guest link programs on its own.  The toolchain
aliases are pruned before packing because the initramfs writer resolves
symlinks; the image grows from about 215 MiB to about 630 MiB.

The image ships `/root/pingpong.c`, a pthread mutex/condvar ping-pong.  In
the guest terminal:

```sh
cd /root
clang -pthread pingpong.c -o /tmp/pingpong
/tmp/pingpong
```

Both the default `ld.lld` and `clang -fuse-ld=bfd` link and run the sample.
The guest linker relies on writable overlay files supporting `pwrite64`,
seeks past EOF, and writable `MAP_SHARED` mappings.

`CANQ_XFCE_DELAY` is measured from the `xfce-smoke: ready` marker, after the
panel, WM, desktop, GTK window and xfce4-terminal have been launched.
`input-check.py` waits for xfce4-terminal to map, types `echo input-check`
through QMP, and requires the terminal contents to change in a second QMP
screenshot; that covers PS/2 input, Xorg evdev, VTE, the PTY and the shell.

## Remaining gaps

- `SCM_RIGHTS` descriptor passing is not implemented on x86_64.  The desktop
  does not need it for the current demo (gdk-pixbuf is overlaid with a native
  build to avoid glycin), but clipboard/drag-drop file transfer does.
- The PTY has byte queues and a minimal ECHO path but no complete line
  discipline: canonical mode, erase/kill editing and signal-generating
  control characters are still missing.
- The demo starts the panel, WM and desktop directly.  `xfce4-session` and
  its ICE authentication are not used.
- Input is the q35 PS/2 controller.  PCI enumeration and virtio-input would
  match the RISC-V device model more closely.
- D-Bus activation used to wedge the session bus: the activation babysitter
  blocks in `poll` waiting for SIGCHLD, and the kernel neither delivered
  SIGCHLD nor preserved the x86-64 red zone in signal frames.  Child exit now
  signals the parent, blocking `poll`/`epoll`/`wait4`/socket calls return
  `EINTR` for pending signals, and the signal frame starts below the 128-byte
  red zone.  `xfce-rcS.sh` runs `sigchld-check` at boot, and the Thunar
  file-manager service files are enabled again.
- `execve` now resets caught signal dispositions to `SIG_DFL` (ignored signals
  stay ignored, as on Linux).  Before this, a shell's SIGCHLD handler was
  inherited by GTK clients; the first child exit jumped into the shell's code
  at the same PIE address and killed Thunar or xfce4-terminal.  The startup
  retries remain only as a safety net.

## Order of work

1. Keep the current embedded-image tests green while the ELF/initramfs path
   is built beside them.
2. Add user-memory validation and the Linux syscall table on x86_64.
3. Port the minimum VFS/tmpfs layer and run a static musl `init`.
4. Add ramfb and virtio-input, then bring up Xorg.
5. Reuse the RISC-V desktop image scripts with x86_64 Alpine packages.
