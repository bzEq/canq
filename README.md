# Canq

A minimal, runnable SMP RISC-V kernel (RV64 and RV32) with a small RTOS
layer on top:

- **Linux-style context switching**: `__schedule` / `context_switch` /
  `switch_to` / `finish_task_switch`, per-CPU runqueues, only callee-saved
  registers are saved, and the kernel stack is switched;
- **Solaris-style turnstile synchronization**: a priority-ordered wait queue
  with direct ownership handoff and priority inheritance, so a waiter observes
  `owner == self` when `schedule()` returns, plus a static priority-ceiling
  mutex for the pre-contention window;
- **RTOS services**: counting semaphores, a bounded message queue with
  blocking send/recv, generation-tagged intrusive-heap timers with a
  bottom-half callback task and `task_sleep`, and `task_spawn` /
  `task_join` (see "RTOS services" below);
- **Lock-free deferred work**: per-priority MPSC Treiber stacks with one
  consumer task per band, a static item pool and lazy cancellation;
- **RV32 support**: the same sources build for `riscv32imac` and run with
  the MMU off (see "RV32 notes" below);
- **`intrusive-collections` building blocks**: both runqueues and turnstile
  wait queues are `LinkedList<UnsafeRef<Task>>` with the list links embedded
  in each task; the timer queue is an `intrusive_heap` binary min-heap;
- **TLA+ model checking with TLC**: the scheduler, the turnstile protocol, and
  the subtle "woken while still running" race.

The current scope: kernel threads only (no user mode or syscalls),
CPU-pinned tasks, preemptive priority scheduling, four harts on QEMU `virt`,
polled 16550 UART, timer + SBI IPI wakeups, and the RTOS layer above.
See [ROADMAP.md](ROADMAP.md) for the current milestone plan.

## Quick start

```sh
./run.sh      # RV64: build and run the kernel self-test on QEMU (exit code 0 = pass)
./run32.sh    # RV32: the same self-test on qemu-system-riscv32 + RV32 OpenSBI
./check.sh    # kernel self-test + TLC + race witness + intrusive_heap Miri
make build32  # RV32-only build (cargo build --release --target riscv32imac-...)
make stress   # 10 x 10k workqueue stress campaign on RV32 QEMU
make coverage-host  # host-only line coverage for arch-independent modules
make miri-host      # run the host suites under Miri (nightly, slow)
make hil-flash      # build + scripted BOOTSEL flash to a Pico 2 W
make hil-smoke      # HIL smoke test: boot keywords + shell checks over UART0
```

Dependencies (already prepared under `tools/` in this workspace):

- Rust targets `riscv64gc-unknown-none-elf` and `riscv32imac-unknown-none-elf`
- `llvm-tools` rustup component for `make coverage-host`
- `miri` rustup component for `make miri-host` (nightly)
- `qemu-system-riscv64` / `qemu-system-riscv32` + matching OpenSBI firmware
  (locally unpacked in `tools/sysroot`)
- JDK 21 and `tla2tools.jar` (`tools/jdk`, `tools/tla2tools.jar`)

`scripts/setup-tools.sh` documents how these tools are fetched.

## Kernel self-test

```
canq: RISC-V64 multicore kernel
canq: Linux-style context switch + Solaris-style turnstiles
canq: priority inheritance enabled
canq: boot hart 0, 4 harts configured
canq: hart 1 start -> 0
...
[frame] self-test ok: free=28083 allocated=4685 reserved=4685
[paging] self-test ok: Sv39 enabled, W^X + map/unmap verified
...
[test] counter=3400 expected=3400 turnstile_blocks=2400
[test] frames: free=28004 allocated=4764 reserved=4685
[paging] TLB shootdown ok: 3 acks
[test] PI: eprio_before=24 (want 24), eprio_after=8 (want 8), H_seq=0, M_seq=1
[test] ceiling: eprio_held=24 (want 24), eprio_after=8 (want 8), med_progress_while_held=0 ok
[timer] stale_id=rejected self_rearm=3 ok
[rtos] sem=ok queue=ok sleep=ok timers=ok join=ok
[demo] canq RTOS demo: 5 heartbeats, 6 queued messages, 1 alarm
[demo] heartbeat 1/5
[demo] alarm fired: timer bottom-half callback posted the semaphore
[demo] heartbeat 2/5
[demo] heartbeat 3/5
[demo] heartbeat 4/5
[demo] heartbeat 5/5
[demo] complete: beats=5/5 msgs_ok=6/6 alarms=1
ALL TESTS PASSED
```

On RV32 the paging line reads `[paging] self-test ok: Sv32 tables verified
structurally (MMU off on RV32)` and the shootdown scenario is skipped.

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
- a priority-ceiling scenario on CPU 0: low-priority `ceil-low` locks a
  ceiling-24 mutex, spawns a medium-priority hog, and yields 32 times. The
  ceiling keeps the holder at 24, so the hog makes no progress while the lock
  is held; after unlock the holder is back at 8 and the hog completes. The
  test prints `[test] ceiling: ...`;
- expected `counter = 8*300 + 1000 = 3400`, with at least one block observed;
- RTOS service self-tests: a counting semaphore (initial-count accounting +
  blocking consumption by two producers), a bounded message queue (FIFO order
  plus blocking send and recv), `task_sleep` (timer-driven wake of the
  calling task), the timer pool (cancel before expiry, re-arm, slot reuse
  with stale-ID rejection, a chain of one-shots re-armed by a refiller task,
  and a callback that re-arms itself), and `task_join`;
- a demo application (`src/demo.rs`) written against the public RTOS API
  only — canq's "hello world": tasks spawned round-robin and reaped with
  `task_join`, `task_sleep`-paced heartbeats, a one-shot timer alarm whose
  bottom-half callback posts a semaphore, and a blocking producer/consumer
  pair over a bounded message queue. Its `[demo] complete` line is part of
  the final verdict.

Five consecutive release runs passed, including the PI assertions.

## Host coverage

`make coverage-host` instruments the host builds only and reports LLVM
source-based coverage for the architecture-independent modules:

- `intrusive_heap` (its own crate tests);
- `frame_alloc` and `paging_core`, included by `host-tests/src/lib.rs`.

At the time of writing the suites cover 98.6% of `intrusive_heap` lines and
86.7% of the `frame_alloc`/`paging_core` lines. Host `paging_core` tests use
the Sv39 path; the RV32 boot build covers Sv32 structurally. The report is
written under `target/host-coverage/coverage/`.

The bare-metal kernel is not instrumented: the target toolchain lacks the
`profiler_builtins` runtime, and the kernel has no profile dump path (for
example via QEMU semihosting). Kernel paths stay covered by the QEMU
self-test, TLC models and Kani harnesses. See `scripts/host_coverage.sh`.

## Host Miri

`make miri-host` runs the same host suites under Miri, which checks the
unsafe pointer and aliasing rules in `intrusive_heap` plus the pure
allocator and page-table code:

- `intrusive_heap`: 9 unit tests + 1 doctest;
- `host-tests`: 10 tests for `frame_alloc` and `paging_core`.

Miri needs a nightly toolchain and the `miri` component. `intrusive_heap`
takes about two minutes; `check.sh` runs that suite at the end, while
`make miri-host` runs both suites. The bare-metal kernel is not Miri-testable
because it needs RISC-V asm, `tp`, MMIO and hardware initialization.

## Physical memory

- `src/frame_alloc.rs` is a bitmap frame allocator: 4 KiB frames, 128 MiB of
  RAM (32768 frames, 512 words for the allocation bitmap and 512 for the
  reservation bitmap), round-robin single-frame allocation and contiguous
  allocation for stacks.
- `src/frames.rs` reserves OpenSBI (the first 2 MiB) and the kernel image
  (text/data/bss, boot stacks, the bump heap and the allocator's own
  bitmaps), then manages the rest. `init()` must run on the boot hart
  before any task is created.
- Task stacks (8 contiguous frames) now come from the frame allocator;
  `finish_task_switch()` frees a dead task's stack. Task structs come from
  `task_slab.rs`, which carves 16-object slabs out of the bump heap and
  reuses a joined task's slot. Other small kernel objects still use the
  bump allocator in `alloc.rs`; a task with no joiner keeps its slot until
  reboot.
- `frames::self_test()` runs at boot and checks double free, reserved-frame
  rejection, accounting and contiguous allocation/free.
- Verified two ways: `specs/FrameAlloc.tla` (TLC) and the Kani proofs in
  `verify/` (`make kani`).

## Sv39 paging (RV64)

- `src/paging_core.rs` implements the page-table structure, parameterised by
  XLEN via `cfg`: Sv39 for RV64 and the host (Kani) build, Sv32 constants for
  RV32. It provides PTE encode/decode, canonical-address checks, the
  multi-level walk, and `map` / `unmap` / `protect` / `translate` for 4 KiB
  leaves. The page-table memory is abstracted behind `PageTableMemory`, so
  the same source is used by the kernel and by Kani.
- On RV32 the MMU stays off (see "RV32 notes"); the Sv32 walk is covered by
  the boot structural self-test and the shared core by Kani.
- `src/paging.rs` builds the kernel address space: all of RAM is identity
  mapped, then `.text` is tightened to RX, `.rodata` to read-only, and
  everything else (data/bss, heap, stacks, free RAM) is RW NX. The SiFive
  test finisher and the UART are mapped as device pages. Huge pages are not
  used yet.
- `satp` is set to Sv39/ASID 0 on every hart after the shared root table is
  built; `sfence.vma` is issued on enable and after map/unmap/protect.
  Page-table frames come from the bitmap frame allocator.
- The boot self-test translates known text/data/device ranges, then maps,
  touches, protects and unmaps a scratch page, and rejects a W|X mapping.
- Runtime unmapping uses a TLB shootdown: update the PTE, `fence`, publish
  `{gen, va, online mask}` under a seqlock, IPI every online hart, and wait
  for all acks (the initiator also self-acks) before the frame is freed.
  The IPI path flushes the page and decrements the pending count. One
  request is outstanding at a time, and callers must be in task context
  with IRQs enabled.
- The runtime self-test maps a page, has CPUs 1..3 load it, unmaps it and
  waits for the three shootdown acks (`[paging] TLB shootdown ok: 3 acks`).
- Verified by 5 Kani harnesses (PTE round-trip, map/translate/unmap,
  cross-2 MiB walk, W^X rejection, protect preserving the PA), the abstract
  `specs/PageTable.tla` model (no alias, W^X, valid flags), and the
  `specs/TlbShootdown.tla` protocol model (`FreedNotCached` safety and
  `PendingDrains` liveness).
- Not yet: per-task/user address spaces, huge pages, ASIDs, per-address-space
  active masks, concurrent shootdown requests, and freeing page-table frames.

## Context switching (Linux style)

| Linux | Canq |
|---|---|
| `__schedule()` | `sched::schedule()` |
| `context_switch()` | the `__switch_to()` call inside `schedule()` |
| `switch_to(prev, next, last)` | `asm/switch.S::__switch_to` |
| `finish_task_switch(prev)` | `sched::finish_task_switch(last)` |
| `TIF_NEED_RESCHED` | `Cpu::need_resched` |
| per-CPU `rq` | `Cpu::rq: IrqSpinLock<RunQueue>` |
| `ret_from_fork` | `asm/switch.S::first_switch` |

`__switch_to` pushes only `ra + s0..s11` (112 bytes), stores `sp` into
`Task.sp` (offset 0), and restores the target task's frame. The resumed task
"returns" from its own call site with `a0` holding the task that switched it
in. This is exactly Linux's `switch_to` return-value trick and avoids extra
bookkeeping. User registers are not saved here (v0 has no user mode; a trap
frame will cover them later).

Scheduler flow:

1. disable IRQs and take the current CPU's runqueue lock;
2. if `prev` is still runnable, enqueue it (idempotent via `on_rq`);
   `TASK_BLOCKED` and `TASK_DEAD` tasks are not enqueued;
3. pop `next` from the head, or use the idle task if the queue is empty;
4. set `current`, clear `need_resched`, and release the lock;
5. `__switch_to(prev, next)`;
6. after resuming, run `finish_task_switch(last)` (currently it only marks
   DEAD tasks as reaped).

The timer interrupt sets `need_resched`, and `schedule()` runs before
returning from the trap, mirroring Linux's preempt-at-IRQ-exit path.

## Turnstiles (Solaris style)

Each `Mutex<T>` embeds a `Turnstile`:

- `owner`: the current holder (an atomic pointer, readable lock-free by the
  PI chain walk);
- `waiters`: the wait queue (an intrusive linked list, priority-ordered on
  wake; FIFO within equal priority);
- `blocked_total`: a block counter used by the tests.

`lock()` contention path:

```
irq_save
turnstile.lock_raw()
if owner == null       -> owner = self; return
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
w = highest_priority_waiter()          // FIFO among equals
if w: waiting_on[w] = null
      owner = w; woken[w] = true; enqueue w on its CPU runqueue
else: owner = null
self.eprio = self.base_prio            // drop inherited priority
if w: w.eprio = max(w.base_prio, max remaining waiter eprio)
drop turnstile lock
if w is on another CPU: SBI IPI
irq_restore
```

Key points:

- **Priority inheritance**: a waiter donates its effective priority to the
  owner. If the owner is itself blocked, `propagate_priority()` follows
  `Task::waiting_on` up the turnstile chain (bounded to 8 hops with cycle
  detection) and kicks the affected CPUs. The owner is restored to its base
  priority when it releases the mutex, and the new owner inherits the
  remaining waiters' maximum.
- **No lost wakeups**: a waiter marks itself `BLOCKED` and enqueues while
  holding the turnstile lock, and an unlocker can only remove it afterwards.
  If the waiter has already been woken and queued by the time it calls
  `schedule()`, `on_rq` makes the enqueue idempotent and the scheduler may
  simply pick it and continue.
- **Direct handoff**: after waking, the waiter re-checks `owner == self` and
  returns from `lock()` without contending again. This avoids a thundering
  herd and preserves FIFO within a priority level.
- **Priority ceiling**: `CeilingMutex<T>` wraps `Mutex<T>` with a static
  ceiling. `lock()` asserts that the caller's base priority is at or below
  the ceiling, then raises the owner's effective priority to the ceiling
  immediately. This covers the window before a high-priority waiter has
  blocked: a medium-priority task cannot preempt the holder. Unlocking uses
  the same turnstile path and restores the base priority.
- **Deliberate differences from Solaris** (see `src/sync.rs`): the turnstile
  is embedded in the mutex instead of living in a global hash table; wake-one
  plus ownership handoff instead of wake-all; priority restoration for nested
  locks (a task holding several mutexes) is not tracked yet; the chain walk is
  bounded rather than unbounded.

## RTOS services

A minimal RTOS layer on top of the scheduler, all in task-visible APIs:

- **Counting semaphores** (`src/sem.rs`): `wait()` blocks the calling task on
  a turnstile-style intrusive wait list (the same `take_highest_waiter` +
  `wake_after_handoff` protocol as `Mutex`); `post()` adds a token and wakes
  the highest-priority waiter. Tokens are fungible: a woken task that finds
  its token consumed simply re-blocks, so no wakeup is lost. **No priority
  inheritance** (a waiter owns nothing, so there is no owner to donate to;
  waiters leave `Task::waiting_on` null and stay invisible to the PI walk).
  Both operations are safe from task *and* interrupt context.
- **Bounded message queue** (`src/queue.rs`): `MsgQueue<N>` of `usize`
  messages — the classic Dijkstra bounded buffer: an `empty` semaphore (free
  slots) and a `filled` semaphore (queued messages) guard a
  mutex-protected ring. The mutex is never held across a blocking wait, so
  `send`/`recv` block exactly when full/empty with no deadlock path.
- **Timers** (`src/timers.rs`): built on the `intrusive_heap` crate (an
  intrusive binary min-heap, O(log n) insert/erase, no allocation). A fixed
  pool of 16 `TimerSlot`s, a 32-entry due queue and their state are protected
  by IRQ-safe locks. `timer_start()` returns a generation-tagged `TimerId`,
  so a stale handle cannot cancel or rearm a reused slot. The tick handler
  moves expired deferred timers to the due queue; a CPU0 bottom-half task at
  `PRIO_TIMER` (20, between MED workers and HIGH I/O) runs their callbacks in
  task context with no timer lock held, so callbacks may call the timer API.
  They must not block: one blocking callback stalls every later deferred
  timer. `task_sleep(ticks)` uses an inline timer whose wake callback runs
  directly in the tick IRQ, keeping sleep wakeup latency independent of the
  bottom half; granularity is one tick (10 ms). Cancel/rearm apply
  immediately to ARMED and PENDING timers; on RUNNING timers they take effect
  when the callback returns, and cancel wins over a concurrent rearm.
- **Task lifecycle**: `task_spawn()` picks the next CPU round-robin
  (`spawn_on()` remains for affinity-sensitive tasks); `task_join()` blocks
  on a per-task join semaphore (`Task::joined`) that `task_exit()` posts —
  **one joiner per task**.

The self-test (`[rtos] sem=ok queue=ok sleep=ok timers=ok join=ok`) covers
each service on both RV64 and RV32.

## RV32 notes

The same sources build for `riscv32imac-unknown-none-elf` and run under
`qemu-system-riscv32` with RV32 OpenSBI (`./run32.sh`):

- **MMU off.** RTOS workloads do not need paging, and the bare-metal targets
  this kernel is headed for (e.g. ESP32-P4 class) run without one either.
  `paging::enable()` is a no-op on RV32; the Sv32 table logic is instead
  verified structurally at boot (`paging::self_test()` builds tables over
  scratch frames and exercises map/translate/protect/unmap plus the address
  and flag checks through software walks). `paging_core.rs` is parameterised
  by XLEN via `cfg` (Sv39 for RV64/host, Sv32 constants for RV32), so the
  Kani-proven core source is unchanged for the host.
- **Time without 64-bit atomics or CLINT access.** S-mode cannot read the
  CLINT mtime MMIO on QEMU virt (OpenSBI keeps the CLINT M-mode only), and
  the RV32 `time` CSR exposes only the low 32 bits. Each hart therefore
  keeps a 64-bit shadow clock (`Cpu::now_lo`/`now_hi`, two 32-bit atomics
  because RV32 has no native 64-bit atomics): the tick handler refreshes it
  and detects the 2^32 wrap by comparing low halves — ticks are 10 ms apart
  while the wrap is ~429 s apart, so detection is exact. Readers use a
  lo-hi-lo retry; the writer stores the low word first.
- **Per-XLEN assembly and widths.** `asm/boot32.S`, `asm/switch32.S` and
  `asm/trap32.S` mirror the RV64 files (selected by `cfg` in `asm.rs`); the
  context frame is 56 bytes (14 × 4) instead of 112; tick counters and
  seqlocks are 32-bit; SBI `set_timer` passes the 64-bit deadline as a0/a1
  halves per the SBI calling convention.

## RP2350 bring-up (Raspberry Pi Pico 2 W)

The same sources also build for real hardware: a Raspberry Pi Pico 2 W
(RP2350) running bare metal in machine mode - no OpenSBI, no device tree,
no QEMU. Both Hazard3 RV32IMAC cores run as a 2-CPU SMP system: the
bootrom launches core 0, core 0 releases core 1 through the bootrom's FIFO
handshake, and the cores interrupt each other over the SIO doorbell.

```sh
./build-rp2350.sh   # build + wrap into target/rp2350/canq-rp2350.uf2
```

Flashing: hold BOOTSEL while plugging in (or re-plugging) the USB cable,
then copy the UF2 onto the `RP2350` drive that appears; the board resets
itself once the copy finishes. Note that canq does not implement USB, so
after a successful flash the board will *not* show up as a USB device -
observation is via UART0 and the blink LED below.

Everything RP2350-specific is gated behind `--cfg rp2350` (set via
RUSTFLAGS by `build-rp2350.sh`; the linker script is selected with
`CANQ_BOARD=rp2350`), so the QEMU paths are unchanged:

- **`linker_rp2350.ld`** - code and rodata execute in place from QSPI
  flash (XIP at `0x1000_0000`); `.data` lives in flash and is copied to
  SRAM at boot; `.bss`, a 64 KiB core-0 boot stack, a 16 KiB core-1 stack
  and a 64 KiB bump heap sit in the 512 KiB SRAM at `0x2000_0000` (the top
  8 KiB is ROM scratch and stays unused).
- **`src/asm/boot_rp2350.S`** - emits the 32-byte picobin *image
  definition block* that must start flash so the RP2350 bootrom boots the
  Hazard3 core (marker `0xffffded3`, IMAGE_TYPE = EXE/RISCV/RP2350,
  ENTRY_POINT = `_start` + initial SP); then copies `.data`, zeroes
  `.bss`, parks `mtvec` on a halt loop and tails into `rust_main`. It also
  defines `core1_entry`, where the bootrom lands on core 1 once core 0 has
  launched it: it reloads `sp` from the core-1 stack top and tails into
  `rust_secondary` as hart 1.
- **`src/asm/trap_rp2350.S`** - machine-mode trap vector: saves every
  register plus `mepc`/`mstatus`/`mcause`/`mtval` and Hazard3's
  `meicontext` into a 160-byte frame, calls `trap_handler`, restores and
  `mret`s (the RV32 `trap32.S` mirror with machine CSRs). Restoring
  `meicontext` is required: the `MEINEXT` claim rewrites it, and without
  the saved copy `mret` no longer restores the external-interrupt
  preemption stack, so after the first UART IRQ all later ones are masked.
- **`src/board.rs`** - clock tree (12 MHz crystal -> CLK_REF -> CLK_SYS
  -> CLK_PERI, no PLL), UART0 reset release, pin muxing (GP0/GP1 ->
  UART0, GP22 -> SIO GPIO), the platform timer (`mtime`/`mtimecmp` at
  `0xd000_01b0`/`0xd000_01b8`; `mtime` is shared, `mtimecmp` is
  core-local), the SIO inter-core doorbell used for IPIs
  (`ipi_init`/`ipi_send`/`ipi_claim`/`ipi_take`) and `launch_core1`, which
  drives the bootrom's `{0, 0, 1, mtvec, sp, entry}` mailbox-FIFO handshake
  to release core 1.
- **`src/console.rs`** - PL011-style UART0 at `0x4007_0000`, 115200 8N1
  from the 12 MHz peripheral clock, instead of the QEMU 16550.
- **`src/cpu.rs`** - two harts (`MAX_CPUS = 2`); the IRQ primitives target
  `mstatus.MIE` (machine mode) instead of `sstatus.SIE`.
- **`scripts/mkuf2_rp2350.py`** - ELF -> UF2 wrapper mirroring the official
  MicroPython RP2350 files (RP2XXX_ABSOLUTE filler block, then the
  RP2350_RISCV family image from `0x10000000`).

Observing milestone 1: UART0 on GP0 (TX) prints a heartbeat line at
115200 8N1, and GP22 (physical pin 29) toggles for an external LED with a
series resistor to GND. Note that the Pico 2 W's *onboard* LED is not
wired to any RP2350 pin - it hangs off the CYW43439 wireless chip - so
blinking GP25 does nothing on this board.

The full kernel now boots on hardware on *both* cores: the machine-mode
trap vector, platform-timer tick, preemptive per-CPU scheduling, turnstile
mutexes with priority inheritance, inter-processor interrupts and the RTOS
self-tests plus demo - the on-board run ends with `ALL TESTS PASSED` on
UART0, with worker/spinner output from both `[cpu0]` and `[cpu1]`.

Two hardware mechanisms stand in for the SBI services the QEMU build uses:

- **Core 1 launch.** After reset the bootrom parks core 1 in a
  `wait_for_vector` sleep loop (Hazard3 `h3.block`). `board::launch_core1`
  pushes the launch sequence `{0, 0, 1, mtvec, sp, entry}` over the Secure
  SIO mailbox FIFO; core 1's sleep is roused only by an `h3.unblock` signal
  (`slt x0, x0, x1`) from core 0 - a FIFO write alone leaves it asleep - so
  every push is followed by one. Core 1 echoes each word, then the bootrom
  loads its `mtvec`/`sp` from the sequence and jumps to `core1_entry`, which
  joins the kernel as hart 1. A RISC-V image also makes the bootrom sample
  *both* sockets into RISC-V mode (datasheet 3.9.1), so core 1 is always a
  Hazard3 here.
- **Inter-processor interrupt.** With no SBI, `sbi::send_ipi` rings the SIO
  inter-core doorbell instead: `DOORBELL_OUT_SET` raises the target core's
  `SIO_IRQ_BELL` (Hazard3 xh3irq external source 26), which arrives as a
  machine external interrupt (`mcause` 11). The trap handler claims it via
  `MEINEXT` and turns any pending bell into a `need_resched` request.

The platform-timer compare drives the *standard* RISC-V machine timer
interrupt (`mip.MTIP` / `mcause` 7, enabled through `mie.MTIE`), not the
xh3irq external array; `mtime` is shared between the cores while each core
arms its own core-local `mtimecmp`. (An earlier attempt routed the *timer*
via xh3irq source 29 and saw only a single spurious edge, never the
periodic tick - but source 26 is the doorbell, a genuine level-sensitive
peripheral IRQ, and works through xh3irq as expected.)

### Hardware-in-the-loop (HIL) scripts

Two scripts cover the P4 flash-and-verify loop without picotool:

- **`scripts/hil_flash.py`** - waits for the RP2350 BOOTSEL mass-storage
  drive to appear under `/media/*/RP2350`, copies the UF2, syncs and waits
  for the drive to disappear (the board resets itself after flashing). Run
  it after putting the board in BOOTSEL mode: `make hil-flash` builds and
  flashes in one step.
- **`scripts/hil_smoke.py`** - captures UART0 at 115200 8N1 via `stty` +
  raw fd (no pyserial), asserts the boot keywords (`ALL TESTS PASSED`,
  `canq shell ready`, `cyw43 async joined '<ssid>'`, `net DHCP up ip=...`,
  `net ready; TCP echo on port ...`), then sends shell commands (`mem`,
  `uart`, `tasks`, `net`, `wifi`) and checks their replies. The full
  capture is written to `/build/non-tmp/opencode/hil_smoke_capture.log` as
  evidence. Leading garbage bytes from CH340/reset noise are tolerated;
  assertions anchor on keywords. Press the board reset when prompted.

Both scripts exit 0 on success and print `FAIL` lines for any missing
keyword, so they can be wired into CI once a hardware runner is available.

**Hardware verification (2026-12-07)**: Flash + shell commands verified on
Pico 2 W. All subsystems operational: Wi-Fi join, DHCP, UART, task scheduler,
slab/frame allocators. See ROADMAP.md for exact serial output evidence.

## Embassy driver compatibility

`src/embassy_compat.rs` supplies the executor-independent pieces that
upstream `embassy-*` drivers expect, while canq keeps its own priority
executor:

- a `critical-section` implementation that saves and restores the local
  IRQ mask;
- an `embassy-time` driver with a 1 MHz tick, serviced from the normal
  kernel timer interrupt;
- `portable-atomic` fallbacks for the 64-bit atomics RV32 lacks;
- `embassy-sync` signals/channels and `embassy-futures` combinators, linked
  and covered by the boot self-test.

The compatibility test prints `[embassy] timer=...ms signal=... select=ok`
before `ALL TESTS PASSED`. The time driver has 10 ms scheduling resolution
(it uses the kernel tick, not a separate compare register) and a fixed
64-waker table. `critical-section` excludes interrupts on the current hart;
data shared between both RP2350 cores still needs an inter-processor lock
such as `sync::IrqSpinLock`.

The RP2350 build uses this layer for the CYW43439: `src/cyw43/async_driver.rs`
wraps the existing PIO gSPI engine in `cyw43::SpiBusCyw43`, then runs the
upstream `cyw43` 0.7 firmware download, CLM load, WPA2 join and `gpioout` LED
control on the HIGH priority executor. Wi-Fi starts after the deterministic
boot tests. The runner waits on the GP24 level-high host-wake interrupt, with
a one-tick timeout as a safety net, instead of polling every tick. The LED is
currently a 500 ms blink; restoring the software-PWM breathing effect is a
separate task.

`src/net.rs` feeds the CYW43 packet device into `embassy-net` 0.9 with
DHCPv4, automatic ICMP echo replies and a TCP echo service on port 1234.
All network tasks run on the HIGH executor because the CYW43 channel uses a
single-threaded `NoopRawMutex`. On hardware DHCP obtains a lease, ping
replies work, and the echo service round-trips data. The current build does
roughly 48-54 KiB/s for 4-64 KiB echo transfers; the 3 MHz gSPI bus and the
per-echo round trips are the remaining limits. A 6 MHz PIO clock was tested
but corrupts the chip's boot probe, so it stays at the reference 3 MHz.

```sh
ping <pico-ip>
printf 'hello\n' | nc <pico-ip> 1234
```

`src/workqueue.rs` provides three lock-free MPSC queues (HIGH/MED/LOW) for
interrupt bottom halves. Producers reserve a static slot and push it onto a
per-priority Treiber stack with a CAS; one consumer task per priority pops
the stack and runs the callback. Callbacks must not block, because they run
on that band's single consumer. Cancellation is lazy: a cancelled item is
marked and skipped when popped. There are no backlinks, tombstones or heap
allocations, and a slot is not reused until its state returns to free. The
generation and state share one tagged word, so cancelling a stale `WorkId`
cannot hit a reused slot. The `work` shell command reports
posted/completed/cancelled/rejected counts.

`python3 scripts/workqueue_stress.py --runs 10 --iters 10000` boots QEMU with
`canq.stress=<seed> canq.stress_iters=<n>`, runs four producers across both
cores and checks `WORKQUEUE STRESS PASSED`. A failure is replayed once and
written with a replay script under `stress-out/`. `make stress` is the
RV32 shortcut; `--script run.sh` runs the campaign on RV64. The stress
mode replaces the normal boot self-test. A normal boot also runs a
64-iteration cross-hart stress, then resets the diagnostic queue counters so
`work` shows only the deterministic smoke test. On RP2350 that boot stress
and the reset were verified over the CH340 console; network and shell
behavior did not regress.

The UART0 console is a line-oriented shell at 115200 8N1:

```text
canq> help
commands:
  help | ?   this list
  net        DHCP address, gateway and DNS
  wifi       SSID, join state and CYW43 event IRQs
  tasks      per-CPU current task and runqueue depth
  mem        bump heap, task slab and frame allocator
  work       deferred work queue counters
  uart       UART IRQ, RX/TX byte and drop counts
  uptime     kernel ticks since boot
```

On RP2350 both directions are interrupt-driven: RX exposes an async `read()`;
TX uses a 2 KiB ring. When TX is idle, `putc` primes the FIFO with three
bytes (above the 1/8 trigger) before enabling `TXIM`; the TX IRQ then drains
the ring. This avoids a missed level interrupt when `TXIM` is enabled while
the FIFO is at or below the trigger. TX drops are counted instead of blocking
the producer, and the panic path falls back to direct polled writes. The
console lock still serializes formatted lines, so logs and command output do
not interleave mid-line. The QEMU 16550 path remains polled.

## TLA+ model checking

`specs/Canq.tla` models the protocol above. `specs/Canq.cfg` checks safety:

```sh
make tlc     # scheduler/turnstile safety+liveness, frame allocator
make race    # prove the critical race is reachable (expects a violation)
make kani    # bounded proofs for the frame allocator and Sv39 (requires Kani)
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
`specs/TlbShootdown.tla` checks the shootdown protocol: `FreedNotCached`
(no CPU holds a translation for a freed page), `MappedNotFreed` and the
`PendingDrains` liveness property under fairness (6594 total states).

`make kani` runs the bounded proofs in `verify/` against the exact kernel
source: 5 frame-allocator harnesses (reserved frames never allocated,
unique/aligned allocation, reserved/double-free rejection, invariants under
arbitrary alloc/free sequences, contiguous allocation) and 5 Sv39 harnesses
(PTE round-trip, map/translate/unmap, cross-2 MiB walk, W^X rejection,
protect preserving the PA) — all 10 pass with 0 failures. The host build has
`usize = 64`, so Kani exercises the Sv39 side of the XLEN-parameterised
`paging_core`; the RV32/Sv32 side is covered by the boot structural
self-test.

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
kernel's bounded multi-hop chain walk is not modelled yet), CPU-affine tasks,
a `MaxTickets` bound to keep the state space finite, set-based run/wait
queues (FIFO within equal priority is encoded by ticket tie-breaks), and no
weak-memory or assembly-level modelling (the latter is covered by the QEMU
tests).

## Layout

```
src/
  asm/boot.S      boot, BSS clearing, HSM secondary entry (RV64)
  asm/boot32.S    RV32 boot (BSS clearing, HSM secondary entry)
  asm/boot_rp2350.S  RP2350 boot: picobin image def, .data copy, .bss clear, core1_entry
  asm/trap.S      full trap frame save/restore (RV64)
  asm/trap32.S    RV32 trap frame
  asm/switch.S    __switch_to and first_switch (RV64)
  asm/switch32.S  RV32 __switch_to and first_switch
  cpu.rs          per-hart state (tp register), IRQ primitives, RV32 time shadow
  board.rs        RP2350 board: clocks, UART0 pins, timer, doorbell IPI, core1 launch
  sched.rs        Task, runqueue, schedule, switch, exit, spawn/join
  sync.rs         IrqSpinLock, Turnstile, Mutex, CeilingMutex
  sem.rs          counting semaphore (turnstile wait list, no PI)
  queue.rs        bounded message queue (blocking send/recv)
  timers.rs       intrusive-heap timer pool, deferred callbacks, task_sleep
  trap.rs         timer / SSIP (IPI) / exceptions, timer dispatch
  sbi.rs          TIME / IPI / HSM
  alloc.rs        bump allocator (small kernel objects)
  task_slab.rs    task-struct slab and free list
  frame_alloc.rs  bitmap physical frame allocator (arch independent)
  frames.rs       RAM layout, reservations, task stacks
  paging_core.rs  Sv39/Sv32 PTE/walk/map/unmap/protect (arch independent core)
  paging.rs       kernel address space, W^X, satp, TLB flush (RV64)
  console.rs      16550 UART (QEMU) / PL011 UART0 (RP2350)
  uart_rx.rs      UART0 RX/TX IRQ, async read API and line shell
  workqueue.rs    lock-free per-priority deferred work queues
  stress.rs       QEMU bootargs parser and stress-mode boot task
  cyw43/mod.rs    RP2350 CYW43439 gSPI PIO/pin hardware layer
  cyw43/async_driver.rs  async cyw43 firmware/join/LED tasks
  net.rs          embassy-net DHCP/ICMP/TCP stack and echo service
  demo.rs         application demo on the RTOS API (canq's "hello world")
  embassy_compat.rs  critical-section + embassy-time driver + compat self-test
  main.rs         boot flow and self-tests
intrusive_heap/   intrusive binary min-heap crate (timer queue building block)
host-tests/       host-only test crate for frame_alloc and paging_core
verify/           Kani proofs for src/frame_alloc.rs and paging_core.rs
build-rp2350.sh   RP2350 (Pico 2 W) build + ELF->UF2 wrap
run.sh            RV64 build + QEMU self-test
run32.sh          RV32 build + QEMU self-test
scripts/mkuf2_rp2350.py  ELF -> UF2 for drag-and-drop flashing (RP2350)
scripts/host_coverage.sh  host LLVM coverage for arch-independent modules
scripts/workqueue_stress.py  seeded QEMU workqueue stress campaign
scripts/hil_flash.py     scripted BOOTSEL flash (waits for RP2350 drive)
scripts/hil_smoke.py     HIL smoke test: boot keywords + shell checks over UART0
specs/
  FrameAlloc.tla  TLA+ model of the physical frame allocator
  PageTable.tla   TLA+ model of the abstract Sv39 mapping
  TlbShootdown.tla TLA+ model of the shootdown protocol
  Canq.tla        TLA+ model of the scheduler + turnstile
  Canq.cfg        safety checks
  CanqLive.cfg    liveness checks
  CanqRace.cfg    race reachability witness (expected to fail)
```

## Limitations and next steps

- Kernel threads only; next: user mode, user context in the trap frame,
  system calls.
- Tasks are pinned to CPUs with no migration; load balancing is not planned.
- Task stacks are freed on task exit, and joined task structs are recycled
  through the slab in `task_slab.rs`. A task with no joiner keeps its struct
  until reboot, and other kernel objects still use the bump allocator.
- Sv39 is kernel-only with a single identity-mapped address space: no
  per-task page tables, user-mode mappings, huge pages or ASIDs yet.
  TLB shootdown covers this single address space with one outstanding
  request; per-address-space masks and concurrent requests are future
  work, and page-table frames are never freed.
- PI chains use a bounded 8-hop walk; nested-lock priority restoration and
  an unbounded Solaris-style chain are future work. Ceiling mutexes require
  every locker's base priority to be at or below the ceiling (a violation
  panics), and their unlock still restores the base priority only.
- RTOS layer: semaphores have no priority inheritance; `task_join` supports
  a single joiner per task and frees the task struct, so the pointer is
  invalid after it returns; deferred timer callbacks share one bottom-half
  task and must not block; `task_sleep` wakeups stay inline in the tick IRQ
  with one-tick granularity; the timer pool is a fixed 16 slots. Next:
  message queues with sizes other than `usize`; binary-semaphore PI remains
  deferred because a semaphore has no unique owner.
- Timer callbacks share one CPU0 bottom-half task (priority 20); a blocking
  callback delays every later deferred timer. `task_sleep` wakeups are inline
  and unaffected. The 32-entry due queue applies backpressure by leaving
  expired timers in the heap, so none are dropped.
- Deferred work queues use a fixed 32-item pool and support lazy
  cancellation only. The seeded multi-hart campaign is in
  `scripts/workqueue_stress.py`; arbitrary removal is still future work.
- On RV32 the tagged work-item state leaves 29 generation bits; a slot must
  be reused about 536 million times before a stale `WorkId` could alias. A
  longer-running system should widen the counter.
- RV32 runs with the MMU off (no paging); enabling an identity-mapped Sv32
  kernel is possible but out of scope. The RV32 time shadow trails mtime by
  at most one tick of refresh latency.
- RP2350 UART0 RX and TX are interrupt-driven; TX adds a 2 KiB ring and a
  three-byte FIFO prime when re-enabling `TXIM`, after which the TX IRQ
  drains the ring. A burst larger than the ring drops bytes (counted by
  `tx_drops`). The QEMU 16550 path remains polled.
- The TLA+ model is a protocol-level abstraction; there is no mechanized
  refinement proof between the model and the Rust code.

## License

Canq is licensed under the GNU General Public License, version 2 only
(`GPL-2.0-only`). The full license text is in [LICENSE](LICENSE).
