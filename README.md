# Canq

A minimal, runnable SMP RISC-V 64 kernel:

- **Linux-style context switching**: `__schedule` / `context_switch` /
  `switch_to` / `finish_task_switch`, per-CPU runqueues, only callee-saved
  registers are saved, and the kernel stack is switched;
- **Solaris-style turnstile synchronization**: a priority-ordered wait queue
  with direct ownership handoff and priority inheritance, so a waiter observes
  `owner == self` when `schedule()` returns;
- **`intrusive-collections` building blocks**: both runqueues and turnstile
  wait queues are `LinkedList<UnsafeRef<Task>>` with the list links embedded
  in each task;
- **TLA+ model checking with TLC**: the scheduler, the turnstile protocol, and
  the subtle "woken while still running" race.

The current v0 scope: kernel threads only (no user mode or syscalls),
CPU-pinned tasks, preemptive priority scheduling, four harts on QEMU `virt`,
polled 16550 UART, and timer + SBI IPI wakeups.

## Quick start

```sh
./run.sh      # build and run the kernel self-test on QEMU (exit code 0 = pass)
./check.sh    # kernel self-test + TLC safety/liveness + race reachability witness
```

Dependencies (already prepared under `tools/` in this workspace):

- Rust target `riscv64gc-unknown-none-elf`
- `qemu-system-riscv64` + OpenSBI (locally unpacked in `tools/sysroot`)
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
- expected `counter = 8*300 + 1000 = 3400`, with at least one block observed.

Five consecutive release runs passed, including the PI assertions.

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
  `finish_task_switch()` frees a dead task's stack. Small kernel objects
  still use the bump allocator in `alloc.rs`.
- `frames::self_test()` runs at boot and checks double free, reserved-frame
  rejection, accounting and contiguous allocation/free.
- Verified two ways: `specs/FrameAlloc.tla` (TLC) and the Kani proofs in
  `verify/` (`make kani`).

## Sv39 paging

- `src/paging_core.rs` implements the Sv39 structure: PTE encode/decode,
  canonical-address checks, the three-level walk, and
  `map` / `unmap` / `protect` / `translate` for 4 KiB leaves. The page-table
  memory is abstracted behind `PageTableMemory`, so the same source is used
  by the kernel and by Kani.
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
- **Deliberate differences from Solaris** (see `src/sync.rs`): the turnstile
  is embedded in the mutex instead of living in a global hash table; wake-one
  plus ownership handoff instead of wake-all; priority restoration for nested
  locks (a task holding several mutexes) is not tracked yet; the chain walk is
  bounded rather than unbounded.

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
protect preserving the PA) — all 10 pass with 0 failures.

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
  asm/boot.S      boot, BSS clearing, HSM secondary entry
  asm/trap.S      full trap frame save/restore
  asm/switch.S    __switch_to and first_switch
  cpu.rs          per-hart state (tp register), IRQ primitives
  sched.rs        Task, runqueue, schedule, switch, exit
  sync.rs         IrqSpinLock, Turnstile, Mutex (handoff)
  trap.rs         timer / SSIP (IPI) / exceptions
  sbi.rs          TIME / IPI / HSM
  alloc.rs        bump allocator (small kernel objects)
  frame_alloc.rs  bitmap physical frame allocator (arch independent)
  frames.rs       RAM layout, reservations, task stacks
  paging_core.rs  Sv39 PTE/walk/map/unmap/protect (arch independent)
  paging.rs       kernel address space, W^X, satp, TLB flush
  console.rs      16550 UART
  main.rs         boot flow and self-tests
verify/           Kani proofs for src/frame_alloc.rs and paging_core.rs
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
- Tasks are pinned to CPUs with no load balancing or migration; next: work
  stealing or push/pull balancing.
- Task stacks are freed on task exit, but kernel objects are still bump
  allocated and never freed; a slab/free-list allocator is future work.
- Sv39 is kernel-only with a single identity-mapped address space: no
  per-task page tables, user-mode mappings, huge pages or ASIDs yet.
  TLB shootdown covers this single address space with one outstanding
  request; per-address-space masks and concurrent requests are future
  work, and page-table frames are never freed.
- PI chains use a bounded 8-hop walk; nested-lock priority restoration and
  an unbounded Solaris-style chain are future work.
- Only a polled UART; next: PLIC external interrupts and block devices.
- The TLA+ model is a protocol-level abstraction; there is no mechanized
  refinement proof between the model and the Rust code.

## License

Canq is licensed under the GNU General Public License, version 2 only
(`GPL-2.0-only`). The full license text is in [LICENSE](LICENSE).
