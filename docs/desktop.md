# Desktop roadmap: from ramfb to XFCE

**Status:** 0.14.0 provides the display/input foundation plus the POSIX
IPC, event and shared-memory layer.  X11, D-Bus and XFCE are next.

## 0.14.0: IPC and events

See [`ipc.md`](ipc.md) for the full list.  This is the layer Xorg and D-Bus
need: AF_UNIX sockets with `SCM_RIGHTS`/`SO_PEERCRED`, poll/epoll,
eventfd/timerfd/signalfd, memfd and `MAP_SHARED` tmpfs mappings, larger
`/tmp`/`/run`/`/dev/shm`, `SA_SIGINFO`/`SA_RESTART`, and turnstile-backed
PI futexes (`FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`).

## 0.13.0: framebuffer and input

- `src/ramfb.rs` configures QEMU's ramfb through fw_cfg DMA and uses a
  page-aligned 1024x768 XRGB8888 BSS framebuffer.
- `/dev/fb0` supports `FBIOGET_VSCREENINFO`, `FBIOPUT_VSCREENINFO`,
  `FBIOGET_FSCREENINFO` and `FBIOBLANK`; `mmap(MAP_SHARED)` maps the real
  framebuffer pages into user space.
- `src/virtio_input.rs` drives legacy virtio-mmio keyboards and tablets.
  The keyboard is exposed as `/dev/event0` and the tablet as `/dev/event1`;
  reads return Linux 24-byte `input_event` records.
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

The framebuffer is 3 MiB (1024x768x4) and is mapped into the kernel's BSS;
user mappings point at those physical pages, so `munmap`/address-space
destruction deliberately do not return them to the frame allocator.

## Next milestones

| Version | Goal | Gate |
|---------|------|------|
| 0.14.0 | AF_UNIX sockets, socketpair, `SCM_RIGHTS`/`SO_PEERCRED`, poll/epoll, eventfd/timerfd/signalfd, memfd/MAP_SHARED, `SA_SIGINFO`/`SA_RESTART`, PI futexes | `MODE_IPC` socket/event/PI regression test |
| 0.15.0 | Xorg fbdev + evdev, xkb, fonts; disable udev, GLX, MIT-SHM and compositing | `xeyes`/`xterm` visible over VNC and interactive |
| 0.16.0 | D-Bus, GLib, GTK3, fontconfig, a GTK demo | GTK window visible |
| 0.17.0 | XFCE session, xfwm4, panel, xfdesktop, xfconf, Thunar | visible, interactive XFCE desktop and automated screenshot |

0.14.0 provides the larger `/tmp` pool, `/run` and `/dev/shm`.  The final
desktop still uses software rendering only (no DRM/KMS, GPU acceleration or
compositor).  PI condvar requeue and edge-triggered epoll remain future
work.
