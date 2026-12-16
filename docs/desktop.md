# Desktop roadmap: from ramfb to XFCE

**Status:** 0.17.0 runs a visible, session-managed XFCE 4.20 desktop on Xorg,
with a session D-Bus, xfconf, xfwm4, the panel and xfdesktop.

## 0.17.0: image and icon loading

gdk-pixbuf 2.44 delegates image decoding to glycin's out-of-process loaders.
Getting them to start, negotiate over their private D-Bus socket and return a
decoded image required several kernel fixes:

- `FD_CLOEXEC` is tracked per descriptor and honored across `execve`, so
  `posix_spawn` can hand exactly the loader socket to the child.  The flag is
  implemented for `openat`, `pipe2`, `eventfd2`, `timerfd_create`, `signalfd4`,
  `epoll_create1`, `dup3` and `fcntl(F_DUPFD_CLOEXEC)`.
- `getsockopt(SO_PEERPIDFD)` returns a pidfd, which zbus uses to identify its
  peer before accepting the handshake.
- memfd sealing (`F_ADD_SEALS`/`F_GET_SEALS`, `F_SEAL_SEAL/SHRINK/GROW/WRITE`)
  is implemented, and a read-only `MAP_PRIVATE` mapping of a memfd is served
  from the shared pages so glycin can inspect its sealed buffer.
- `fsync`, `fdatasync` and `sync` succeed for memfd/tmpfs files instead of
  returning `ENOSYS`.
- `vfork`/`posix_spawn` gets a private address-space copy and the parent
  blocks until the child execs; the child's file actions therefore cannot
  close the parent's descriptors.  The custom `SYS_FORK` keeps its
  single-threaded rule.
- A short `writev` now returns the bytes already written instead of `EAGAIN`.
  XCB retries from that count; the old behaviour resent the completed iovecs,
  corrupting large X requests such as `_NET_WM_ICON`.
- The global socket pool holds 256 entries and the pipe pool 128.

`scripts/gtk-smoke.py` now also runs `gdk-pixbuf-pixdata` over a PNG and an
SVG icon and loads a PNG window icon with `gtk_window_set_icon_from_file`, so
the loader handshake and the X icon property are covered end to end.

## 0.17.0: XFCE 4.20 session

`scripts/xfce-packages.txt` pins the 60 additional Alpine riscv64 packages
needed on top of the GTK image (`xfce4-panel`, `xfwm4`, `xfdesktop`,
`xfce4-session`, `xfce4-settings`, `thunar`, `xfce4-terminal`, `xfconf`,
`exo`, `garcon`, `vte3` and their runtime libraries).  Populate the cache and
build the image with:

```sh
scripts/fetch-xfce.sh                   # or CANQ_ALPINE_MIRROR=https://mirrors.ustc.edu.cn/alpine
make xfce-initramfs
make xfce-smoke
```

`scripts/xfce-packages.py` resolves the dependency closure from the cached
APKINDEX files; `scripts/fetch-xfce.sh` downloads only packages that the GTK
cache does not already contain.

`make xfce-smoke` boots Xorg, a session D-Bus, `xfconfd` and
`xfce4-session`.  The session starts xfwm4, xfsettingsd, the panel
(Applications menu, separator and clock), `Thunar --daemon` and xfdesktop.
The smoke waits for `_NET_CURRENT_DESKTOP`, checks that the panel is mapped,
verifies that `.ICEauthority` contains a cookie, and screenshots the painted
desktop.  A full run takes about five minutes under emulation.

`make xfce-interactive` covers the input path separately: it starts the
panel, xfwm4 and xfdesktop directly, opens an xfce4-terminal window titled
`CanqTerminal`, focuses it with `_NET_ACTIVE_WINDOW`, and uses QMP `sendkey`
to type `mkdir /tmp/xfcekey` into the shell.  The test checks that the
terminal window is mapped and reparented (decorated), that it holds the input
focus, and that the command actually reached the shell.  It takes about four
minutes and avoids the variable `xfce4-session` startup time.

Kernel limits and interfaces added for the desktop:

- `MAX_VMAS` is 512; GTK applications map hundreds of font, icon and locale
  regions before their first window.
- Kernel task stacks are 64 KiB.  Address spaces are zeroed in place and
  descriptor tables are copied entry by entry, so a 27 KiB `AddressSpace`
  or a 14 KiB `FdTable` is never staged on the stack during `fork`/`exec`.
- `MAX_FDS` is 256 per process and the global AF_UNIX pool holds 256
  endpoints, covering Xorg's per-client sockets plus the D-Bus/GVFS trees.
  The epoll/eventfd/timerfd/signalfd pools were raised to 32/32/32/16
  objects.
- `faccessat2` is implemented so GIO can query files with
  `AT_SYMLINK_NOFOLLOW`/`AT_EACCESS` flags.
- `linkat` creates real hard links on `/tmp`, `/run` and `/dev/shm`.  libICE
  locks `~/.ICEauthority` by linking `.ICEauthority-c` to `.ICEauthority-l`;
  without hard links `xfce4-session` reported "Failed to setup the ICE
  authentication data" and could not manage its clients.
- `execve` accepts 64 arguments and up to 16 KiB of argument/environment
  strings.  `xfce4-session` exports enough variables that the old 16-entry
  limit made GLib report "Argument list too long" when the panel launched its
  configuration migration helper.
- The per-process child table holds 64 entries.  A session keeps several
  long-lived clients while also spawning short-lived glycin loaders; a full
  table makes `fork` return `EAGAIN` and logs the parent and slot count.
- The XSettings channel sets `MenuImages` and `ButtonImages` to false.
  Leaving them at the packaged defaults lets xfsettingsd override the
  `/etc/gtk-3.0/settings.ini` values, so every menu entry asks glycin for an
  icon; under emulation that stalls the applications menu and newly started
  clients for many seconds.
- `EVIOCGABS` reports the virtio tablet's real 0..32767 absolute range
  instead of the old 1023/767 values, so Xorg maps the pointer correctly.
  The input event ring holds 256 events and counts overflow, so bursts are
  absorbed and any remaining loss is reported instead of silent.

`xfce4-session` starts the whole desktop itself in the smoke.  It sets
`SESSION_MANAGER`, writes `.ICEauthority`, and starts the failsafe clients
in priority order.  The interactive smoke and the human demo start the
panel, xfwm4 and xfdesktop directly instead; under emulation the session
manager's ICE startup timeout can tear the failsafe session down after the
clients have started.  `xfwm4` still has a long, syscall-heavy startup before it
publishes `_NET_CURRENT_DESKTOP`, so the smoke waits up to 400 seconds for
that property.  The image replaces the xfwm4 button XPMs with 1x1
placeholders to keep the decorations flat.

The session rcS also runs `xfce-wm-watchdog.sh`.  XFCE 4.18 starts its
failsafe clients once and does not respawn them after a runtime crash, so the
watchdog starts `xfwm4 --replace --compositor=off` when the window manager
disappears and restarts `xfce4-panel` when the panel exits.

The image runs a minimal system bus with UPower as its only service.  There
is no udisks2, polkit agent or ConsoleKit, so volume monitoring and
privileged operations remain unavailable.  The session bus has explicit
service directories so Tumbler and the core GVfs daemons activate.  Mouse
clicks and Thunar window interaction are covered by `make xfce-interactive`.
The pipe pool holds 128 pipes; a long session exhausted the old 32 while the
shell polled the window manager.  libwnck's embedded
16x16 default icon does not survive GIO's memory-stream path through glycin,
so the image preloads a small `libwnck-shim.so` that retries the image as a
file and finally returns a generated 16x16 pixbuf.  Icon-heavy applications still pay a per-image decode cost; glycin already
reuses a small loader pool, and the remaining startup time is dominated by
file lookups, font loading and X round trips.

## 0.16.0: D-Bus, GLib and GTK3

The GTK initramfs merges Alpine's `gtk+3.0`, `glib`, `dbus`, `fontconfig`,
`pango`, `cairo`, `gdk-pixbuf`, `adwaita-icon-theme` and their dependencies
(about 110 MiB).  Xorg, XKB data, DejaVu fonts, the Adwaita icon theme and a
tiny `gtk-window` helper live in the same image.

Kernel support added for this milestone:

- `ioctl(FIONBIO)` is accepted on any descriptor; GLib uses it to make its
  private D-Bus socket non-blocking.
- `futex(FUTEX_WAIT_BITSET)` with absolute timeouts is implemented; GLib's
  main context uses it for timed waits.
- `epoll_pwait` accepts GLib's 1024-event array (the previous limit was 256).
- `vfork`/`posix_spawn` can start a child from a multithreaded process by
  copying the shared address space; plain `fork` still requires a
  single-threaded process.
- `/proc/<pid>/fd/N` reports the original path for initramfs files instead of
  always reporting `/anon`.

Automated smoke test:

```sh
scripts/fetch-gtk.sh                  # pin the Alpine package cache
make gtk-smoke                        # build initramfs + QMP screenshot test
```

`scripts/gtk-smoke.py` reuses (or builds) the GTK initramfs, injects an
`/etc/rcS`, boots with `CANQ_INIT=1`, starts Xorg, a session `dbus-daemon`,
`dbus-send ... org.freedesktop.DBus.ListNames` and the `gtk-window` helper,
then checks the serial markers and a QMP screenshot: a 640x480 light window
titled `Canq GTK3` on a red root.

Visible session:

```sh
CANQ_GTK_INITRAMFS=/tmp/opencode/canq-gtk/initramfs.cpio \
    CANQ_DISPLAY=vnc CANQ_RAMFB=1 CANQ_SHELL=1 ./run.sh
# in the guest:
mkdir -p /tmp/.X11-unix
/usr/libexec/Xorg :0 -ac -nolisten tcp -keeptty -nolock -noreset &
export DISPLAY=:0
/bin/gtk-window
vncviewer 127.0.0.1:5901
```

The host needs `clang` with `ld.lld`, `cpio`, `tar`, `readelf`, and the
GLib/GTK cache tools (`glib-compile-schemas`, `update-mime-database`,
`gtk-update-icon-cache`).

## 0.15.0: Xorg on fbdev + evdev

Xorg 21.1.26 from Alpine riscv64 starts against `/dev/fb0` with the `fbdev`
driver and reads QEMU's legacy virtio input devices through `evdev`.  The
server is configured without udev, GLX, DRI or MIT-SHM; XKB and the core
fonts are loaded from the external initramfs.

Kernel support added for this milestone:

- `fbdev` needs the synthetic `/sys/class/graphics/fb0` shape and char-device
  fb/input nodes.
- `epoll_event` is the native 16-byte RISC-V layout, the interest table holds
  256 descriptors, and readiness is masked to the requested `POLLIN`/
  `POLLOUT` bits.
- `readv`/`writev`, `prlimit64(RLIMIT_NOFILE)`, `TIOCGPTN`/`TIOCSPTLCK`,
  `pselect6`, and a minimal pseudo-terminal pair let xterm and its shell run.
  `TIOCPKT` packet mode prefixes master reads with a status byte, which VTE
  requires before it opens a terminal.
- `recvmsg` caps a single receive at the 16 KiB staging buffer and returns a
  short count for larger iovecs; returning `EMSGSIZE` made Xorg close large
  clients, including xfce4-terminal while it set its window icon.
- Anonymous `mmap` may be writable and executable at once for JIT backends;
  PCRE2's SLJIT needs a single RWX address.  File mappings and `mprotect`
  keep the W^X rule.
- A minimal system bus (`/etc/dbus-1/canq-system.conf`) runs UPower.  The
  session bus uses `/etc/dbus-1/canq-session.conf` with an explicit
  `/usr/share/dbus-1/services` directory, so Tumbler and GVfs activate.
- The image includes the core GVfs daemons (`gvfsd`, trash and metadata) and
  a reduced Tumbler with only the pixbuf, font and desktop-thumbnailer
  plugins.  This avoids pulling in GStreamer, Poppler and WebKit.
- The initramfs builds a path and directory index at boot.  Icon-theme walks
  dropped from about 90 seconds to about 4 seconds under emulation, and file
  lookups no longer scan the whole cpio archive.
- `readv`/`writev` accept up to 64 iovecs, `sendmsg` stages up to 16 KiB,
  and `recvmsg` returns a short count for larger vectors instead of
  `EMSGSIZE`.  This fixed D-Bus/Tumbler replies and Xorg's large `recvmsg`
  calls.
- The per-process VMA table is 256 entries; `read`/`readv` use a 16 KiB
  buffer and return partial reads for devices, pipes and sockets.
- The legacy virtio input queue now republishes `avail.idx` after re-arming
  descriptors, so key events continue after the first few keys.
- `/dev/tty` follows the caller's pty slave, and opening a pty slave sets the
  foreground process group so the shell does not stop itself with SIGTTIN.

Automated smoke test:

```sh
scripts/fetch-xorg.sh                 # pin the Alpine package cache
make xorg-smoke                       # build initramfs + run QMP smoke
```

`scripts/xorg-smoke.py` boots headless with `CANQ_DISPLAY=none`, waits for
the serial shell, starts Xorg/xsetroot/xeyes/xterm/xev, takes two QMP
screenshots (red then blue root), focuses xterm through a small Xlib helper,
types `mkdir /tmp/xok` with `sendkey`, verifies a focused `xkey-test` gets a
`KeyPress`, and checks `xev` receives keysym `0x62`.

Visible session:

```sh
CANQ_XORG_INITRAMFS=/tmp/opencode/canq-xorg/initramfs.cpio \
    CANQ_DISPLAY=vnc CANQ_RAMFB=1 ./run.sh
vncviewer 127.0.0.1:5901
```

The Xorg initramfs is intentionally external: it contains Xorg, X libraries,
XKB data and fonts (about 55 MiB).  `scripts/xorg-initramfs.py` extracts the
embedded initramfs, merges the pinned Alpine APKs into a sysroot, copies the
Xorg binaries/modules/fonts, and compiles the two small Xlib test helpers.
The host needs `clang` with `ld.lld`, `cpio`, `readelf`, `tar` and
`mkfontdir`.

## 0.14.0: IPC and events

See [`ipc.md`](ipc.md) for the full list.  This is the layer Xorg and D-Bus
need: AF_UNIX sockets with `SCM_RIGHTS`/`SO_PEERCRED`, poll/epoll,
eventfd/timerfd/signalfd, memfd and `MAP_SHARED` tmpfs mappings, larger
`/tmp`/`/run`/`/dev/shm`, `SA_SIGINFO`/`SA_RESTART`, and turnstile-backed
PI futexes (`FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`).

## 0.13.0: framebuffer and input

- `arch/riscv64/src/ramfb.rs` configures QEMU's ramfb through fw_cfg DMA and uses a
  page-aligned 1024x768 XRGB8888 BSS framebuffer.
- `/dev/fb0` supports `FBIOGET_VSCREENINFO`, `FBIOPUT_VSCREENINFO`,
  `FBIOGET_FSCREENINFO` and `FBIOBLANK`; `mmap(MAP_SHARED)` maps the real
  framebuffer pages into user space.
- `arch/riscv64/src/virtio_input.rs` drives legacy virtio-mmio keyboards and tablets over
  PLIC interrupts.  The keyboard is exposed as `/dev/event0` and the tablet
  as `/dev/event1`; reads return Linux 24-byte `input_event` records.
- Basic evdev ioctls are implemented: `EVIOCGVERSION`, `EVIOCGID`,
  `EVIOCGNAME`, `EVIOCGBIT`, `EVIOCGKEY`, `EVIOCGLED`, `EVIOCGSW`,
  `EVIOCGABS` and `EVIOCGRAB`.
- The `canq.gfx` boot argument runs a user-space test that maps `/dev/fb0`,
  draws eight colour bands, then blocks for a key and validates the event.
- `scripts/display-smoke.py` boots headless, verifies the screen through a
  QMP screenshot, injects a key with `sendkey`, and checks `ALL TESTS PASSED`.

Visible QEMU session:

```sh
CANQ_GFX=1 ./run.sh
```

This QEMU build has no GTK/SDL display, so the default is VNC on
`127.0.0.1:1` (port 5901).  Use any VNC viewer:

```sh
CANQ_GFX=1 CANQ_VNC=127.0.0.1:1 ./run.sh
vncviewer 127.0.0.1:5901
```

`CANQ_DISPLAY=none` keeps the serial console only; `CANQ_DISPLAY=gtk` or
`sdl` works with QEMU builds that include those frontends.

Human XFCE demo:

```sh
scripts/xfce-demo.sh
vncviewer 127.0.0.1:1
```

The script builds a separate demo initramfs under
`/tmp/opencode/canq-xfce-demo`, boots the desktop, and opens Thunar and a
terminal with a few sample files.  The demo starts the panel, xfwm4 and
xfdesktop directly; under emulation the out-of-process glycin loaders can
stall a client's icon setup, so the panel may be restarted while the loaders
run.  Set `CANQ_DEMO_DISPLAY=gtk` for a local QEMU window or
`CANQ_DEMO_VNC=127.0.0.1:2` to change the VNC endpoint.

The framebuffer is 3 MiB (1024x768x4) and is mapped into the kernel's BSS;
user mappings point at those physical pages, so `munmap`/address-space
destruction deliberately do not return them to the frame allocator.

### Guest clang and the pthread sample

`CANQ_XFCE_CLANG=1 scripts/xfce-demo.sh` also unpacks the riscv64
clang/lld cache from `scripts/fetch-clang.sh` and ships `/root/pingpong.c`
plus `/root/build-pingpong.sh`.  The kernel now accepts 768 exec
arguments in static storage, which covers the clang driver's `-cc1` child
(594 arguments on this target), so the direct form works:

```sh
clang -pthread /root/pingpong.c -o /tmp/pingpong
/tmp/pingpong
```

The helper uses the two-step form to keep peak memory lower:

```sh
clang -fintegrated-cc1 -c /root/pingpong.c -o /tmp/pingpong.o
clang -pthread /tmp/pingpong.o -o /tmp/pingpong
/tmp/pingpong
```

`./build-pingpong.sh` also works: non-ELF script images return `ENOEXEC`,
so the shell interprets the script instead of reporting `Out of memory`.

The kernel manages 2 GiB of RAM, so keep `CANQ_MEM` at 2G; use
`CANQ_DEMO_VNC=0.0.0.0:2` to expose the demo on the LAN.  The clang package
cache defaults to `/tmp/opencode/clang-apks`; override it with
`CANQ_XFCE_CLANG_APKS`.

The demo terminal and Thunar windows can take a minute to paint under TCG.
`xfce-smoke: ready` marks the point where the clients are launched, not
where their windows are already visible; the demo rcS (the one
`scripts/xfce-demo.sh` installs) is what opens them.

## Next milestones

| Version | Goal | Gate |
|---------|------|------|
| 0.15.0 | Xorg fbdev + evdev, xkb, fonts, pty, xterm/xeyes/xev | `make xorg-smoke` passes |
| 0.16.0 | D-Bus, GLib, GTK3, fontconfig, a GTK demo | `make gtk-smoke` passes |
| 0.17.0 | XFCE session, xfwm4, panel, xfdesktop, xfconf, Thunar | `make xfce-smoke` passes with a session-managed desktop |

After 0.17 the next desktop milestone is broader interaction: xterm and
xfce4-terminal keyboard input are covered, and a system bus plus thumbnail
services are running, so the remaining work is Thunar window interaction,
pointer clicks, udisks2/polkit integration, and lower icon/font startup
cost.  The final desktop still
uses software rendering only (no DRM/KMS, GPU acceleration or compositor).
PI condvar requeue and edge-triggered epoll remain future work.
