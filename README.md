# Canq

A minimal, runnable SMP RISC-V 64 kernel:

- **Linux-style context switching**: `__schedule` / `context_switch` /
  `switch_to` / `finish_task_switch`, per-CPU runqueues, only callee-saved
  registers are saved, and the kernel stack is switched;
- **Solaris-style turnstile synchronization**: a priority-ordered wait queue
  with direct ownership handoff, priority inheritance and priority-ceiling
  mutexes, so a waiter observes `owner == self` when `schedule()` returns;
- **`intrusive-collections` building blocks**: both runqueues and turnstile
  wait queues are `LinkedList<UnsafeRef<Task>>` with the list links embedded
  in each task;
- **TLA+ model checking with TLC**: the scheduler, the turnstile protocol, the
  subtle "woken while still running" race, the page-table structure, and the
  per-address-space TLB shootdown protocol;
- **Bounded engineering evidence**: Kani proofs for the real allocator/page
  primitives, Loom permutations for the lock-free handshakes, runtime
  invariants, allocation/IPI fault injection, and a fixed-seed syscall fuzzer;
- **A real Clang 23.1.6** running as a dynamically linked riscv64 musl
  process: the kernel loads `ET_DYN` binaries and `PT_INTERP`, maps shared
  libraries with file-backed `mmap`, and Clang compiles and links an
  ordinary musl C hello world using `<stdio.h>`, which the kernel then execs
  from tmpfs;
- **An interactive BusyBox `/bin/sh`** with a termios-style UART prompt,
  canonical/raw line input, external applets, `cd`/relative paths, `|`
  pipelines, input/output redirection, Linux `wait4` statuses, POSIX signals
  and shell job control (`&`, Ctrl-C, Ctrl-Z, `jobs`, `fg`, `bg`, `kill`);
- **A small VFS** with devtmpfs (`/dev/null`, `/dev/zero`, `/dev/tty`, ...),
  procfs (`/proc/version`, `/proc/cpuinfo`, `/proc/<pid>/stat`, ...), tmpfs
  directories, symlinks and a working BusyBox `ps`/`mount`;
- **Linux threads and futexes**: `CLONE_THREAD` shares the address space,
  TLS, descriptors and cwd; `futex` WAIT/WAKE/REQUEUE support musl pthread
  mutexes, condition variables and `pthread_join`; `exit_group` and
  `CLONE_CHILD_CLEARTID` wake peer threads;
- **Persistent storage**: an interrupt-driven legacy virtio-mmio block
  driver backs a write-through `/persist` filesystem with fixed 64 KiB
  slots, so files and directories survive a reboot;
- **User-space init**: `/sbin/init` reads `/etc/init.conf`, runs `sysinit`
  and `once` commands through fork/exec/wait, starts an interactive shell,
  and exits with its status;
- **Framebuffer and input**: QEMU ramfb through fw_cfg DMA, `/dev/fb0` with
  fbdev ioctls and shared device mmap, plus virtio-mmio keyboard/tablet
  devices exposed as `/dev/event0` and `/dev/event1` with basic evdev ioctls;
- **POSIX IPC and event layer**: AF_UNIX stream/datagram sockets (including
  `socketpair`, `SCM_RIGHTS`, `SO_PEERCRED` and filesystem socket names),
  `poll`/`ppoll`, epoll, eventfd, timerfd, signalfd, memfd and shared tmpfs
  mappings, writable `/run` and `/dev/shm`, `SA_SIGINFO`/`SA_RESTART`, and
  priority-inheriting `FUTEX_LOCK_PI`/`LOCK_PI2`/`UNLOCK_PI`/`TRYLOCK_PI`,
  `EOWNERDEAD`/`OWNER_DIED` reporting and robust futex lists.

The v0.8.0 release scope was: kernel threads plus user-mode
processes and threads sharing a reference-counted Sv39 address space, an
`ecall` ABI (including `clone`, `fork`/`wait`, `execve`, `sleep`, runtime
`mmap`/`munmap`/`mprotect`, and VA reuse), a sorted per-mm VMA table, recycled
ASIDs, per-task FPU context switching, and batched, concurrent per-mm TLB
shootdown.  A sleepable
per-mm range lock serializes whole mapping operations, and empty page-table
subtrees are reclaimed at runtime.  The kernel also has a timer queue backed by
`intrusive_heap` and blocking `sleep`/`fork`/`wait` semantics; the timer
handshake, fork/wait lifecycle and address-space copy are modelled in TLA+.
The copy-leaf primitive and the address-space refcount are Kani-proven, fork
copies are checked page-by-page in tests, allocation failures are injected at
every copy allocation point, and repeated QEMU runs gate the result.  Loom
models cover the refcount, shootdown slot, timer and turnstile handshakes;
IPI loss/duplication is injected with a bounded retry path; and a fixed-seed
10,000-operation syscall fuzzer exercises mmap/munmap/mprotect, fork/wait and
sleep, followed by a raw syscall phase.  `make fuzz` runs the same fuzzer
with host-selected seeds and records replayable failures.  Idle CPUs pull
runnable tasks from the busiest peer, but only tasks explicitly marked
stealable may migrate.  `spawn_on_stealable` provides this for kernel and
background work; user address spaces, IRQ top halves, executors,
console/input threads and other kernel threads stay pinned.  There is no
demand paging.  The initial file system is a read-only newc
initramfs, with a small
writable tmpfs for compiler output; the dynamic loader, per-process fd table,
auxiliary vector and Linux generic syscall surface are enough to run Alpine's
musl Clang, link and run a libc hello world, and host an interactive BusyBox
shell.  The v0.9.0 release added terminal `termios` ioctls, POSIX signal
delivery with a user `rt_sigreturn` trampoline, process groups and sessions,
foreground-process-group tracking, and BusyBox job control.  The v0.10.0
release adds a VFS mount dispatcher, devfs, a generated procfs, tmpfs
directories and symlinks, and makes `ps`, `mount`, `mkdir -p` and `ln -s`
usable in the shell.  The v0.11.0 release adds Linux `CLONE_THREAD` semantics
(shared `tgid`, TLS, `CLONE_PARENT_SETTID`/`CLONE_CHILD_CLEARTID`), a futex
wait queue, `exit_group`, and runs a real musl pthread mutex/condvar/join
test.  The v0.12.0 release adds a legacy virtio-mmio block driver, a
write-through `/persist` store, and a `/sbin/init` that runs `/etc/init.conf`
and an interactive shell.  The v0.13.0 release adds QEMU ramfb, `/dev/fb0`,
virtio input and an automated screenshot/key-injection smoke test.  The
v0.14.0 release adds the POSIX IPC/event layer, larger tmpfs mounts and
priority-inheriting PI futexes.  The v0.15.0 release adds a working Xorg
fbdev/evdev stack, XKB, fonts, pseudo-terminals and a visible xterm/xeyes
smoke test.  The v0.16.0 release adds a session D-Bus, GLib, GTK3 and a
visible GTK window smoke test.  The v0.17.0 release adds glycin image/icon
loading and a session-managed XFCE 4.20 desktop.  The v0.18.0 release adds a
PLIC top-half path, priority-band async bottom halves, an interrupt-driven
UART console RX, and interrupt-driven virtio input and block I/O.
Four harts run on QEMU `virt`, with a PLIC for external device interrupts,
a 16550 UART with interrupt-driven RX and polled TX, and timer + SBI IPI
wakeups.

## Quick start

```sh
./run.sh      # build and run the kernel self-test on QEMU (exit code 0 = pass)
./check.sh    # kernel self-test + display smoke + heap tests
make gate     # check.sh + TLC/race + Loom + Kani + trace validation
make verify   # make gate plus ten repeated QEMU stress runs
# boot /sbin/init with /persist (needs the external BusyBox initramfs):
CANQ_INITRD=/path/to/initramfs.cpio CANQ_DISK=/tmp/canq.img CANQ_INIT=1 ./run.sh
CANQ_GFX=1 ./run.sh                    # VNC desktop on 127.0.0.1:1
python3 scripts/display-smoke.py       # headless screenshot + key test
make xorg-smoke                        # Xorg + xterm + xeyes (external initramfs)
make gtk-smoke                         # Xorg + D-Bus + GTK3 window/icons (external initramfs)
make xfce-smoke                        # Xorg + D-Bus + XFCE desktop (external initramfs)
make xfce-interactive                  # XFCE panel/WM + xfce4-terminal + QMP keys
scripts/xfce-demo.sh                   # interactive XFCE demo (VNC + Thunar/terminal)
make fuzz                              # randomized in-guest syscall fuzzing
make fuzz-replay SEED=<seed> ITERS=<n> # replay one fuzz input
make loom     # Loom permutations for refcount, shootdown, timer and turnstile
CANQ_SHELL_SMOKE=1 scripts/shell-smoke.sh   # interactive BusyBox /bin/sh
```

Dependencies (already prepared under `tools/` in this workspace):

- Rust target `riscv64gc-unknown-none-elf`
- `qemu-system-riscv64` + OpenSBI (locally unpacked in `tools/sysroot`)
- JDK 21 and `tla2tools.jar` (`tools/jdk`, `tools/tla2tools.jar`)

`arch/riscv64/build.rs` also builds the embedded user program from `user/` into a separate
freestanding ELF (target directory `user/target/`), so a normal `cargo build`
produces both the kernel and the init process.  `scripts/setup-tools.sh`
documents how the QEMU/JDK/TLA+ tools are fetched.

## Kernel self-test

```
canq: RISC-V64 multicore kernel
canq: Linux-style context switch + Solaris-style turnstiles
canq: priority inheritance enabled
canq: boot hart 0, 4 harts configured
canq: hart 1 start -> 0
...
[frame] self-test ok: free=256578 allocated=5566 reserved=5566
[paging] self-test ok: Sv39 enabled, W^X + map/unmap verified
...
[test] counter=3400 expected=3400 turnstile_blocks=2400
[test] frames: free=256043 allocated=6101 reserved=5566
[paging] TLB shootdown ok: 3 acks
[paging] concurrent shootdowns ok: 32 requests in 8 rounds, max 4 in flight
[paging] IPI faults: lost IPI retried, duplicate ignored
[test] PI: eprio_before=24 (want 24), eprio_after=8 (want 8), H_seq=0, M_seq=1
[test] turnstile: nested release kept eprio=24, final eprio=8
[test] turnstile: chain X=24->8, L=24->16
[test] timer: short sleep woke first (seq 1 < 2)
[test] timer: 8 concurrent sleepers woke, queue empty
[test] timer: early expiry ignored, duplicate expiry woke once
[user] fork-copy fault injection: all allocation points clean
[user] fork-copy stress: 32 verified copies, parent isolated
[user] VMA: mprotect split/merge, fork, reuse and full-table rollback
[user] delayed reclaim: last remote switch-out freed L0/L1
[user] page-table reclaim: empty L0/L1 subtree released
[user] overlapping munmap: serialized, one winner
[user] mmap rollback: partial mapping shot down and freed
[user] embedded user ELF: 36288 bytes; testing U-mode on CPUs 1 and 2
[user] hello from U-mode
[user] syscalls, stack, .bss and usercopy checks passed
[user] exit code=0
[user] normal program exited 0 after 16 syscalls
[user] fault test: writing kernel memory
[user] fatal trap: scause=0xf sepc=0x100000814 stval=0x80000000 (task killed)
[user] kernel-memory store from U-mode trapped and killed the task
[user] TLB test: touching scratch page
[user] fatal trap: scause=0xd sepc=0x1000006b2 stval=0x100a00000 (task killed)
[paging] per-mm TLB shootdown ok (ASID 1)
[user] TLB test faulted only after the shootdown
[user] mmap test: mapping eight pages
[user] fatal trap: scause=0xd sepc=0x1000007c6 stval=0x104000000 (task killed)
[user] mmap/munmap test: mapped 8 pages, reused 4 after munmap, faulted at 0x104000000 (2 shootdown requests)
[user] thread test: two harts share one mm
[user] fatal trap: scause=0xd sepc=0x1000003d8 stval=0x10400a000 (task killed)
[user] exit code=0
[user] exit code=0
[user] thread test: shared mm survived a thread exit; concurrent munmap shot down the remote helper at 0x10400a000
[user] fork test: private copy and exit status
[user] exit code=42
[user] fork test: child status 42, parent page unchanged
[user] exit code=0
[user] fork/wait test: child status 42, private address space
[user] syscall fuzz: seed=841540765408843384 iters=10000
[user] syscall fuzz: mappings cleaned; raw phase
[user] syscall fuzz: raw phase done
[user] syscall fuzz: 10k operations, parent and four children reaped
[user] mprotect test: changing protections
[user] mprotect test: split/merge and validation passed
[user] mprotect fault test: writing a read-only page
[user] mprotect: split/merge validated, read-only write trapped
[user] waitpid test: status pointer and child reaping
[user] waitpid test: pid, status, EFAULT and ECHILD passed
[user] waitpid: pid, status pointer, EFAULT and ECHILD passed
[user] orphan test: parent exits before child
[user] orphan reparenting: child ran and was reaped by the kernel
[user] exec test: replacing the process image
[user] hello from U-mode
[user] syscalls, stack, .bss and usercopy checks passed
[user] execve: process image replaced and reaped
[user] FPU test: alternating 64-bit floating point
[user] FPU test: alternating 64-bit floating point
[user] FPU test: registers preserved across switches
[user] FPU test: registers preserved across switches
[user] FPU: state survived two tasks sharing CPU 1
[user] fs test: open/read/lseek/close
[user] fs test: initramfs file read
[user] fs: initramfs open/read/lseek/close passed
[user] musl test: exec a static musl hello
hello from static musl
tls ok
malloc ok
lazy mmap ok
musl dprintf: 42
musl printf: 42
[user] musl: static hello exited cleanly
[user] musl-dyn test: exec a PIE with ld-musl
hello from static musl
tls ok
malloc ok
lazy mmap ok
musl dprintf: 42
musl printf: 42
[user] musl-dyn: ET_DYN interpreter exited cleanly
[user] musl-shared test: exec a PIE with libfoo.so
shared lib value: 42
[user] musl-shared: libfoo.so mapped and called
[user] all user-mode tests passed; frames free=256042 allocated=6102 reserved=5566
ALL TESTS PASSED
```

The test (4 CPUs):

- 2 workers per CPU, each running 300
  `mutex.lock(); counter += 1; unlock()` cycles;
- 2 spinners per CPU that never yield, validating 10 ms timer preemption;
- 1 hog that holds the mutex across 50 yields, forcing the other workers
  into the turnstile blocking path;
- 1 test-main that waits for every task and then checks the counter and the
  number of turnstile blocks;
- a priority-inversion scenario on CPU 0: low-priority `pi-low` holds a
  mutex, high-priority `pi-high` blocks on it (donating its priority), then
  medium-priority `pi-med` spins without touching the mutex. With PI,
  `pi-low` runs at 24, completes, and hands the lock to `pi-high` before
  `pi-med` finishes; the test asserts the pre-unlock effective priority is
  24, it drops back to 8 after unlock, and `H_seq < M_seq`;
- a nested-lock restoration scenario on CPU 0: low-priority `nest-low`
  holds two mutexes, medium `nest-med` waits on the second and high
  `nest-high` waits on the first.  Releasing only the second lock must keep
  the effective priority at 24; releasing the first then drops it to 8;
- a two-hop donation chain: `chain-h` waits on A held by `chain-l`, while
  `chain-l` waits on B held by `chain-x`; the donation must reach X (24),
  then X restores to 8 after releasing B and L restores to 16 after
  releasing A;
- two timer workers sleep 20 ms and 100 ms; the shorter sleep must wake first
  and the timer queue must drain to empty;
- expected `counter = 8*300 + 1000 = 3400`, with at least one block observed;
- seventeen user-mode scenarios (plus an optional Clang smoke test):
  1. a normal ELF that exercises `write/getpid/yield/sleep` syscalls, the
     user stack, `.data`/`.bss`, bad-pointer rejection, unknown syscalls, and
     `t0`/`tp` preservation across traps;
  2. a deliberate store to a kernel address from U-mode, which must be
     killed by a store page fault;
  3. a per-mm shootdown test: the user loads a scratch page, the kernel
     unmaps it and waits for the shootdown ack, and the next user access must
     fault instead of reusing a stale TLB entry;
  4. a runtime `mmap`/`munmap` test: the user maps eight zeroed RW pages,
     frees the whole range, verifies that the next `mmap` reuses the same VA
     with fresh zero-filled frames, frees it again, and then faults.  The
     kernel checks the fault address, that the two `munmap` calls used only
     two shootdown requests (batched ranges), and that frame accounting
     returns to the baseline;
  5. a shared-mm thread test: two harts run `clone`d threads in one address
     space, each performs a concurrent `munmap` of a different page, and the
     main thread's unmap must shoot down the remote helper's stale
     translation.  A second helper then exits first to verify that dropping
     one address-space reference does not destroy the mm while the main
     thread keeps using it;
  6. a `fork`/`wait` test: the child gets a private copy of the address
     space, writes to a mapped page, exits with status 42, and the parent's
     `wait(pid)` returns 42 while the parent's copy of the page is unchanged;
  7. a fixed-seed syscall fuzz: 10,000 model operations over
     `mmap`/`munmap`/`mprotect`/read/write/invalid argument/`sleep`/`yield`
     plus four `fork`/`wait` rounds, then a randomized raw syscall phase;
  8. an `mprotect` test: split a four-page mapping, change a subrange to
     read-only, merge it back, reject W|X/unaligned/unmapped ranges, and
     verify the VMA table;
  9. an `mprotect` enforcement test: writing a read-only page must trap and
     kill only the faulting task;
 10. a `waitpid` test: a status pointer, `WNOHANG`, `ECHILD`, and an invalid
     status pointer returning `EFAULT` without reaping the child;
 11. an orphan test: the parent exits before its sleeping child; the child
     must keep running and the kernel reaper must remove it;
 12. an `execve` test: the current image is replaced with an ELF from the
     read-only image backend, the old address space is destroyed, and the
     new image exits cleanly;
 13. an FPU test: two user tasks alternate on CPU 1 while carrying a 64-bit
     floating-point accumulator across switches;
 14. a file test: open `/hello.txt` from the newc initramfs, read, lseek,
     re-read, close, and verify missing paths/bad fds fail;
 15. a static musl hello: `execve` a checked-in riscv64 musl binary linked at
     4 GiB, let musl parse the auxv, initialize TLS and run `main`; `main`
     uses `malloc`/`free`, `printf`/`dprintf`, a `PROT_NONE` anonymous
     mapping with a lazily protected page, and `munmap`.  The kernel checks
     its exit status and frame accounting;
 16. a dynamically linked musl hello: the same `main` in a PIE with
     `PT_INTERP=/lib/ld-musl-riscv64.so.1`, verifying the kernel's ET_DYN
     loader and `AT_BASE`/`AT_ENTRY` handoff;
 17. a shared-library test: `libfoo.so` is opened, file-backed mapped,
     relocated and called by the dynamic loader.

If the external initramfs contains `/bin/clang`, the same test also runs
`clang --version` and `clang -c /hello.c -o /tmp/hello.o` and verifies the
object's ELF magic.

Before those scenarios, kernel-side checks force a partial `mmap` rollback,
race two overlapping `munmap`s, verify that empty L0/L1 page-table subtrees
are reclaimed, fill the 256-entry VMA table and check rollback on exhaustion,
exercise mprotect split/merge/fork/reuse, verify deferred L0/L1 reclamation
when a remote hart leaves the mm last, inject a fork-copy allocation failure
at every allocation point, and run 32 randomized copy/verify/isolation
rounds.  The timer test
wakes eight concurrent sleepers and checks that early expiry leaves a timer
armed while duplicate expiry wakes once.  The shootdown test drops one IPI
and duplicates another; both must still collect one ack per target.

Fifteen consecutive 0.5.0 QEMU runs passed; 0.15.0 gates on `make verify`
(which runs `./check.sh`, the ramfb/input smoke, Kani, Loom and ten further
QEMU boots), on the external-initramfs smoke tests for tty signals, job
control, VFS behaviour, musl pthreads, `/persist`, and two `/sbin/init`
boots sharing one disk, on `make xorg-smoke` for the visible Xorg,
xterm and keyboard path, and on `make gtk-smoke` for the session D-Bus and
GTK3 window path.

## Physical memory

- `arch/riscv64/src/frame_alloc.rs` uses a buddy allocator: 4 KiB frames, orders 0..19
  for 2 GiB of RAM, per-order free lists and a flat free-block bitset.
  Allocations split larger blocks and frees merge with the buddy.  The
  original bitmap implementation remains in `common/src/frame_alloc.rs` as
  the Kani/host-test reference.
- `arch/riscv64/src/frames.rs` reserves OpenSBI (the first 2 MiB) and the kernel image
  (text/data/bss, boot stacks and the allocator's own bitmaps), then manages
  the rest. `init()` must run on the boot hart before any task is created.
- Task stacks (8 contiguous frames) and per-process address spaces come from
  the frame allocator.  `finish_task_switch()` drops a dead task's mm
  reference and frees its kernel stack; the last reference destroys the page
  tables and user pages.  Kernel objects use the shared size-class slab
  allocator (`common/src/slab.rs`, bound in `slab_kernel.rs`).  Slab chunks
  are 64 KiB data pages in 2 MiB segments allocated by `common/src/segment.rs`
  from the buddy frame allocator; chunk headers live in the segment metadata
  page.  Empty chunks return their pages and empty segments return their
  frames.  The same slab is the `alloc` crate global allocator, so kernel code
  can use `Box`, `Vec` and `String`.  Large requests cache whole fallback
  chunks and `trim()` returns them, so growing a `Vec` past 64 KiB does not
  permanently consume the heap.  A fallback chunk larger than one segment's
  31 data pages is mapped virtually contiguous in VMALLOC, so it may span
  physically discontiguous frames; the header lives in the mapped page below
  the data.  Fallback alignment is handled inside the chunk and is not
  limited to the 64 KiB chunk page.  `/proc/meminfo` reports `Slab`,
  `SUnreclaim` and `VmallocUsed`, and `/proc/slabinfo` lists per-class chunk
  usage plus segment and fallback counters.  Task structs use the same slab
  and are recycled: the live reference is dropped in
  `finish_task_switch`, parent/orphan links keep a zombie alive until
  `wait`/the reaper releases it, and the final drop defers the block until
  every online CPU has passed a scheduling point.
- `frames::self_test()` runs at boot and checks double free, reserved-frame
  rejection, accounting and contiguous allocation/free.
- Verified two ways: `specs/FrameAlloc.tla` (TLC) and the Kani proofs in
  `verify/` (`make kani`).

## Sv39 paging

- `arch/riscv64/src/paging_core.rs` implements the Sv39 structure: PTE encode/decode,
  canonical-address checks, the three-level walk, and
  `map` / `unmap` / `protect` / `translate` for 4 KiB leaves. The page-table
  memory is abstracted behind `PageTableMemory`, so the same source is used
  by the kernel and by Kani.
- `arch/riscv64/src/paging.rs` builds the kernel address space: all of RAM is identity
  mapped, then `.text` is tightened to RX, `.rodata` to read-only, and
  everything else (data/bss, heap, stacks, free RAM) is RW NX. The SiFive
  test finisher and the UART are mapped as device pages. Kernel mappings
  carry PTE_G so an ASID-scoped user flush does not evict them. Huge pages
  are not used yet.
- `satp` is set to Sv39/ASID 0 on the kernel root on every hart.  The boot
  self-test translates known text/data/device ranges, then maps, touches,
  protects and unmaps a scratch page, and rejects a W|X kernel mapping.
- Anonymous `mmap` accepts one read/write/execute mapping so JIT compilers
  such as PCRE2's SLJIT can write and run generated code.  File-backed
  mappings and `mprotect` still enforce W^X; `PageTable::map_jit` preserves
  the RWX leaf across fork.
- Runtime unmapping uses a batched, concurrent TLB shootdown: update the
  PTEs, `fence`, publish `{gen, start, pages, asid, target mask}` in one of
  eight slots under a per-slot seqlock, IPI every target hart, and wait for
  all acks (the initiator also self-acks) before freeing any frame.  The IPI
  handler scans every busy slot, issues `sfence.vma va, asid` for each page,
  and only then decrements the pending count.  Kernel unmaps use ASID 0 and
  `sfence.vma va, zero`, which also flushes global mappings.  `munmap` splits
  a range into batches of at most 64 pages, so one request never holds a slot
  for an unbounded time.  Callers must be in task context with IRQs enabled;
  a busy slot is only waited for with IRQs enabled.
- The runtime kernel test maps a page, has CPUs 1..3 load it, unmaps it and
  waits for the three shootdown acks (`[paging] TLB shootdown ok: 3 acks`).
  Eight rounds of four synchronized workers, one per hart, unmap different
  kernel pages at the same time; the test asserts that all four requests were
  in flight simultaneously (`[paging] concurrent shootdowns ok: 32 requests
  in 8 rounds, max 4 in flight`).  The user-mode tests exercise the per-mm
  (non-zero ASID) path, a shared mm across two harts, a batched `munmap`, and
  an overlapping-`munmap` race.
- Verified by 11 Kani harnesses (PTE round-trip, map/translate/unmap,
  cross-2 MiB walk, W^X rejection, protect preserving the PA, user/kernel
  flag separation, user mapping, canonical user-window checks, and two
  `copy_leaf` proofs for fork), the abstract `specs/PageTable.tla` model (no
  alias, W^X, valid flags), the `specs/TlbShootdown.tla` model of batched
  concurrent shootdowns (`FreedNotCached`, `CachedImpliesActive`,
  `RequestSound`, and `PendingDrains`), and the copy/lifecycle models
  described above.  The companion witness configs prove that a two-page
  batch and two in-flight requests are reachable.
- Empty user L0/L1 page-table frames are reclaimed after `munmap` when no
  other hart has the mm active; otherwise they are left for process exit.
  Not yet: huge pages and reclaiming kernel page-table frames.  ASIDs are
  recycled (see below).
- The x86_64 layout is deliberately different: a compact higher-half
  kernel, an HHDM direct map for RAM, a vmalloc/ioremap region and no
  identity mapping.  It is described in
  [`docs/vm-layout.md`](docs/vm-layout.md).  The boot path in
  [`arch/x86_64/`](arch/x86_64/) is a `common::boot::BootOps` implementation and now
  covers the kernel PML4/HHDM, LAPIC/PIT/IOAPIC
  interrupt paths, SMP AP bring-up with IPIs, VMALLOC `ioremap` and
  guard-page kernel stacks, a physical frame allocator with COW refcounts,
  a minimal VMA/COW address-space core, a per-CPU task scheduler with AP idle
  tasks, cross-CPU TLB shootdown, task migration, user remap, BSP/AP ring-3
  COW tasks and same-AS threads, a fixed-size process table with
  `fork`/`wait4`/`execve`/`exit`, a Linux x86_64 syscall ABI, a Limine
  initramfs with an ELF64 `/init`, a read-only VFS, anonymous
  `mmap`/`brk` and a static musl BusyBox probe, trace P0 rings with
  `canq.trace`/`canq.trace.all`, and a minimal ring-3 syscall test; its smoke
  tests are
  [`arch/x86_64/check.sh`](arch/x86_64/check.sh) and
  [`arch/x86_64/trace-check.sh`](arch/x86_64/trace-check.sh).  RISC-V keeps the
  identity-mapped Sv39 layout until the architecture split is complete.

## User mode and address spaces

- `arch/riscv64/src/mm.rs` owns `AddressSpace`: a private Sv39 root whose kernel root
  entries (devices and RAM) are copied from the shared kernel root, with the
  user window left empty.  User mappings live in root entry 4
  (4 GiB .. 5 GiB); user PTEs have U=1, kernel PTEs do not, so U-mode cannot
  touch kernel memory or page tables.  Each address space gets a non-zero
  ASID (0 is the kernel) from `arch/riscv64/src/asid_alloc.rs` and tracks an `mm_cpumask`
  of harts that currently have it loaded.  `AddressSpace.refs` counts the
  tasks sharing it: `clone` retains a reference before spawning a thread,
  every task releases its reference when reaped, and only the last release
  frees the user pages, page tables, root and ASID.  Destroying an address
  space asserts the active mask is empty, so no hart can still hold a
  translation for the recycled ASID.
- `mm::switch_to()` is called from `schedule()` before `__switch_to`.  On a
  switch away it executes `sfence.vma zero, asid`, clears the hart's active
  bit, then loads the next root; on a switch in it sets `satp` and the active
  bit.  A global `MM_LOCK` serializes activation with the PTE-clear +
  active-mask snapshot in `AddressSpace::unmap()`, so a hart switching in
  after an unmap either sees the new PTE or is included in the shootdown
  mask.  The lock is released before waiting for acks.
- Each mm also has a sleepable `mmap_lock` (a turnstile mutex with priority
  inheritance) held for the whole of `mmap`, `munmap`, and single-page
  `unmap`.  Unlike `MM_LOCK`, it may block, so overlapping range operations
  from threads sharing the mm are serialized without spinning with IRQs
  disabled.
- `arch/riscv64/src/asm/trap.S` uses `sscratch` for user traps: while U-mode runs it
  points at a per-hart `TrapState` holding the kernel stack top and kernel
  `tp`.  Trap entry switches to the kernel stack, restores `tp` before any
  Rust code, and saves the user `tp`/`sp` in the trap frame; trap return
  publishes the next kernel stack top and restores the user registers before
  `sret`.  `tp` and `t0` preservation across syscalls is covered by the user
  test.
- `arch/riscv64/build.rs` also packs the user ELF, the static/dynamic musl hello
  fixtures, `libfoo.so`, the dynamic loader and `/hello.txt` into a newc cpio
  initramfs.  `arch/riscv64/src/fs.rs` parses that archive (or a larger QEMU `-initrd`
  located through the DTB); `/bin/canq-user` is used by exec, `/bin/hello*`
  are the musl smoke tests, and the file syscalls read `/hello.txt`.
  `arch/riscv64/src/tmpfs.rs` adds a small writable filesystem for `/tmp`; compiler output
  is written there with `write`/`lseek`/`ftruncate`/`renameat2`, and the
  linked program is exec'd directly from tmpfs.
  `user/musl/build.sh` and `build-dyn.sh` document how to rebuild the
  fixtures; normal builds use the committed binaries so no C toolchain is
  required.
- `arch/riscv64/src/user.rs` loads the embedded user ELF: it validates the ELF64 program
  headers, maps each PT_LOAD segment with W^X user permissions (RX/R/RW),
  copies file bytes, zeroes BSS, and maps a 256-page (1 MiB) user stack with
  an unmapped guard page.  `brk` pages live in their own fixed window and
  are not tracked in the VMA table.  The loader rejects overlapping segments, W+X
  segments, non-canonical addresses, and entries outside the user window.
- Syscall ABI: `a7` selects the call, `a0..a5` are arguments, and the result
  is returned in `a0`.  Implemented calls are `write(ptr, len)`, `exit(code)`,
  `yield()`, `getpid()`, `mmap(len, prot)`, `munmap(addr, len)`,
  `mprotect(addr, len, prot)`, `clone(entry, stack, arg, cpu)`, `sleep(ms)`,
  `fork()`, `wait(pid)`, `waitpid(pid, status, options)`,
  `execve(path, argv, envp)`, `openat`, `read`, `close`, `lseek`, and the
  test-only `touched()`.  The same trap also dispatches the Linux generic
  syscall numbers used by static musl: `openat`, `close`, `lseek`, `read`,
  `write`, `writev`, `exit`/`exit_group`, `getpid`, `brk`, `mmap`, `munmap`,
  `mprotect`, `execve`, `wait4`, `set_tid_address` and `set_robust_list`,
  plus the loader/runtime calls `pread64`, `fstat`, `ftruncate`, `newfstatat`,
  `faccessat`, `readlinkat`, `getcwd`, `fcntl`, `ioctl`, `renameat2`,
  `unlinkat`, `clock_gettime`, `gettimeofday`, `nanosleep`, `getrandom`,
  `uname`, `sysinfo`, `getrusage`, `getuid`/`geteuid`/`getgid`/`getegid`,
  `gettid`, `prlimit64`, `sigaltstack`, `rt_sigaction`, `rt_sigprocmask`,
  `sched_getaffinity`, `riscv_hwprobe`, `riscv_flush_icache`, `madvise` and
  `prctl`.  `execve` copies user `argv`/`envp` into the new stack and
  resolves an initramfs or tmpfs image.  The initial stack also carries the standard auxiliary vector
  (`AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_PAGESZ`, `AT_ENTRY`, `AT_RANDOM`,
  `AT_EXECFN`, ...), which musl uses to locate `PT_TLS` and initialize the
  thread pointer.  `write` validates every page with the process page table
  and copies with `sstatus.SUM=1`; bad pointers return `-EFAULT`, unknown
  calls return `-ENOSYS`.
- `clone` creates a U-mode thread sharing the caller's mm: it validates that
  `entry` is user-executable and that the top of `stack` is user-writable,
  retains the address-space reference, and spawns the child on the requested
  online hart.  `fork` is the separate process primitive described below.
- Runtime mappings are tracked in a sorted, non-overlapping per-mm VMA table
  (64 entries): `{start, end, flags}`.  The image, stack and anonymous
  `mmap` ranges are all registered, and the table is copied by `fork`.
  `mmap` takes the first VMA gap and maps zeroed or file-backed pages as RO
  NX, RW NX or RX (W|X is rejected; PROT_NONE reserves the range without a
  leaf PTE), up to 256 MiB per call.  `MAP_FIXED` replaces a previous
  reservation/mapping; this supports mallocng's guard page and the dynamic
  loader's segment remapping.  `mprotect` can turn a PROT_NONE VMA into
  accessible pages by allocating frames, and can turn accessible pages back
  into a PROT_NONE reservation.
  `brk` owns the top 256 MiB of the user window (above the mmap window) and
  maps pages without VMA entries; `check_vmas` exempts that fixed window.  `munmap` splits
  and coalesces VMAs, then for each 64-page batch unmaps the PTEs under
  `MM_LOCK`, performs one per-mm shootdown with IRQs enabled, and frees the
  frames.  `mprotect` changes PTE flags in 64-page batches with the same
  shootdown discipline, then rewrites/coalesces the VMA table; ranges must
  be fully mapped and W|X is rejected.  A failed `mmap` follows the same
  unmap/shootdown/free order for the pages it had already installed.  After
  either path, empty L0/L1 subtrees are reclaimed when no other hart has the
  mm loaded; `reclaim_pending` defers the empty L0/L1 scan until the last
  remote hart switches out, where `switch_to` reclaims it after installing
  the next root.  `check_vmas` verifies ordering, coverage and PTE/VMA flag
  agreement in tests.  The per-mm `mmap_lock` makes overlapping
  `mmap`/`munmap`/`mprotect` calls from multiple threads execute one at a
  time; the regression test asserts that exactly one of two racing
  `munmap`s removes the range and the VA is returned once.
- User faults (page faults, access faults, illegal instructions, breakpoints,
  misaligned accesses) from SPP=0 kill only the faulting task, print the trap
  frame, and let `finish_task_switch()` release its mm reference and kernel
  stack.  The shared mm is destroyed only when the last thread exits, at
  which point every user page, page-table frame, and root frame is freed.
  A parent waiting on a faulted child observes status 139.  Frame accounting
  returns exactly to the pre-test baseline.
- The test runs the same embedded ELF in seventeen modes: normal, deliberate
  kernel-memory write, per-mm TLB shootdown, runtime `mmap`/`munmap`,
  shared-mm threads, `fork`/`wait`, seeded syscall fuzz, `mprotect`, a
  read-only write fault, `waitpid`, orphan reaping, `execve`, FPU switching,
  initramfs file I/O, a static musl hello, a dynamically linked musl hello,
  and a shared-library load; an external initramfs additionally runs Clang.  The TLB test makes the user load a
  scratch page, unmaps it from the kernel with a non-zero ASID, waits for the
  remote ack, frees the frame, and verifies that the next user access faults
  rather than using a stale translation.  The mmap test maps eight zeroed
  pages, frees them, reuses the same VA with fresh frames, frees that range,
  and then faults; the kernel verifies the fault address and request count.
  The thread test runs two harts in one mm with concurrent `munmap`s, has the
  remote helper fault after the main thread's shootdown, then lets a second
  helper exit first and verifies the main thread can still use the shared mm.
  The fork test verifies COW sharing, a private copy after a write, and that
  `wait(pid)` returns the child's status.  Additional kernel checks force a
  partial `mmap` rollback, race two overlapping `munmap` calls, and verify
  page-table reclamation.
- Limitations: `fork` requires a single-threaded process, the fixed 64-entry
  VMA table returns ENOMEM when full (mapping rollback is tested), a fixed
  1 GiB user window, no demand paging (fork shares pages copy-on-write), and
  minimal `execve`.  Signals use Canq's compact frame rather than the Linux
  `ucontext`; static and dynamic musl TLS is initialized from the auxv, and
  ET_DYN executables, `PT_INTERP` and file-backed shared libraries are
  supported; writable data lives in `/tmp` (volatile) or `/persist`
  (write-through, fixed 16 files of 64 KiB).  `munmap` is restricted to the
  mmap window;
  `mprotect` can change any registered user VMA.  User page-table frames are
  freed on exit and empty subtrees are reclaimed at runtime when no remote
  hart is active; kernel page-table frames are not.

## Processes, threads and wait

- `fork` is implemented for a single-threaded process (`mm.refs == 1`):
  `AddressSpace::fork_copy()` allocates a new root, ASID and page tables,
  shares every allocator-backed user leaf page (writable pages become
  read-only copy-on-write mappings and the frame reference count rises),
  and duplicates the VMA table.
  The parent returns the child task id; the child resumes after the `ecall`
  with `a0 = 0`.  Forked children run on the parent's CPU.
- Each `Task` records its parent, a fixed eight-slot `ChildTable`, and an
  exit status.  The pure first-free-slot allocator is Kani-checked.
  `wait(pid)` (`pid == -1` for any child) is the legacy status-returning
  call; `waitpid(pid, *status, options)` returns the reaped pid and copies
  the raw 8-bit status to a validated user pointer.  `WNOHANG` returns 0
  while a matching child is still running, an invalid status pointer returns
  `-EFAULT` without reaping, and a missing child returns `-ECHILD`.
- A parent that exits with live children moves them to a global orphan queue
  and clears their parent link.  A low-priority kernel reaper leaves live
  children queued and removes entries after `TASK_DEAD`; the orphan test
  waits for the queue to drain.  `exit` stores the low 8 bits of the user
  status; a fatal user trap reports 139.
- `clone` remains the thread primitive: it shares the address space and
  does not create a parent/child wait relationship.  `execve` replaces the
  current image and copies argv/envp to the new stack.  The auxv lets a
  static musl runtime initialize `tp`/TLS itself; the kernel does not create
  a dynamic TLS block.  Signal delivery belongs to the Linux syscall
  surface; the legacy Canq ABI has no signal calls, and multi-threaded
  processes cannot `fork`/`exec` yet.
- `AddressSpace::fork_copy()` is serialized by the per-mm range lock, so a
  concurrent mapping operation cannot change the source page tables during
  the copy.  A full TLB shootdown publishes the new write-protection before
  fork returns.  The parent and child share read-only physical pages; the
  first write by either side allocates a private copy, so a child write is
  not visible to the parent.  Task-table, child-table and kernel-stack
  exhaustion roll the spawn back and are reported to user mode as `EAGAIN`.

## Linux threads and futexes

The Linux `clone` path implements a real thread group when `CLONE_THREAD` is
set: the child shares the parent's `AddressSpace` and therefore its page
tables, file descriptors, cwd and brk; the RISC-V `tp` register is seeded
from `CLONE_SETTLS`.  `getpid` returns the thread-group id while `gettid`
returns the individual task id, and only the group leader is a waitable
child.  `CLONE_PARENT_SETTID` publishes the tid to the parent and
`CLONE_CHILD_CLEARTID` clears and futex-wakes a user word when the thread
exits.

`futex` implements `WAIT`, `WAKE`, `REQUEUE` and `CMP_REQUEUE` with a fixed
64-entry queue keyed by address space and user address.  Waiters sleep in the
timer queue and re-check wakeups, timeouts, signals and fatal-group-exit every
10 ms, which keeps the lost-wakeup reasoning small.  `exit_group` marks all
threads in the group for termination, wakes blocked or stopped ones, and the
last thread releases the shared address space.  A task woken before its
sleep deadline unlinks the pending timer before returning to user mode, so a
timer node never outlives the kernel stack that holds it.  Wake paths only
enqueue blocked tasks, so timer expiry, SIGCONT and group exit cannot queue a
task twice.

The optional external-initramfs test compiles a musl C program with
`pthread_create`, a contended mutex, a condition variable, a timed condition
wait, `pthread_join`, a detached thread blocked in a condition variable, and
process exit while that thread is still waiting:

```text
pthread ok: counter=4 sum=10
```

The embedded `make verify` image also has a raw Linux clone/futex test: the
parent creates a thread, wakes it through futex, waits for `CLEARTID`,
verifies `getpid`/`gettid`, then calls `exit_group` while a second thread is
blocked in futex and checks that the address space is reaped.

### Thread limitations

- Signal dispositions and the blocked mask are copied at clone time rather
  than shared through a thread-group structure, so a later `sigaction` in
  one thread does not update its peers.  `CLONE_SIGHAND` is otherwise
  accepted.
- `fork`/`execve` still require a single-threaded process
  (`AddressSpace::refs() == 1`).
- The group leader becomes reapable when it exits even if other threads are
  still running; Linux keeps the whole group as a zombie until the last
  thread exits.
- The futex queue supports the operations musl needs; PI/robust futexes,
  `WAKE_OP` and `WAIT_BITSET` are not implemented.  Wakeups have up to a
  10 ms polling delay.
- The legacy Canq `SYS_CLONE` also shares the address space but keeps the
  old independent-task semantics, so a fault in one such thread does not
  kill its peers.

## Interrupts and async bottom halves

- `arch/riscv64/src/irq.rs` drives the QEMU `virt` PLIC (`0xc000000`, 95 sources, one
  S-mode context per hart) and keeps a static `IrqDesc` per source with one
  top-half handler, an enable flag and a hit counter.
- Cause 9 claims one source, runs its handler and completes it.  An
  unhandled source is disabled rather than completed forever.
- `arch/riscv64/src/exec.rs` provides three executor tasks pinned to hart 0
  (`PRIO_HIGH`/`PRIO_MED`/`PRIO_LOW`).  Static `AsyncTask<N>` nodes hold
  inline futures, so interrupt top halves can wake bottom halves without
  allocating.  Wakes that arrive before the first poll or during a poll are
  latched.  `wait_for_wake()` parks a future and `yield_now()` yields FIFO
  within a band.
- UART0 RX is the first real user: the top half drains the 16550 FIFO into a
  256-byte ring and posts a semaphore for a dedicated HIGH-priority
  `console-rx` kernel thread.  Signal characters, echo and the input queue
  are handled there, so Ctrl-C/Ctrl-Z work without a reader and the input
  path takes no executor hop.  TX remains polled.
- Virtio input is the second user: each legacy virtio-mmio slot maps to PLIC
  source `slot + 1`; the top half acknowledges the device and wakes a
  HIGH-priority `input-rx` kernel thread.  The thread drains the used ring,
  queues evdev events and re-arms the buffers.  The timer no longer polls
  input devices.
- The boot self-test drives a byte through the real UART RX path with the
  16550 loopback mode and checks that every hart re-armed its S-mode PLIC
  enables after OpenSBI's warm start.  `display-smoke` sends a key through
  the virtio-input IRQ path.  Executors are still pinned to hart 0, and
  there is no MSI-X or interrupt affinity control yet.  See
  [`docs/irq.md`](docs/irq.md).

## Intrusive timer heap

- `intrusive_heap/` is a dependency-free `no_std` crate implementing an
  intrusive binary **min-heap**, modeled after NVIDIA stdexec's
  [`intrusive_heap.hpp`](https://github.com/NVIDIA/stdexec/blob/main/include/exec/detail/intrusive_heap.hpp).
  It keeps the same `prev`/`left`/`right` node layout and the
  `insert` / `front` / `pop_front` / `erase` API, but the Rust implementation
  is independent and uses explicit parent/child swaps for sift-up and
  sift-down rather than the fused rotation path.
- A node embeds a `HeapLink<T>` (`Cell<*mut T>` links) and implements the
  unsafe `HeapNode` trait (`type Key: Ord`, `key()`, `heap_link()`).  The heap
  stores raw pointers and never allocates or owns nodes: the caller keeps
  them pinned and alive, keeps one stable `NonNull` per linked node, and does
  not create a new `&mut` reference while the node is in the heap.
- API: `IntrusiveHeap::new`, `len`, `is_empty`, `front`, `insert`,
  `pop_front`, `erase`, `clear`.  Insert/pop/erase are O(log n); front, len
  and is_empty are O(1).  A node may be in at most one heap, and its key must
  not change while linked (erase, update, reinsert to re-arm a timer).
- Kernel use: `arch/riscv64/src/timer.rs` wraps the heap in an `IrqSpinLock`, keyed by
  absolute `rdtime` deadlines.  A blocked task keeps its `Timer` node on its
  own kernel stack; the 10 ms timer interrupt pops expired nodes and wakes
  their tasks.  `sleep_ms` marks the task `TASK_BLOCKED` while holding the
  timer lock, so a deadline that expires on another hart cannot lose the
  wakeup.  The timer lock is released before taking the runqueue lock.  A
  task woken early (for example by `exit_group`) unlinks its still-pending
  timer before returning, so the node never outlives its kernel stack; wake
  paths only enqueue tasks that are actually blocked.
- Callback timers use 32 static slots and a generation-tagged `TimerId`.
  `timer::start(deadline, callback, arg)` returns an id; `timer::cancel(id)`
  erases the slot and rejects stale ids after reuse.  Expiry frees the slot
  and calls the callback after releasing the heap lock, so callbacks may arm
  or cancel other timers but must not block.  The boot test covers cancel
  before expiry, expiry before cancel, stale ids and slot reuse.
- The timer interrupt test runs two tasks sleeping 20 ms and 100 ms,
  verifies the shorter sleep wakes first and that the queue drains to empty.
  User mode also implements `sleep(ms)`.
- Verified by 9 host tests, including erasing every tree position, duplicate
  keys, `clear`/`Drop` link cleanup, and 12,000 randomized operations across
  three seeds checked against a `Vec` model.  `make heap-test` runs the host
  suite; `make heap-build` builds the crate for
  `riscv64gc-unknown-none-elf`.  Miri (`cargo +nightly miri test`) also
  passes all 9 tests under Stacked Borrows.
- Not yet: a general timer-cancel API, per-process timers/alarms, timeouts
  on blocking primitives, and a dynamic tick.

## Context switching (Linux style)

| Linux | Canq |
|---|---|
| `__schedule()` | `sched::schedule()` |
| `context_switch()` | the `__switch_to()` call inside `schedule()` |
| `switch_mm()` | `mm::switch_to()` (`satp` + `mm_cpumask`) |
| `switch_to(prev, next, last)` | `asm/switch.S::__switch_to` |
| `finish_task_switch(prev)` | `sched::finish_task_switch(last)` |
| `TIF_NEED_RESCHED` | `Cpu::need_resched` |
| per-CPU `rq` | `Cpu::rq: IrqSpinLock<RunQueue>` |
| `ret_from_fork` | `asm/switch.S::first_switch` |

`__switch_to` pushes only `ra + s0..s11` (112 bytes), stores `sp` into
`Task.sp` (offset 0), and restores the target task's frame. The resumed task
"returns" from its own call site with `a0` holding the task that switched it
in. This is exactly Linux's `switch_to` return-value trick and avoids extra
bookkeeping.  `__switch_to` only switches the kernel context; user registers
live in the trap frame on the task's kernel stack and are restored by
`trap_return` / `enter_user`.

Scheduler flow:

1. disable IRQs and take the current CPU's runqueue lock;
2. if `prev` is still runnable, enqueue it (idempotent via `on_rq`);
   `TASK_BLOCKED` and `TASK_DEAD` tasks are not enqueued;
3. pop `next` from the head, or use the idle task if the queue is empty;
4. set `current`, clear `need_resched`, and release the lock;
5. `mm::switch_to(prev->mm, next->mm)` (no-op for kernel threads);
6. `__switch_to(prev, next)`;
7. after resuming, run `finish_task_switch(last)`, which destroys a dead
   task's address space, frees its kernel stack, and drops its live
   reference; the Task block returns to the slab after parents/orphans and
   spawner pins release their references and an RCU-style grace period
   passes.

The timer interrupt sets `need_resched`, and `schedule()` runs before
returning from the trap, mirroring Linux's preempt-at-IRQ-exit path.

Task lifetime: a task starts with one reference for being alive.  A child
entry in its parent's table (or in the orphan list) adds one, and pinned
spawns (`spawn_user_task`/`spawn_with_mm_pinned` plus the `*_pinned` user
helpers) add one for a caller that needs to inspect the task after it exits.
`finish_task_switch` drops the live reference; `wait`, the orphan reaper and
explicit `task_release` drop the others.  The final drop puts the block on a
deferred-free list.  `schedule()` drains that list only when every online
CPU has reached a scheduling point since the drop, which protects transient
`find_task` lookups and IRQ-disabled PI/wake paths that may still hold a raw
pointer.  Task structs therefore return to the slab and are reused by later
spawns.

## Turnstiles (Solaris style)

Each `Mutex<T>` embeds a `Turnstile`:

- `owner`: the current holder (an atomic pointer, readable lock-free by the
  PI chain walk);
- `waiters`: the wait queue (an intrusive linked list, priority-ordered on
  wake; FIFO within equal priority);
- `ceiling`: the minimum effective priority while the turnstile is held.
  A plain `Mutex` uses 0; `CeilingMutex::new(data, ceiling)` supplies the
  highest priority that can contend on that object;
- `owner_link`: links the turnstile into the owner's `Task::owned` list, so
  priority restoration can consider every lock the task still holds;
- `blocked_total`: a block counter used by the tests.

`Task::pi` packs the effective priority in the low 8 bits and a PI sequence
in the upper 24 bits.  Raising a priority is one CAS; lowering it is a CAS
that also matches the sequence, so a concurrent donation either invalidates
the CAS or immediately overwrites the lowered value.

`lock()` contention path:

```
irq_save
turnstile.lock_raw()
if owner == null       -> owner = self; link into Task::owned; return
if owner == self       -> panic("recursive turnstile lock")
else                   -> state = BLOCKED
                          waiting_on = &turnstile
                          waiters.push_back(self)
                          propagate_priority(owner, self.eprio)
drop turnstile lock
schedule()             // enter the scheduler with IRQs disabled
```

`unlock()`:

```
irq_save
turnstile.lock_raw()
unlink self from Task::owned
w = highest_priority_waiter()          // FIFO among equals
if w: waiting_on[w] = null
      owner = w; link turnstile into w.owned
else: owner = null
drop turnstile lock
recompute_priority(self)               // all remaining held locks
if w: recompute_priority(w)
      wake w on its CPU runqueue (or SBI IPI)
irq_restore
```

Key points:

- **Priority inheritance**: a waiter donates its effective priority to the
  owner. If the owner is itself blocked, `propagate_priority()` follows
  `Task::waiting_on` up the turnstile chain (bounded to 8 hops with cycle
  detection) and kicks the affected CPUs.
- **Nested-lock restoration**: `recompute_priority()` takes the maximum of
  the task's base priority, the waiter priority and the ceiling of every
  turnstile it still owns.  Releasing one of several contended mutexes
  therefore does not drop a donation that belongs to another held mutex;
  releasing the last one restores the base priority.  The handoff target is
  recomputed the same way before it is woken.
- **Priority ceiling**: holding a `CeilingMutex` raises the owner to at least
  the configured ceiling even before a waiter appears, so a medium-priority
  task cannot preempt a low-priority holder and delay a high-priority waiter.
  A waiter that outranks the ceiling still raises the owner through ordinary
  inheritance.  The boot test checks the raised/restored effective priority,
  the blocked waiter and the final value.  This is ceiling elevation, not
  the full immediate-ceiling admission/deadlock-avoidance protocol.
- **No lost wakeups**: a waiter marks itself `BLOCKED` and enqueues while
  holding the turnstile lock, and an unlocker can only remove it afterwards.
  If the waiter has already been woken and queued by the time it calls
  `schedule()`, `on_rq` makes the enqueue idempotent and the scheduler may
  simply pick it and continue.
- **Direct handoff**: after waking, the waiter re-checks `owner == self` and
  returns from `lock()` without contending again. This avoids a thundering
  herd and preserves FIFO within a priority level.
- **Deliberate differences from Solaris** (see `arch/riscv64/src/sync.rs`): the turnstile
  is embedded in the mutex instead of living in a global hash table; wake-one
  plus ownership handoff instead of wake-all; the chain walk is bounded
  rather than unbounded.  The per-task held-lock list makes nested
  restoration possible without a global turnstile hash.

## TLA+ model checking

`specs/Canq.tla` models the protocol above. `specs/Canq.cfg` checks safety:

```sh
make tlc        # scheduler, work stealing, allocators, paging, timer, fork, address-space copy
make race       # prove the critical race is reachable (expects a violation)
make kani       # frame/ASID/Sv39, refcount and copy_leaf proofs
make loom       # refcount, shootdown, timer and turnstile permutations
make gate       # fixed gate: check + TLC/race + Loom + Kani + trace
make verify     # make gate + ten repeated QEMU stress runs
make heap-test  # host tests for the intrusive timer heap
make heap-build # no_std build of the heap for riscv64gc-unknown-none-elf
```

Verified invariants (3 tasks with priorities 1..3, 1 CPU, at most 2
contended enqueues; the race config uses 2 tasks on 2 CPUs):

- `MutualExclusion`: at most one task in the critical section at any time;
- `OwnerConsistent`: the task in the critical section is the owner, and a
  pending handoff owner always has `woken` set;
- `NoLostWaiter`: a non-empty turnstile queue implies an owner exists (there
  is never a waiter without someone able to wake it);
- `WokenNotQueued` / `OnRqState` / `CsState`: handoff, runqueue, current-task
  and critical-section states are mutually consistent;
- `EprioAtLeastBase`: effective priority never drops below the static one;
- `OwnerInherits`: while a task waits, the owner's effective priority is at
  least the waiter's — the core anti-inversion guarantee;
- `RestoredWhenIdle`: after a handoff with no waiters, the old owner is back
  at its base priority;
- liveness: under fairness, `blocked => eventually in the critical section`.

The frame allocator has its own model, `specs/FrameAlloc.tla`: partition
(`free ∪ allocated = managed \ reserved`), disjointness, reserved-frame
safety and accounting are checked under arbitrary alloc/free interleavings;
TLC reports `144 distinct states` and `No error has been found`.

`specs/PageTable.tla` checks the abstract mapping structure under
map/unmap/protect interleavings (`NoAlias`, `WxorX`, `ValidAll`); TLC
reports `14800 distinct states` and `No error has been found`.
`specs/TlbShootdown.tla` checks the batched, concurrent shootdown protocol:
`FreedNotCached` (no CPU holds a translation for a freed page),
`CachedImpliesActive` (a cached page always belongs to the mm currently
loaded on that CPU), `MappedNotFreed`, `RequestSound` (an in-flight request
only covers unmapped, not-yet-freed pages), and the `PendingDrains` liveness
property under fairness (453922 distinct states, up to 2 MMs, 3 pages, 2
CPUs, 2 in-flight requests, and 2-page batches).  The witness configs in
`specs/TlbShootdownWitness.tla` independently prove that a two-page batch
and two concurrent requests are reachable.

`specs/Timer.tla` models blocking sleep over the global deadline queue:
insert-and-block is atomic under the timer lock, the periodic interrupt
advances time, expired timers wake their tasks, and waking is separate from
resuming.  It checks `BlockedHasTimer` (no lost wakeup), `ReadyHasNoTimer`,
`TimerUnique`, `WakeNotEarly`, plus `PendingDrains` and `SleepWakes` under
fairness (2845 distinct states).

`specs/AddressSpaceCopy.tla` models the fork copy loop: each source VA is
copied into a fresh frame with the source value.  It checks `SourceStable`,
`SourceContentStable`, `NoAliasing`, `UniqueDstFrames`, `CopiedSound`, and
`EventuallyCopied` under fairness (34 distinct states).

`specs/Fork.tla` checks the process lifecycle: `ParentSound`,
`WaitOnlyDead`, `WaitParent`, `WaitOnce`, `StableExitStatus`, and the
`WaitsConverge` liveness property under fairness; a parent may not exit
while it still has an un-waited dead child (132098 distinct states).

`specs/WorkStealing.tla` checks idle-runqueue stealing: `UniquePlacement` (a
task is never queued or running in two places), `NoLost` (every task is
queued, running or done), `PinnedStaysHome` (non-stealable tasks never leave
their home CPU), and the `AllDone` liveness property under fairness.  A thief
may take only while its own runqueue is empty, and only from the `Stealable`
set; the take-and-run step is atomic in the model because the implementation
keeps IRQs disabled and runs the stolen task directly.  The model assumes a
queued task is off-CPU; the implementation enforces this with `Task.on_cpu`
and skips any task whose context is still live.  TLC reports 61 distinct
states for 2 CPUs and 3 tasks (2 of them stealable) with no error.

`specs/GlobalQueue.tla` models the Stage 1 x86_64 scheduler: one global FIFO
ready queue, a per-CPU current task, pinned tasks, and the
spawn/schedule/yield/block/wake/finish/switch transitions.  The queue is FIFO
among tasks eligible for the scheduling CPU.  During a handoff a task may
already be in the queue while still `on_cpu`; `Schedule` skips it until
`Switch` completes, which is the model counterpart of `Task.on_cpu` and
`finish_switch`.  It checks `UniquePlacement`/`NoLost`, `NoDuplicateInQueue`,
`NoDoubleRun`, `OnCpuMatchesRun`, and `PinnedStaysHome`.  `irq_enabled` and
`Preempt` model the local interrupt mask and timer/IPI preemption at action
boundaries: `Preempt` is enabled only while interrupts are on, and
Yield/Block/Finish enter the scheduler with interrupts off; `Switch`
re-enables them.  This is still an action-boundary model, not an
instruction-level model of GS/swapgs or a stale current-task read.
`GlobalQueue.cfg` disables blocking and checks `AllDone` under fairness (494
distinct states); `GlobalQueuePinned.cfg` pins task 1 to CPU 0, enables
blocking, and checks `ReadyRuns` (780 distinct states).  `GlobalQueueRace.cfg`
deliberately sets `RespectOnCpu = FALSE`; `make tlc-race` requires TLC to
report a `NoDoubleRun` violation (CPU 1 schedules a task after CPU 0 yielded
it but before the context switch completed), which demonstrates that the
invariant catches the handoff race.  Idle contexts are represented by
`run[c] = None`, not by a task in the queue.  Running-task migration and the
idle-CPU wakeup race are outside this model; Stage 1 only changes affinity,
and a running task moves after its next yield.

`specs/GlobalQueueIrq.tla` is the smaller intra-core companion: syscall
entry/exit (`swapgs`, IF masking), `SyscallSti`, `ReadCurrent`, `UseCurrent`,
`Preempt`, `Schedule` and `LeaveKernel`.  It models a task that reads its CPU
snapshot, is preempted in the kernel and resumes on another CPU.  The correct
configuration checks `GsMatchesMode`, `NoDoubleRun` and `NoStaleUse` (18
distinct states).  `GlobalQueueIrqStale.cfg` enables `BuggyUse` and requires
TLC to report `NoStaleUse`; `GlobalQueueIrqGs.cfg` enables `BuggyGs` and
requires `GsMatchesMode`.  `make tlc-irq-race` runs both intentionally failing
configurations.

`specs/CowConcurrent.tla` isolates the COW race the scheduler exposed once
process tasks could run concurrently: a parent and child map the same frame,
two CPUs fault the child PTE, and without serialization both drop the shared
frame while the parent still maps it.  The serialized configuration checks
`MappedLive`, `NoBadAccess` and `NoDoubleFree` (3 distinct states).
`CowConcurrentBug.cfg` leaves the fault steps unserialized; `make tlc-cow-race`
requires TLC to report a `MappedLive` violation.  This is the protocol the mm
fix must implement (a per-page/address-space lock or equivalent atomic
read-copy-remap-drop).

`make kani` runs the bounded proofs in `verify/` against the exact kernel
source: 5 frame-allocator harnesses (reserved frames never allocated,
unique/aligned allocation, reserved/double-free rejection, invariants under
arbitrary alloc/free sequences, contiguous allocation), 5 ASID allocator
harnesses (ASID 0 reserved, unique non-zero allocation, double/invalid-free
rejection, reuse, and arbitrary alloc/free invariants), and 11 Sv39 harnesses
(PTE round-trip, map/translate/unmap, cross-2 MiB walk, W^X rejection,
protect preserving the PA, user/kernel flag separation, user mapping,
canonical user-window checks, user W^X rejection, and two `copy_leaf`
harnesses for fork's leaf-copy primitive), 2 reference-count harnesses
(last release is unique and arbitrary retain/release sequences match an
integer model), 1 child-slot allocator harness (the first free slot is
in range, free and reports full exactly when the table is full), and 2
slab-allocator harnesses (class rounding and LIFO free-list reuse) — all 26
pass with 0 failures.  The timer handshake and
fork/wait lifecycle are covered by the TLA+ models; the concrete copy-leaf
and refcount primitives are also Kani-proven.  The full page-table traversal
and timer-queue internals remain runtime-checked rather than formally refined
to the Rust implementation; the timer lock/expiry handshake additionally has
a Loom model.

TLC results: safety and liveness both finish with `468 distinct states` and
`No error has been found` (the set-based encoding keeps the PI model small).
`specs/CanqRace.cfg` finds a state where a waiter has `woken = TRUE` while
still `pc = S_BLOCKING` and queued on its runqueue, proving that the model
covers the trickiest interleaving: a waiter that is still running on its CPU
has already been handed the lock by an unlocker on another CPU.

A negative control was also run: removing the donation from `LockEnqueue`
makes TLC report `Invariant OwnerInherits is violated`, confirming that the
PI property is actually exercised.

Model boundaries: one turnstile, one-hop inheritance in the model (the
kernel's bounded multi-hop chain walk is not modelled yet), CPU-affine tasks
in `Canq.tla` (migration is modelled separately in `WorkStealing.tla`),
a `MaxTickets` bound to keep the state space finite, set-based run/wait
queues (FIFO within equal priority is encoded by ticket tie-breaks),
shootdown batches of at most two pages and at most two concurrent requests,
a bounded `MaxOps`, and no weak-memory or assembly-level modelling (the
latter is covered by the QEMU tests).  The model does not include the fixed
eight-slot limit or the VMA table capacity; those are implementation bounds.
The Timer model abstracts the intrusive heap and timer-lock/IRQ interleaving;
Fork abstracts page contents to AddressSpaceCopy.  None of these is yet a
mechanized refinement proof against the Rust implementation.

## Engineering-confidence verification

The project does **not** claim Rust ↔ TLA+ refinement.  Instead, the runtime
paths are backed by six layers:

- **Kani on real code**: `RefCount`, `ChildTable::first_free_slot`,
  `Slab` class/free-list logic, `PageTable::copy_leaf` and the existing
  frame/ASID/Sv39 cores.  Bounds are explicit in each harness.
- **Loom/permutation models**: `loom_models/` compiles the real
  `arch/riscv64/src/refcount.rs` and `common/src/shootdown.rs` with Loom atomics, so those tests
  explore preemptions, duplicate acknowledgements and last-release
  uniqueness on the kernel's own slot/seqlock code.  The timer and turnstile
  models remain protocol mirrors; the timer model adds callback-timer
  cancel/expire exclusivity and stale-generation reuse, and the turnstile
  model covers direct handoff, priority-ordered mutual exclusion and
  priority-ceiling holder elevation.
- **Runtime invariants**: `sched::check_children` validates parent links and
  duplicate child slots after fork/wait; the timer asserts that a sleep can
  only return unblocked and that a deadline never fires for a dead task; the
  refcount asserts underflow/overflow; every shootdown verifies its final
  pending count and per-hart generation, and `check_idle_slots` validates all
  eight slots after stress.  `sched::check_pi` verifies that each held
  turnstile still points at the task and that its effective priority equals
  the maximum of its base priority and all held waiter priorities; task exit
  panics if a turnstile is still held.  `mm::check_vmas` verifies sorted,
  non-overlapping VMAs, complete PTE coverage and PTE/VMA flag agreement.
  `switch_to` rejects a null or unaligned address-space root, the user-entry
  and trap-return paths require `sepc` to remain inside the user window, and
  fatal user traps log the task, hart, mm and root table.
- **Runtime trace validation**: booting with `canq.trace` records shootdown
  publish/ack/retire and timer arm/expire/cancel events in a bounded ring.
  `make trace` replays them and checks ordering invariants from the TLA+
  shootdown/timer models: every target acks once before retire, no ack comes
  from an untargeted hart, and no timer expires before its deadline.  The
  trace smoke also fails on ring overflow, so the validated window is
  explicit.  The design for a general low-overhead probe framework, per-CPU
  binary rings, aggregations and latency histograms is in
  [`docs/trace.md`](docs/trace.md); the current ring is its
  protocol-validation subset.
- **Fork-copy equivalence and fault injection**: with test verification
  enabled, `AddressSpace::fork_copy` walks both page tables and checks every
  mapping's flags, shared frame reference count and leaf count.  An
  allocation budget fails the copy at every table/page allocation point; the
  test checks that the source mappings and contents are intact and no frames
  leak.  Separately,
  the next shootdown IPI can be dropped or duplicated: the bounded retry path
  must still collect exactly one acknowledgement per target.
- **Syscall fuzzing**: the kernel self-test runs a fixed-seed 10,000
  operation fuzz over `mmap`/`munmap`/`mprotect` (including split/merge,
  partial unmaps and VA reuse), page reads/writes, invalid arguments,
  `sleep`, `yield` and four `fork`/`wait` rounds.  The default boot also has
  a raw syscall phase that drives path lookup, descriptors, copy-to/from-user
  and socket/event/timer interfaces with random arguments and invalid
  pointers.  `make fuzz` boots only the fuzzer with host-selected seeds;
  `make fuzz-replay` reruns one seed.  Failures are logged with a replay
  script under `fuzz-out/`.  See [`docs/fuzzing.md`](docs/fuzzing.md).

`make gate` runs the fixed merge gate: RISC-V and x86_64 QEMU boot/regression
smoke tests, heap checks, TLC safety/liveness/witnesses, the race witness,
exact-source and mirror Loom models, Kani, and runtime trace validation.  `make verify` adds ten repeated
QEMU boots.  The kernel self-test also performs 32 randomized
copy/verify/isolation rounds, eight concurrent timer sleepers, nested-lock
priority restoration, a two-hop H -> A -> B donation chain, `waitpid` status
copying, orphan reaping, a work-stealing test that queues eight stealable
tasks on one CPU and asserts that at least two harts ran them after idle
steals, and a Task-struct reclamation test that spawns and reaps 256
short-lived tasks in batches and verifies the Task slab returns to its
baseline.

`make verify` is the single gate.  It is bounded/evidence-based verification,
not a proof of the full Rust implementation.  Install the optional
repository-managed hook with `make hooks` to run `make gate` before every
commit; `SKIP_GATE=1` bypasses it for emergencies.

## Clang milestone

**Implemented.**  The kernel runs Alpine's riscv64 musl Clang 23.1.6 as a
dynamically linked process:

```text
[user] clang test: exec /bin/clang --version
Alpine clang version 23.1.6
Target: riscv64-alpine-linux-musl
Thread model: posix
[user] clang: --version exited cleanly
[user] clang compile test: -c /hello_world.c -o /tmp/hello.o
[user] clang: -c wrote a 1736-byte ELF object
[user] clang link test: ld.lld libc hello world
[user] clang: ld.lld wrote a 8664-byte executable
[user] clang run test: exec /tmp/hello
hello from libc on canq
[user] clang: hello_world ran from tmpfs
```

`scripts/clang-smoke.sh` extracts the pinned Alpine packages (including
`ld.lld`, `musl-dev`, `compiler-rt` and `linux-headers`) fetched by
`scripts/fetch-clang.sh`, builds a ~236 MiB external newc archive with
`scripts/mkinitramfs.py`, and boots QEMU with `-initrd` (the kernel reads the
range from the DTB and reserves it).  The normal `make verify` gate uses the
small embedded initramfs and skips the optional Clang phase, so it needs no
compiler packages.  The staged design and the remaining self-hosting work are
in [`docs/clang.md`](docs/clang.md).

## Interactive shell

**Implemented.**  The external initramfs can boot BusyBox 1.38.0 as
dynamically linked `/bin/sh`.  The kernel provides a termios-style UART line
discipline, `fork` via Linux `clone`, `execve` with descriptor inheritance,
pipes, redirected descriptors, `chdir`/`getcwd`, directory enumeration,
Linux `wait4` status encoding, POSIX signals, process groups and job
control.  A scripted session looks like:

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

`scripts/shell-smoke.sh` reuses the Clang/BusyBox external initramfs and
drives QEMU's stdin/stdout through `scripts/shell-smoke.py`.  The shell is
requested with the `canq.shell` boot argument (`CANQ_INITRD=... CANQ_SHELL=1
./run.sh`).
Job control, terminal ioctls and signal delivery are implemented.  The VFS
section below covers `/dev`, `/proc`, tmpfs directories and symlinks.
See [`docs/shell.md`](docs/shell.md) and [`docs/vfs.md`](docs/vfs.md).

## Layout

```
arch/riscv64/src/
  asm/boot.S      boot, BSS clearing, HSM secondary entry
  asm/trap.S      full trap frame save/restore
  asm/switch.S    __switch_to and first_switch
  asm/fpu.S       FPU register save/restore
  cpu.rs          per-hart state (tp register), IRQ primitives, CpuOps binding
  sched.rs        Task, runqueue, schedule, switch, exit, mm switch
  sync.rs         IrqSpinLock, Turnstile, Mutex and CeilingMutex (handoff, PI, ceiling)
  timer.rs        intrusive timer queue and blocking sleep
  futex.rs        futex wait/requeue plus turnstile-backed PI futexes
  eventfd.rs      eventfd counters and poll readiness
  timerfd.rs      timerfd objects
  signalfd.rs     pending-signal file descriptors
  epoll.rs        level-triggered epoll
  unix_socket.rs  AF_UNIX sockets/SCM_RIGHTS over common::unix_socket
  ramfb.rs        fw_cfg ramfb configuration and framebuffer
  virtio_input.rs IRQ-driven legacy virtio-mmio keyboard/tablet and evdev queues
  trap.rs         trap frame, sscratch/TrapState, timer/IPI/exceptions,
                  shared TrapContext/SyscallFrame impls
  sbi.rs          TIME / IPI / HSM
  slab_kernel.rs  segment-backed slab binding, GlobalAlloc and self-tests
  asid_alloc.rs   16-bit ASID bitmap allocator (arch independent)
  frame_alloc.rs  buddy physical frame allocator (bitmap reference)
  frames.rs       RAM layout, reservations, task stacks
  paging_core.rs  Sv39 PTE/walk/map/unmap/protect (arch independent)
  paging.rs       kernel address space, W^X, satp, TLB shootdown
  refcount.rs     AtomicUsize refcount shared with Kani
  mm.rs           refcounted AddressSpace, ASIDs, switch/destroy, VMA table
  proc.rs         fixed process table: pid/parent, groups, exit/wait, signals
  fs.rs           newc initramfs parser, DTB initrd and file lookup
  tmpfs.rs        /tmp, /run, /dev/shm and /persist over common::memfs
  pipe.rs         fixed-pool pipes for shell pipelines
  vfs.rs          mount dispatch, path resolution over common::vfs/memfs
  virtio_blk.rs   IRQ-driven legacy virtio-mmio block driver
  devfs.rs        /dev null, zero, full, console, random
  procfs.rs       generated /proc system and per-pid files
  tty.rs          termios defaults/foreground group over common::tty
  pty.rs          pseudo-terminal pool over common::pty
  signal.rs       signal state, delivery, signal frame and rt_sigreturn
  user.rs         ELF loader, Linux/Canq syscall dispatch, auxv and user tests
  console.rs      16550 UART RX interrupts, line discipline and polled TX
  main.rs         RISC-V BootOps phases and self-tests
arch/x86_64/      x86_64 kernel crate, userland probe, desktop initramfs tools
                  and image/smoke scripts; its kernel builds into its own target/
common/           shared protocol and data-structure crate, including the
                  per-priority runqueue core, trap/syscall frame contract,
                  CpuOps, boot stage runner, syscall/VFS/fd ABI policy, VFS
                  object traits, shared file syscall handler bodies and
                  descriptor lifecycle/poll-scan policy, IPC/event object
                  state machines, the AF_UNIX endpoint core, the
                  memory-file/overlay table core and the shared
                  termios/PTY state machine (see docs/unification.md)
user/             freestanding test/init program (built by arch/riscv64/build.rs)
user/musl/        static/dynamic musl fixtures and rebuild scripts
                  (need riscv64 musl sysroots and compiler-rt builtins)
scripts/          mkinitramfs.py, fetch-clang.sh, clang-smoke.sh,
                  shell-smoke.sh, shell-smoke.py, init-smoke.py,
                  display-smoke.py
intrusive_heap/   standalone no_std intrusive min-heap (timer building block)
loom_models/      Loom/permutation models (refcount/shootdown use kernel source)
verify/           Kani proofs for frame_alloc, asid_alloc, paging_core, refcount,
                  child_table, task handles, reaping and process policy
specs/
  FrameAlloc.tla  TLA+ model of the physical frame allocator
  PageTable.tla   TLA+ model of the abstract Sv39 mapping
  TlbShootdown.tla TLA+ model of batched concurrent shootdowns
  TlbShootdownWitness.tla reachability witnesses for batching/concurrency
  TlbShootdown*.cfg main, concurrency and batching configurations
  Timer.tla       TLA+ model of blocking sleep and timer wakeups
  AddressSpaceCopy.tla TLA+ model of fork's copy-on-write page sharing
  Fork.tla        TLA+ model of fork/wait/exit-status lifecycle
  WorkStealing.tla TLA+ model of idle-runqueue task stealing
  Canq.tla        TLA+ model of the scheduler + turnstile
  Canq.cfg        safety checks
  CanqLive.cfg    liveness checks
  CanqRace.cfg    race reachability witness (expected to fail)
```

## Limitations and next steps

- Threads share an address space through refcounted `AddressSpace` objects.
  `fork`/`wait`/`waitpid`/exit status exist, but only for single-threaded
  processes.  `execve` is minimal; static and dynamic musl initialize TLS
  from the auxv, and ET_DYN/PT_INTERP plus file-backed shared libraries are
  supported.  There is no per-thread exit status.  Signals use a compact
  custom frame and do not implement `SA_SIGINFO`, `SA_RESTART` or alternate
  stacks.  Orphaned children are reaped by a kernel task, not reparented to a
  user-space init.  `clone` remains the shared-mm thread primitive.
- The user ABI is deliberately small (`write`, `exit`, `yield`, `getpid`,
  `mmap`, `munmap`, `mprotect`, `clone`, `sleep`, `fork`, `wait`,
  `waitpid`, the read-only initramfs `openat`/`read`/`close`/`lseek` set,
  writable tmpfs and `/persist` files, `brk`, PROT_NONE reservations, file-backed `mmap`
  and the Linux numbers listed above).  Signals, process groups and terminal
  job control are present, with a compact non-Linux signal frame.  There is
  no demand paging; fork and vfork share allocator-backed pages
  copy-on-write, while the image, stack, heap, `/tmp`, `/persist` and
  anonymous mappings are fully resident.  `/persist` holds 16 entries of
  at most 64 KiB in a fixed 1 MiB pool and is not a general-purpose disk
  filesystem, but it survives reboots.  `/tmp` is the same size and is
  volatile.  These pools are enough for the Clang smoke-test object and
  executable but not for general linking.
  Empty page-table subtrees are reclaimed immediately when local, or on the
  last remote switch-out.  A fixed 256-entry VMA table bounds the number of
  distinct regions per process; a full table returns ENOMEM and `mmap`
  rolls back its pages.
- The interactive shell is BusyBox from the external initramfs; the embedded
  `make verify` archive does not include it.  Linux `CLONE_THREAD` shares
  the address space and runs musl pthreads; BusyBox `vfork`
  (`CLONE_VM|CLONE_VFORK` without `CLONE_THREAD`) still uses a private
  address-space copy.  A multithreaded process can fork again by copying the
  shared address space, which is enough for `posix_spawn` in GTK.
  `/dev`, `/proc`, tmpfs and `/persist` directories are implemented; mounts
  are fixed at boot, hard links are limited to the in-memory stores, and
  there is one global console/termios state.  Shell pipelines use 128 fixed
  4 KiB pipes, and the AF_UNIX pool holds 256 endpoints.
  Signal support covers the common POSIX set, `SA_SIGINFO` and `SA_RESTART`;
  alternate stacks, SIGTTOU/TOSTOP and Linux-compatible `ucontext` frames
  are not implemented.  Applets that need directory renames or a writable
  `/proc` still have limits.
- `/sbin/init` runs `sysinit`/`once`/`shell` actions from `/etc/init.conf`,
  but it is not a special PID 1 and does not reparent or reap orphans (the
  kernel reaper still owns them).  `/etc` is read-only initramfs content;
  only `/persist` survives a reboot.
- The 0.16.0 display is a 1024x768 software framebuffer with QEMU ramfb,
  a working Xorg fbdev/evdev stack, session D-Bus, GLib and a visible GTK3
  window; there is no DRM/KMS, GPU acceleration, display hotplug, input
  hotplug or compositor.  Xorg, XKB data, fonts, GTK and D-Bus live in
  optional external initramfs images built by `scripts/xorg-initramfs.py`,
  `scripts/gtk-initramfs.py` and `scripts/xfce-initramfs.py`.  gdk-pixbuf's
  glycin loaders decode PNG and SVG icons through a private D-Bus handshake;
  `make gtk-smoke` loads a window icon and runs `gdk-pixbuf-pixdata` over both
  formats.  `make xfce-smoke` boots a session-managed XFCE 4.20 desktop with
  a 31-pixel panel and xfdesktop, with a minimal system bus, UPower, core
  GVfs daemons and a reduced Tumbler thumbnailer; `make xfce-interactive`
  types into an xfce4-terminal, clicks the desktop and Thunar through QMP,
  and verifies that the xfwm4 watchdog replaces a crashed window manager;
  the same watchdog restarts xfce4-panel if it exits.
  `/tmp`
  provides 16 MiB (64 x 256 KiB slots), `/dev/shm` 8 MiB (32 x 256 KiB
  slots), `/run` 1 MiB, and
  `/persist` keeps the compatible 1 MiB on-disk layout.  Epoll is level-triggered only;
  `EPOLLET`/`EPOLLONESHOT` and PI-futex requeue
  (`FUTEX_WAIT_REQUEUE_PI`/`CMP_REQUEUE_PI`) are not implemented.  The shared
  PTY line discipline covers echo, `ISIG` signal characters, `OPOST|ONLCR`
  and `TIOCPKT` packets, but not canonical editing or flow control.
  See [`docs/desktop.md`](docs/desktop.md) and [`docs/ipc.md`](docs/ipc.md).
- The timer queue supports blocking sleep, but not cancellation, per-process
  alarms, timeouts on locks, or a dynamic tick.  The 10 ms tick is fixed.
- The user window is the fixed 1 GiB root entry 4 (4 GiB .. 5 GiB); the
  kernel remains identity-mapped in the low half.  The layout is image +
  stack near the bottom, a runtime mmap window at 64 MiB .. 768 MiB, and a
  256 MiB `brk` heap at 768 MiB .. 1 GiB.  ELF `PT_LOAD` segments and the
  entry point must therefore lie inside that window.  Default statically
  linked binaries put `.text` near 0x10000, so the static musl hello is
  relinked with `--image-base=0x100000000`; dynamic Clang is loaded as a PIE
  inside the window.  A higher-half kernel or a larger user VA layout is
  future work.
- ASIDs are recycled through an 8 KiB bitmap allocator: at most 65535
  address spaces can coexist, but completed processes return their ASID.
  Reuse is safe because switch-out flushes the ASID before clearing the
  active bit.  User page-table frames are freed on exit, and empty L0/L1
  subtrees are reclaimed at runtime when no remote hart is active; kernel
  page-table frames are not.
- Work stealing is idle-pull only: a hart with an empty runqueue may take one
  runnable task from another hart, and only tasks explicitly marked
  stealable with `spawn_on_stealable`.  User address spaces are not migrated
  yet; IRQ top halves, executors, console/input threads and other kernel
  threads remain pinned.  There is no active/push balancing, affinity mask
  or NUMA policy.
- Task stacks and user pages are freed on task exit.  Kernel objects use a
  segment-backed size-class slab; empty chunks and segments return their
  frames to the buddy allocator, while destroyed address spaces and dead
  Task structs are recycled.  Chunks larger than one segment use a 1 GiB
  bump-allocated VMALLOC window; freeing returns the physical frames, but
  virtual ranges are reclaimed after a deferred TLB flush, and empty VMALLOC
  page tables are pruned.  `try_alloc` and the `GlobalAlloc` adapter report
  exhaustion by returning null, so `Vec::try_reserve` can fail cleanly;
  infallible `Box`/`Vec` growth still panics through `alloc_error_handler`.
  User page allocation retries after trimming cached chunks and returns
  `ENOMEM` when the retry fails.  The OOM policy kills only in idle context
  after reclaim; there is no hard per-process RSS limit or cgroup-style
  accounting.  A zombie process remains in the fixed process table until
  its parent waits or the orphan reaper reclaims it; its task structs are
  already gone.  Repeated spawn/exit reuses both task and process slots.
- TLB shootdown uses eight fixed request slots, batches of at most 64 pages,
  and waits for every ack; a lost or delayed IPI is retried after a bounded
  spin budget, but there is no per-hart timeout or dynamic queue.  Per-mm
  active masks, ASID recycling and the switch-out flush are implemented, but
  lazy TLB is not.
- PI chains use a bounded 8-hop walk; nested-lock priority restoration and
  an unbounded Solaris-style chain are future work.
- UART console RX, virtio input and virtio-blk are interrupt-driven; UART
  TX still polls.  The `/persist` image is still read with a boot-time poll
  because that load finishes before the scheduler starts.  Next: make UART
  TX non-polled and add per-hart interrupt affinity.
- Verification is bounded/evidence-based: Kani harnesses have explicit
  bounds, fork-copy equivalence and IPI fault injection run only when tests
  enable them, and syscall fuzzing is seed-based rather than
  coverage-guided.  A fuzz failure is replayed from its seed and iteration
  count, not from a captured coverage corpus.  The refcount and shootdown
  Loom models compile the kernel source directly; the timer and turnstile
  models remain protocol mirrors because their code is coupled to the
  intrusive heap, runqueues and scheduler.  Runtime traces validate
  shootdown/timer event ordering, but they are not TLC trace validation.
  The TLA+ models are protocol-level abstractions, and there is no
  mechanized refinement proof between any model and the Rust code.

## License

Canq is licensed under the GNU General Public License, version 2 only
(`GPL-2.0-only`). The full license text is in [LICENSE](LICENSE).
