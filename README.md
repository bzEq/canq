# Canq

A minimal, runnable SMP RISC-V 64 kernel:

- **Linux-style context switching**: `__schedule` / `context_switch` /
  `switch_to` / `finish_task_switch`, per-CPU runqueues, only callee-saved
  registers are saved, and the kernel stack is switched;
- **Solaris-style turnstile synchronization**: a FIFO wait queue with direct
  ownership handoff, so a waiter observes `owner == self` when `schedule()`
  returns;
- **`intrusive-collections` building blocks**: both runqueues and turnstile
  wait queues are `LinkedList<UnsafeRef<Task>>` with the list links embedded
  in each task;
- **TLA+ model checking with TLC**: the scheduler, the turnstile protocol, and
  the subtle "woken while still running" race.

The current v0 scope: kernel threads only (no user mode or syscalls),
CPU-pinned tasks, preemptive round-robin, four harts on QEMU `virt`, polled
16550 UART, and timer + SBI IPI wakeups.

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
canq: boot hart 0, 4 harts configured
canq: hart 1 start -> 0
...
[test] counter=3400 expected=3400 turnstile_blocks=2400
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
- expected `counter = 8*300 + 1000 = 3400`, with at least one block observed.

Five consecutive release runs passed.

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

- `owner`: the current holder;
- `waiters`: the FIFO wait queue (an intrusive linked list);
- `blocked_total`: a block counter used by the tests.

`lock()` contention path:

```
irq_save
turnstile.lock_raw()
if owner == null       -> owner = self; return
else                   -> state = BLOCKED; waiters.push_back(self)
drop turnstile lock
schedule()             // enter the scheduler with IRQs disabled
```

`unlock()`:

```
irq_save
turnstile.lock_raw()
w = waiters.pop_front()
if w: owner = w; woken[w] = true; enqueue w on its CPU runqueue
else: owner = null
drop turnstile lock
if w is on another CPU: SBI IPI
irq_restore
```

Key points:

- **No lost wakeups**: a waiter marks itself `BLOCKED` and enqueues while
  holding the turnstile lock, and an unlocker can only pop it afterwards.
  If the waiter has already been woken and queued by the time it calls
  `schedule()`, `on_rq` makes the enqueue idempotent and the scheduler may
  simply pick it and continue.
- **Direct handoff**: after waking, the waiter re-checks `owner == self` and
  returns from `lock()` without contending again. This is FIFO and avoids a
  thundering herd.
- **Deliberate differences from Solaris** (see `src/sync.rs`): the turnstile
  is embedded in the mutex instead of living in a global hash table; wake-one
  plus ownership handoff instead of wake-all; priority inheritance via
  turnstile chains is not implemented yet (the `owner` pointer is the hook
  where PI will be added).

## TLA+ model checking

`specs/Canq.tla` models the protocol above. `specs/Canq.cfg` checks safety:

```sh
make tlc     # safety + liveness
make race    # prove the critical race is reachable (expects a violation)
```

Verified invariants (2 tasks, 2 CPUs, at most 3 contended enqueues):

- `MutualExclusion`: at most one task in the critical section at any time;
- `OwnerConsistent`: the task in the critical section is the owner, and a
  pending handoff owner always has `woken` set;
- `NoLostWaiter`: a non-empty turnstile queue implies an owner exists (there
  is never a waiter without someone able to wake it);
- `QueueMatchesInq` / `QueueUnique`: the wait queue matches `inq` and has no
  duplicates;
- `OnRqConsistent` / `RqUnique`: `on_rq` exactly matches the per-CPU
  runqueues, and a task never appears on two queues;
- `OnCpuState` / `BlockedState`: running/blocked/ready/dead states agree with
  the CPU and runqueue state;
- `Fifo`: direct handoff strictly follows ticket FIFO order;
- liveness: under fairness, `blocked => eventually in the critical section`.

TLC results: safety checks `371 distinct states`; liveness checks
`742 total distinct states`; both report `No error has been found`.
`specs/CanqRace.cfg` finds a state with
`pc = <<S_BLOCKING, S_RUNNING>>, woken = <<TRUE, ...>>, onrq = <<TRUE, ...>>`,
proving that the model covers the trickiest interleaving: a waiter that is
still running on its CPU has already been handed the lock by an unlocker on
another CPU.

Model boundaries: CPU-affine tasks, no priority inheritance, a `MaxTickets`
bound to keep the state space finite, and no weak-memory or assembly-level
modelling (the latter is covered by the QEMU tests).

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
  alloc.rs        bump allocator
  console.rs      16550 UART
  main.rs         boot flow and self-tests
specs/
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
- The bump allocator never frees task stacks; `finish_task_switch` is the
  place where reclamation will be added.
- No priorities or PI yet; next: Solaris turnstile chains on top of
  `Turnstile`.
- Only a polled UART; next: PLIC external interrupts and block devices.
- The TLA+ model is a protocol-level abstraction; there is no mechanized
  refinement proof between the model and the Rust code.

## License

Canq is licensed under the GNU General Public License, version 2 only
(`GPL-2.0-only`). The full license text is in [LICENSE](LICENSE).
