# Canq x86_64 bring-up

This directory is the long-mode-only x86_64 boot path.  It is a skeleton, not
yet the full Canq kernel: it boots through Limine, builds the final kernel
address space, switches to it without an identity map, brings up the LAPIC and
PIT timers, the IOAPIC and application processors with IPIs, and runs a
minimal ring-3 syscall test on a guard-page kernel stack.

Implemented from [`../../docs/vm-layout.md`](../../docs/vm-layout.md):

- 4-level paging with `LA57` off and 48-bit canonical addresses.
- Kernel PML4: HHDM (RAM only), kernel image, 32 pre-created VMALLOC PDPTs,
  empty user half, unmapped PERCPU.
- HHDM at `0xffff_8000_0000_0000`; kernel at `0xffff_ffff_8000_0000`.
- Kernel image permissions: text RX, rodata R NX, data/bss RW NX.
- HHDM alias permissions: text/rodata R NX, data RW NX.
- No identity map in the final address space.
- `CR0.WP`, `EFER.NXE`, `CR4.PGE`, and `CR4.SMEP`/`SMAP` when supported.
- IDT with exception stubs, a common interrupt entry path, and `#DF` on IST1.
- GDT with kernel/user segments; 64-bit TSS with a syscall/interrupt stack.
- PIT-calibrated LAPIC periodic timer (100 Hz target) and EOI handling.
- Per-CPU state addressed through `GS`; BSP and APs switch to the shared
  kernel PML4.
- Per-CPU TSS/TR and double-fault IST stacks.
- SMP AP bring-up through the Limine MP handoff; APs register per-CPU idle
  tasks, run pinned kernel tasks from per-CPU run queues, and wake through
  targeted reschedule IPIs.  AP LAPIC timers use per-CPU tick counts for
  preemption.
- IOAPIC MMIO through `ioremap`; PIT IRQ0 is routed to a separate vector and
  remains active during user mode.
- VMALLOC bump allocator with `ioremap` and guard-page kernel stacks; each
  task gets its own guard-page stack for syscalls and user interrupts.
- Bitmap physical frame allocator with Limine memory-map initialization, a
  64 GiB managed-RAM cap, low-1MiB/kernel/bootloader reservations, and
  per-frame COW reference counts.  Page-table frames come from this allocator.
- Minimal VMA address-space core: kernel-half copy, fork-copy with COW
  write-protection, page-fault COW resolution, and full user-half teardown.
  A kernel self-test verifies frame sharing/isolation; the ring-3 test
  exercises the COW fault path from user mode.
- Global task scheduler: one FIFO bucket per effective priority, per-CPU
  current/idle contexts, AP idle tasks, targeted IPI wakeups, per-task
  VMALLOC guard-page stacks, saved context switching, cooperative yielding
  and per-CPU LAPIC-timer preemption; per-task CR3, `TSS.RSP0` and syscall
  stack.  A non-empty bitmap selects the highest priority bucket and the
  per-thread index links make enqueue, selection and arbitrary removal O(1)
  apart from skipping tasks that are pinned elsewhere or still `on_cpu`.
  Effective priority is separate from the static base priority so a PI
  donation can move a queued owner to a new bucket without touching its
  base priority.  `Task.on_cpu` keeps a task out of another CPU's hands until
  its outgoing context has actually switched stacks.  `finish_switch`
  consumes a per-CPU `PREV_TASK` handoff exactly once and asserts that it
  runs on the CPU that started the switch and in the incoming task;
  `yield_now` refuses to start a switch while a handoff is still pending.
  Self-tests cover shared/private-root kernel threads, BSP/AP timer
  preemption, one pinned kernel task per AP, and boosting a queued task from
  the low to the high bucket.
- PI futexes: `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_TRYLOCK_PI` and
  `FUTEX_LOCK_PI2` use one PI table and a global waiter pool, so a futex is
  not limited to eight waiters.  A contending waiter donates its effective
  priority to the owner; if the owner is queued, it moves to the new priority
  bucket before the waiter blocks.  Unlock hands ownership directly to the
  highest-priority waiter, transfers the remaining waiters' donations to it,
  restores the old owner to its base priority and wakes the new owner.
  `FUTEX_WAITERS` is published by normal and PI waiters and preserved across
  handoff.  An exiting owner hands the futex to the highest waiter with
  `FUTEX_OWNER_DIED`, and a dead-owner acquisition returns `EOWNERDEAD` and
  repairs the table owner.  A boosted owner that is itself waiting on another
  PI futex propagates the boost with an iterative visited-set walk (no
  arbitrary eight-lock depth).  `FUTEX_WAIT_REQUEUE_PI` /
  `FUTEX_CMP_REQUEUE_PI`, `SYS_SET_ROBUST_LIST` / `SYS_GET_ROBUST_LIST`, the
  normal robust-list exit walk, shared-key (physical page + offset) futexes
  and exec-time PI table cleanup are implemented.  The user futex word is
  CASed outside `PI_LOCK`; the table lock never takes `MM_LOCK`, preserving
  the TLB/MM lock order.  Models: `specs/PriorityQueue.tla`,
  `specs/FutexPi.tla`, `specs/PiChain.tla`, `specs/PiDeath.tla`,
  `specs/PiRequeue.tla`, `specs/RobustList.tla`, `specs/PiChainDepth.tla`,
  `specs/PiPool.tla` and `specs/PiKey.tla`; `make tlc-pi-complete-race`
  reproduces every audit failure.  Ring-3 probes cover a multi-waiter
  handoff, twelve waiters on one futex, a two-lock chain, owner exit with
  `FUTEX_WAITERS`/`EOWNERDEAD`, normal robust-list death, PI condvar requeue,
  a dead owner with no waiter, a shared PI key across two page-table roots,
  and the root-forget helper used by exec.  Known limits: requeue is a
  simplified
  one-waiter implementation without timed waits or shared condvars, and the
  PI table/pool are still generous fixed caps rather than a heap.
- `exit_group` thread-exit safety: `specs/GroupExit.tla` models a sibling
  that owns `MM_LOCK` inside a syscall while another thread calls
  `SYS_EXIT_GROUP`.  Every sibling now carries `force_exit`; running/ready
  threads leave at the return-to-user check, and blocked threads are woken
  so they run their own `exit_current`, including PI and normal futex waiter
  cleanup.  `exit_current` and the reaper also clear a stale `MM_LOCK` owner
  as a defensive recovery.  `make tlc-group-exit` passes;
  `make tlc-group-exit-race` reproduces the old forced exit, the live-guard
  stack reap and the resulting stuck spin.
- Task reaping: `specs/TaskReap.tla` enumerates every per-task object that
  must be detached before a slot returns to `Task::EMPTY`: MM_LOCK and other
  kernel lock guards, PI futex owner/waiter, normal futex waiter, poll wait
  registration, `clear_child_tid`, ready-queue membership, `on_cpu`, kernel
  stack and the robust list.  Process-level fds, address space (including a
  kernel-owned root) and metadata are released when the last task is reaped
  or the zombie is waited for.  The safe orphan
  and parented configs pass; the forced-exit config reproduces the old
  leaks, and the robust-list-stub config reproduces the still-missing
  `SYS_SET_ROBUST_LIST` cleanup.  `make tlc-task-reap` and
  `make tlc-task-reap-race` cover both paths.
- Address-space serialization: a reentrant `mm` lock covers user copies,
  fork-copy, COW faults, map/unmap/protect and address-space teardown.
  Teardown is deferred out of the scheduler/process locks so waiting for the
  lock can acknowledge TLB shootdowns.  The lock is owned by a task index,
  not a CPU index: a waiter enables interrupts while spinning and may be
  preempted onto another CPU.  User-memory operations resolve the address
  space from the task slot rather than the per-CPU hint, and exited tasks
  are only reaped after `on_cpu` clears.  `sys_futex` reads and re-checks the
  user word outside `FUTEX_LOCK`, and a wake sequence closes the
  registration/block window.  The concurrent COW, futex and TLB/MM lock
  protocols are modelled in `specs/CowConcurrent.tla`,
  `specs/FutexWake.tla`, `specs/MmFutexTlb.tla` and
  `specs/SwitchHandoff.tla`.  `make tlc-futex-race`, `make tlc-mm-race` and
  `make tlc-handoff-race` reproduce the old lost-wake, lock-order and
  live-stack/wrong-finish handoff bugs.
  PCD/PWT MMIO pages are copied through the user mapping with SMAP
  temporarily overridden instead of through the RAM-only HHDM.  APs
  initialize the SYSCALL MSRs at boot so a task migrated between syscall
  entry and exit can still return through `sysret`.
- Ring-3 tasks on the scheduler: a parent task on the BSP and its fork-copy
  child on an AP run the same code, trigger COW concurrently, are
  timer-preempted, and exit through the exit syscall.  The kernel verifies
  per-CPU execution, isolated data pages, COW/frame accounting and stack
  reclamation.  Process, thread and fork-copy tasks are unpinned; the full
  XFCE session, terminal, Thunar, GTK and input checks pass repeatedly on
  four CPUs.
- Same-address-space threads: two tasks share one PML4 and `AddressSpace`
  across the BSP and an AP, write one writable data page, and exit without
  COW faults; the kernel verifies one mapping/frame reference and no leaks.
- Task migration: a Ready task moves directly between run queues; a Running
  task is preempted and the next task on its CPU completes the handoff after
  its context is saved.  The self-test migrates a yielded worker to an AP and
  a running worker from an AP back to the BSP; the second same-AS thread is
  migrated before it starts.
- User-page TLB remap: a remapper waits until a reader thread on an AP has
  cached the old data mapping, remaps the page through a syscall, shoots the
  old translation down, and verifies the reader observes `0x43`.
- Process table: fixed-size process entries own an address space and count
  their tasks.  `fork` copies the caller's address space with COW and resumes
  the child at the same user instruction with `rax = 0`; `wait4` yields until
  a child is a zombie, copies the Linux wait status out and reaps its address
  space; `execve` replaces the current embedded image and tears down the old
  page tables after switching CR3; `exit`/`exit_group` record a status and
  orphans are reaped after their last task switches away.  `fork` from a
  multi-threaded process does not require the address space to be idle:
  `fork_copy` holds the MM lock while the other threads keep running.  A
  stale writable TLB entry can still make a concurrent write visible to the
  child; the desktop uses fork+exec and replaces the child image immediately,
  and the XFCE check fails if any fork returns `EAGAIN`.
- Linux x86_64 syscall ABI: `write`, `getpid`, `fork`, `execve`, `wait4`,
  `exit`/`exit_group` and the Canq remap probe use the standard register and
  error conventions; user pointers are validated page by page and COW pages
  are resolved before kernel writes.
- Initramfs and ELF64: `build.sh` packs a static `/init` into a newc CPIO
  module, the kernel reserves the Limine module range, extracts the file and
  loads its `PT_LOAD` segments with W^X permissions, a four-page stack and a
  Linux-style `argc`/`argv`/`envp`/`auxv` block.  The boot smoke test runs
  the ELF init and verifies its exit status.
- Read-only initramfs VFS and per-process descriptor tables: `openat`/`open`,
  `read`, `close`, `lseek`, `fstat`/`newfstatat` and `getdents64` serve files
  packed in the CPIO module; `execve` loads an ELF by path.  The no_std Rust
  init reads `/motd`, forks, execs `/hello` from the initramfs and waits for
  its status, all under the Linux x86_64 ABI.
- Anonymous memory: `mmap` reserves a VMA in the 4 GiB window and pages are
  allocated lazily by the page-fault path; `mprotect` rewrites leaf rights,
  `munmap` frees present pages and trims VMAs, and `brk` grows a 32 MiB heap
  window.  File-backed private mappings copy file contents into user frames,
  which is enough for read-only library/text mappings.  The userland test
  maps anonymous and file-backed memory, writes, protects, unmaps and uses
  the program break.
- Real userland entry: an unhandled user exception now terminates only the
  offending task; `execve` builds a Linux `argc`/`argv`/`envp`/`auxv` stack
  from the caller's vectors.  With `arch/x86_64/user/fetch-alpine.sh` the smoke
  image includes Alpine's static BusyBox, which runs `echo
  canq-busybox-ok` with inherited descriptors and exits cleanly.  The same
  probe runs `busybox sh -c 'echo shell-ok'`, exercising the shell applet and
  its builtins.
- Dynamic ELF: `ET_DYN`/PIE executables load at a fixed user base, PT_INTERP
  is resolved through the VFS, and the interpreter gets `AT_PHDR`, `AT_ENTRY`
  and `AT_BASE`.  The optional Alpine fetch also supplies musl's
  `ld-musl-x86_64.so.1`; dynamic BusyBox prints `dyn-busybox-ok` through the
  real dynamic loader.  File-backed `MAP_FIXED` mappings load shared
  libraries, and `jq --version` runs with `libjq`/`libonig` from the VFS.
- FPU state: every task owns a 512-byte FXSAVE area, saved and restored on
  context switches, syscalls and interrupts.  Fresh anonymous pages are
  zeroed before the fault returns, so userland allocators see Linux
  semantics.
- Framebuffer: the Limine framebuffer request is mapped through VMALLOC with
  UC attributes and painted with an eight-bar colour pattern at boot.
  `display-check.py` boots the image, captures a QMP screenshot and verifies
  every bar and the 1280x800 mode.  `/dev/fb0` exposes the framebuffer with
  `FBIOGET_VSCREENINFO`/`FBIOGET_FSCREENINFO`, and a shared mmap maps the
  physical scanout; the userland test writes and reads back a pixel.
- Writable overlay: `/tmp`, `/run`, `/var` and `/dev` accept regular files
  and subdirectories, with `mkdir`/`rmdir`/`unlink` and truncating opens.
  `/dev/null` discards writes and `/dev/zero` returns zeroed reads; the
  userland probe exercises create, write, read-back, unlink and both devices.
- Threads: `clone` creates tasks that share the address space and file table,
  with per-thread FS bases and `CLONE_CHILD_CLEARTID`.  `futex` wait/wake
  blocks and wakes tasks; PI futexes donate the waiter priority to the owner
  and hand ownership off on unlock.  `gettid` reports per-thread ids, and
  `exit_group` marks sibling threads.  The userland probe starts a thread,
  signals the parent through a futex and joins implicitly through exit; the
  kernel PI probes run a multi-waiter handoff, a two-lock owner chain and an
  owner exit on an AP, observing inherited priorities, direct handoff and
  owner-death cleanup.
- Signals: `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `kill`, `tkill`
  and `tgkill`.  Handlers get a Linux x86_64 `rt_sigframe` with a saved
  `ucontext`, and ignored/terminating defaults follow Linux.  The userland
  probe installs a SIGUSR1 handler and verifies delivery and return.
- Sockets and polling: AF_UNIX stream sockets with path and abstract-name
  bindings, `socketpair`, `pipe`/`pipe2`, `sendmsg`/`recvmsg`, `poll`,
  `select`, `epoll_create1`/`epoll_ctl`/`epoll_wait`/`epoll_pwait`, and
  nonblocking `fcntl`.  Descriptor references are shared across fork and
  closed only when the last reference goes away.
- Xorg: the fbdev driver probes `/dev/fb0`, maps the scanout and initialises
  a 1280x800 screen.  The `xorg-image.py` initramfs carries Xorg 21.1,
  fbdev, evdev, xkb and fonts; `xorg-check.py` starts Xorg, paints a red
  root with `xsetroot` and verifies an `xev` window in a QMP screenshot.
- Cross-CPU TLB shootdown: a sequence/VA IPI with per-CPU acknowledgements.
  A self-test remaps a shared VMALLOC page, populates an AP's TLB, shoots the
  old translation down, and verifies the AP reads the new frame.
- Trace P0: per-CPU binary rings, a boot-stage ring, probe descriptors, the
  `canq.trace`/`canq.trace.all` switches, the legacy text dump, and x86
  IRQ/PIT/IPI/SMP/syscall probes.
- Boot-stage TSC markers on COM1.

## Build

Requirements:

- Rust targets `x86_64-unknown-none` (kernel) and
  `x86_64-unknown-linux-gnu` (the no_std userland crate).
- Limine 12.x host tool and boot files (`limine`, `limine-bios.sys`,
  `limine-bios-cd.bin`, `limine-uefi-cd.bin`, `BOOTX64.EFI`).
- `xorriso`, GNU `as`/`ld` and Python 3 for the test initramfs.
- Optional: `arch/x86_64/user/fetch-alpine.sh` adds static and dynamic musl
  BusyBox, the musl dynamic loader, and `jq`/`libjq`/`libonig` to the
  initramfs and enables the userland probes in the smoke test.

The default `LIMINE_DIR` is the local Limine binary directory.  Override it
when the files live elsewhere:

```sh
LIMINE_DIR=/path/to/limine-binary ./build.sh
```

The output is `target/canq-x86.iso`, a BIOS/UEFI hybrid image.

For tracing tests, `CANQ_CMDLINE` appends a Limine `cmdline` to the boot
entry:

```sh
CANQ_CMDLINE="canq.trace.all" ./build.sh
```

## Run

```sh
./run.sh                 # KVM when /dev/kvm is available
CANQ_NO_KVM=1 ./run.sh   # TCG fallback
```

Serial output uses `-serial stdio`; the VM stays running after the self-test
until it is stopped.

UEFI boot (OVMF):

```sh
cp /usr/share/OVMF/OVMF_VARS_4M.fd target/OVMF_VARS_4M.fd
qemu-system-x86_64 -machine q35 -m 2G -smp 4 -enable-kvm -cpu host \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,file=target/OVMF_VARS_4M.fd \
    -cdrom target/canq-x86.iso -boot d -display none \
    -serial stdio -no-reboot -no-shutdown
```

## Smoke test

```sh
./check.sh
CANQ_NO_KVM=1 ./check.sh   # TCG
CANQ_UEFI=1 ./check.sh     # OVMF
./trace-check.sh           # canq.trace and canq.trace.all
python3 display-check.py   # QMP screenshot and colour-bar check
./fetch-xorg.sh            # x86_64 Xorg package cache
CANQ_XORG=1 ./build.sh     # target/canq-x86-xorg.iso
python3 xorg-check.py      # boots Xorg and verifies a client window
```

The smoke script builds the ISO, boots it under QEMU, and checks the serial log
for the Limine entry, CR3 switch, no-identity-map check, protection bits, all
three APs online, LAPIC and PIT IRQ0 interrupts, IPI acknowledgement, IOAPIC
setup, the VMALLOC guard-page kernel stack, ring-3 entry, the exit syscall, and
the final boot-stage marker.

`trace-check.sh` boots twice with `canq.trace` and `canq.trace.all`.  It
validates the P0 text dump, zero drops, boot-stage records, the absence of new
probes in compatibility mode, and the presence of IRQ/PIT/IPI/SMP/syscall
probes in all-probes mode.

## Next

- Extend the unpinned XFCE workload with more applications and longer
  soak runs; see [`../../docs/x86_64-desktop.md`](../../docs/x86_64-desktop.md).
- Grow the x86_64 Linux syscall ABI (user copy, `mmap`/`mprotect`/`munmap`,
  descriptors, `futex`, signals) toward the platform-neutral VFS and desktop
  stack.
- Add user-visible unmap/mprotect TLB regression tests.
- Generic IOAPIC IRQ routing and drivers (serial, virtio, ramfb).
- PERCPU-region mappings and a VMALLOC free path.
- Move the platform-neutral kernel onto this boot path and extend trace
  probes as core subsystems arrive.
