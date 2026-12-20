# Canq

Canq is a minimal SMP operating system with two architecture ports sharing
one source tree:

- **RISC-V 64** on QEMU `virt` and StarFive VisionFive 2
  (`CANQ_BOARD=vf2`; default workspace member, binary `canq`), with a broad
  Linux-compatible user ABI, shell, IPC, signals and desktop.
- **x86_64 long mode** on QEMU `q35` / Limine (binary `canq-x86`), with its
  own early boot, paging, interrupts, Linux x86_64 syscall subset and a
  desktop-oriented userland.

The ports are in one Cargo workspace and share the architecture-independent
layers below `arch/`.  They are not yet a single kernel binary with two
backends; see [`docs/unification.md`](docs/unification.md) for the staged
migration and remaining gaps.

## Features

### Kernel core and scheduling

- Global per-priority FIFO ready queues with `Task` as an enum (`Idle` vs
  `Normal`), generation-tagged `TaskRef` handles and per-task affinity.
- Turnstile mutexes with direct ownership handoff, priority inheritance,
  nested-lock restoration, ceiling mutexes and a bounded PI chain walk.
- Priority-inheriting futexes (`FUTEX_LOCK_PI`/`LOCK_PI2`/`UNLOCK_PI`/
  `TRYLOCK_PI`) with `EOWNERDEAD`/`OWNER_DIED`, robust lists and requeue,
  plus normal futex `WAIT`/`WAKE`/`REQUEUE`/timeouts/bitsets.
- SMP bring-up, reschedule IPIs, timer preemption, task migration support,
  deferred task reclamation and an OOM victim policy.

### Memory and processes

- Shared buddy frame allocator, segment-backed size-class slab, VMALLOC
  fallback ranges, per-CPU frame caches and COW frame reference accounting.
- RISC-V Sv39 paging and x86_64 4-level paging, sorted VMA tables, COW fork
  copies, runtime `mmap`/`munmap`/`mprotect`, batched TLB shootdown and
  page-table subtree reclamation.  ASIDs are recycled on RISC-V.
- Process table, `fork`/`wait`/`wait4`, `execve`, `CLONE_THREAD`, TLS/auxv
  handoff, process groups, sessions, controlling terminals and POSIX
  signals.  x86_64 adds stop/continue handling and desktop job control.
- No demand paging: images, stacks, heaps, files and anonymous mappings are
  fully resident in the fixed user window.

### VFS, syscalls and IPC

- Shared VFS resolver and mount table over read-only initramfs, writable
  tmpfs/memfs, devfs, procfs and persistent storage (`/persist` on RISC-V;
  an initramfs overlay plus `/persist` arena on x86_64).
- Shared syscall/descriptor policy: `openat`, `read`/`write`, `pread64`/
  `pwrite64`, `lseek`, `fstat`, `getdents64`, `dup*`, `fcntl`, `close_range`
  and nonblocking I/O.
- Pipes, AF_UNIX sockets, `socketpair`, `poll`/`ppoll`/`select`/`pselect`,
  level-triggered epoll, eventfd, timerfd, signalfd, memfd and PTYs.  RISC-V
  additionally supports `SCM_RIGHTS` and peer credentials.
- Shared PTY core with byte rings, `TIOCPKT`, `OPOST|ONLCR`, minimal echo,
  `ISIG` signal characters and poll readiness.  Terminal job control and
  foreground process groups are implemented; see limitations for the minimal
  line discipline.

### Devices and desktop

- **RISC-V `virt`**: PLIC, 16550 UART with interrupt-driven RX and polled TX,
  virtio-mmio block/input and QEMU ramfb (`/dev/fb0`, evdev).  Optional
  external initramfs images run Xorg, GTK3 and a session-managed XFCE 4.20
  desktop with automated screenshot/input smoke tests.
- **VisionFive 2**: `CANQ_BOARD=vf2` builds a flat image for U-Boot at
  `0x4020_0000` with JH7110 DesignWare UART/PLIC, single-hart boot and
  ASIDLEN=0 TLB handling.  A persistent interactive UART shell starts by
  default, using `/bin/sh` when the initramfs provides it and a small
  built-in shell otherwise; see [`docs/vf2.md`](docs/vf2.md).
- **x86_64 `q35`**: Limine higher-half boot, LAPIC/PIT/IOAPIC, SMP/AP
  bring-up, PS/2 input, ramfb, legacy virtio-blk over PCI, read-only
  initramfs overlay, Linux x86_64 syscall ABI and the optional desktop
  initramfs workflow.

## Repository layout

```text
arch/riscv64/     RISC-V kernel crate (build.rs, linker.ld, linker-vf2.ld, src/)
arch/x86_64/      x86_64 kernel crate plus userland, desktop and image tools
kernel_core/      shared no_std policy: scheduler, process, VFS, syscall,
                  descriptor, poll, IPC/event, PTY, OOM, reap and VMA
common/           shared no_std protocols and data structures: allocators,
                  memory bookkeeping, task handles, ring/path/signal/termios,
                  CPIO, virtio and boot/CPU/trap/arch contracts
user/             RISC-V embedded test/init user program and musl fixtures
intrusive_heap/   standalone no_std intrusive min-heap
loom_models/      Loom/permutation models for lock-free protocols
verify/           Kani proofs for allocators, paging and process/reap policy
verify_verus/     Verus specs and proofs (annotated copies; see its README)
specs/            TLA+ models and TLC configurations
scripts/          image builders, smoke tests and fuzzing helpers
docs/             subsystem and unification documentation
```

The dependency direction is `arch/* -> kernel_core -> common`.  Both
`kernel_core` and `common` are `no_std`, and common carries no kernel-policy
or architecture dependencies.

Build outputs:

- RISC-V: `target/riscv64gc-unknown-none-elf/release/canq`.  The build script
  also builds the embedded `user/` ELF and CPIO initramfs.  With
  `CANQ_BOARD=vf2`, the same target builds a flat U-Boot image at
  `0x4020_0000`; see [`docs/vf2.md`](docs/vf2.md).
- x86_64: `arch/x86_64/target/x86_64-unknown-none/release/canq-x86`, with
  images and test logs under `arch/x86_64/target/`.

## Quick start

```sh
./run.sh          # build and run the RISC-V QEMU kernel self-test
./check.sh        # RISC-V QEMU self-test + ramfb/input smoke + heap tests
make x86-check    # x86_64 QEMU boot/regression smoke

make common-test      # host tests for common (currently 83 tests)
make kernel_core-test # host tests for kernel_core (currently 87 tests)
make gate             # fixed merge gate (see Verification below)
make verify           # make gate plus ten repeated RISC-V QEMU stress boots
```

Optional RISC-V runtime modes:

```sh
CANQ_INITRD=/path/to/initramfs.cpio CANQ_DISK=/tmp/canq.img CANQ_INIT=1 \
  ./run.sh                         # boot /sbin/init with /persist
CANQ_GFX=1 ./run.sh                # VNC desktop on 127.0.0.1:1
CANQ_SHELL=1 ./run.sh              # interactive shell (built-in fallback)
CANQ_SHELL_SMOKE=1 scripts/shell-smoke.sh
make xorg-smoke                    # external initramfs: Xorg + xterm/xeyes
make gtk-smoke                     # external initramfs: Xorg + GTK3
make xfce-smoke                    # external initramfs: XFCE desktop
make xfce-interactive              # XFCE panel/WM + terminal via QMP keys
scripts/xfce-demo.sh               # interactive XFCE demo
```

x86_64 images are built with `arch/x86_64/build.sh`; `arch/x86_64/check.sh`
runs the boot smoke.  Optional x86 desktop package caches and image/smoke
scripts are documented in [`arch/x86_64/README.md`](arch/x86_64/README.md)
and [`docs/x86_64-desktop.md`](docs/x86_64-desktop.md).

Dependencies such as the RISC-V Rust target, QEMU/OpenSBI, JDK and TLA+ tools
are documented by `scripts/setup-tools.sh`; this workspace keeps prepared
copies under `tools/`.

## Verification

The verification stack is bounded and evidence-based; it is not a mechanized
refinement proof between the Rust code and the TLA+ models.

```sh
make tlc          # TLA+ safety/liveness models and witness configurations
make race         # deliberately failing race configurations
make loom         # Loom models for refcount/shootdown and protocol mirrors
make kani         # Kani proofs against exact kernel source
make verus        # Verus proofs for annotated policy copies (verify_verus/)
make trace        # runtime trace validation on QEMU
make fuzz         # seeded in-guest syscall fuzzer
make fuzz-replay SEED=<seed> ITERS=<n>
make heap-test    # host tests for intrusive_heap
```

`make gate` / `scripts/gate.sh` runs the fixed merge gate: `make check`
(`common` + `kernel_core` host tests, RISC-V QEMU smoke and heap checks),
`make x86-check`, TLC safety and expected race witnesses, Loom, Kani and
runtime trace validation.  `make verify` adds ten repeated RISC-V QEMU boots.
`make hooks` installs the optional pre-commit hook; `SKIP_GATE=1` bypasses it.

The models and proofs live in `specs/`, `loom_models/` and `verify/`; design
details for individual subsystems are in `docs/`:

- [`docs/unification.md`](docs/unification.md): shared layers, migration
  phases and remaining architecture splits.
- [`docs/vm-layout.md`](docs/vm-layout.md): x86_64 address-space layout.
- [`docs/ipc.md`](docs/ipc.md), [`docs/shell.md`](docs/shell.md),
  [`docs/vfs.md`](docs/vfs.md), [`docs/desktop.md`](docs/desktop.md):
  IPC, shell, VFS and desktop stack.
- [`docs/irq.md`](docs/irq.md), [`docs/trace.md`](docs/trace.md),
  [`docs/persist.md`](docs/persist.md), [`docs/fuzzing.md`](docs/fuzzing.md),
  [`docs/clang.md`](docs/clang.md): devices, tracing, persistence, fuzzing and
  optional Clang smoke test.
- [`docs/vf2.md`](docs/vf2.md): VisionFive 2 build, U-Boot boot and
  persistent UART shell.
- [`docs/x86_64-desktop.md`](docs/x86_64-desktop.md): x86_64 desktop status
  and package/image workflow.

## Limitations and next steps

- The unified source layout is `common/` + `kernel_core/` + `arch/*`, but
  architecture-specific scheduler, MM, task/process and device glue still
  remains in each `arch/` crate.  Full one-kernel/two-backend convergence is
  still in progress; see [`docs/unification.md`](docs/unification.md).
- x86_64 is a desktop-oriented Linux subset rather than full RISC-V ABI
  parity; see [`docs/x86_64-desktop.md`](docs/x86_64-desktop.md) for missing
  interfaces.
- There is no demand paging.  The user window, VMA table, object pools
  (`/tmp`, `/dev/shm`, pipes, sockets, PTYs) and process/task tables are
  bounded fixed-size structures.  `/persist` is a small write-through store,
  not a general filesystem; `/tmp` and `/dev/shm` are volatile.
- Filesystem mounts are fixed at boot, with limited directory/rename and
  hard-link support.  BusyBox, Xorg, GTK and XFCE live in optional external
  initramfs images; the small embedded image is enough for the self-tests.
- The shared PTY line discipline covers echo, `ISIG`, `OPOST|ONLCR` and
  `TIOCPKT`, but not canonical editing or flow control.  Epoll is
  level-triggered only (`EPOLLET`/`EPOLLONESHOT` are not implemented).
- There is no DRM/KMS, GPU acceleration, display/input hotplug or compositor;
  `/sbin/init` is not a full PID 1 and the kernel reaper owns orphans.
- Verification is bounded: Kani harnesses have explicit bounds, TLA+ models
  are protocol abstractions, some Loom models are protocol mirrors, and
  fuzzing is seed-based rather than coverage-guided.

## License

Canq is licensed under the GNU General Public License, version 2 only
(`GPL-2.0-only`).  The full license text is in [LICENSE](LICENSE).
