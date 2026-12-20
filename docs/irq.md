# Interrupts and async bottom halves (0.18.0)

This layer turns a device interrupt into a short top half plus a bottom half.
A bottom half is normally a prioritized async future; latency-critical input
can use a dedicated kernel thread instead.  It is intentionally smaller than
the Solaris or Linux interrupt subsystems: there is no blockable interrupt
thread, no per-priority interrupt pool, and no SPL.  The top half runs in the
external-interrupt trap with interrupts disabled; it acknowledges the device
and wakes its bottom half.

## PLIC

QEMU `virt` exposes a SiFive PLIC at `0xc000000` with 95 sources.  The kernel
maps the 6 MiB register window during `paging::init()` and uses the S-mode
context of each hart (`2 * hart + 1`).

- `irq::init()` sets every context threshold to 0.
- `irq::init_local()` sets the local threshold, re-enables every enabled
  source for this hart's context and enables `sie.SEIE`.  OpenSBI's warm init
  clears the S-mode PLIC enables and sets the threshold to 7 while starting
  a hart, so each hart calls this after it is released; the boot hart calls
  it again after the HSM starts.
- `irq::register(source, handler)` installs one top half per source.
- `irq::enable(source)` sets priority 1 and the enable bit on every hart's
  S-mode context.
- `irq::dispatch()` claims one source, runs its handler, then completes it.
  A source without a handler is disabled instead of completed repeatedly.

Cause 9 in `trap_handler()` is the supervisor external interrupt and calls
`irq::dispatch()`.  Source 10 is owned by the UART console.

Known source numbers on QEMU `virt` are virtio-mmio 1..8, UART0 10 and the
goldfish RTC 11.

## RISC-V syscall interrupt policy

Trap entry saves the full `TrapFrame` and hardware clears `sstatus.SIE`.
`user::handle_ecall()` then enables IRQs once for the syscall body, matching
x86_64's `syscall_entry` `sti`, and disables them again before returning to
`trap_handler()` so the trap-exit preemption check enters `schedule()` with
IRQs masked.  Syscall bodies therefore run preemptible; short critical
sections (for example the `sys_execve` task-mm/satp install and
`AddressSpace::switch_to`) save and restore the local mask explicitly with
`irq_save`/`irq_restore`.  Blocking loops call `yield_now()`/`sleep_ms()`
without toggling IRQs themselves.

The policy and single-hart timer-wake liveness are modeled by
`specs/SyscallIrq.tla` (`UnifiedPolicy = TRUE` passes, the legacy
`UnifiedPolicy = FALSE` configuration violates `SyscallBodyIrqEnabled` and
starves `TimerWake`).  `verify/verus/syscall_irq.rs` checks the local
syscall entry/body/exit and `sys_execve` mask contracts with Verus.

## Executor

`arch/riscv64/src/exec.rs` provides three executor kernel tasks pinned to hart 0, one per
scheduler priority band:

| band | task | priority |
| --- | --- | --- |
| high | `exec-high` | `PRIO_HIGH` (24) |
| medium | `exec-med` | `PRIO_MED` (16) |
| low | `exec-low` | `PRIO_LOW` (8) |

A band preempts lower bands through the normal scheduler.  Futures in one
band are polled cooperatively, FIFO, in batches of eight.  A device bottom
half normally lives in the medium band; a latency-critical input path can use
the high band.

`AsyncTask<N>` is a static node with `N` bytes of inline future storage, so
spawning, waking and polling never allocate.  `wake()` is safe from interrupt
context: it locks the executor's IRQ-spinlock-protected ready queue and posts
the executor semaphore.  A wake that arrives before the first poll or while
the future is being polled is latched in `wake_pending` and forces one more
poll, so a top half may enable its device immediately after spawning the
bottom half.

`wait_for_wake()` parks a future until the next `wake()`; the top half must
latch the device event (for example in a ring buffer), because wakes are
coalesced.  `yield_now()` moves the future to the back of its band.

The UART console deliberately does not use a future: its top half posts a
semaphore for a dedicated kernel thread, so input takes no executor hop.

## UART console RX

`console::init_rx_irq()` registers source 10 and enables `IER.RX`.  The UART
top half only drains the 16550 FIFO into a 256-byte software ring and posts
the console semaphore; it does not echo or send signals.  A dedicated
`console-rx` kernel thread at `PRIO_HIGH` applies termios, handles
Ctrl-C/Ctrl-Z/SIGQUIT, and queues ordinary bytes for `read_line()`.  It drains
at most 64 bytes per wake and posts its own semaphore again when the ring
still has data.

Signal characters are processed in the console thread, where
`current_task()` is the thread, not the console reader.  `console.rs`
therefore signals the terminal's foreground group, falling back to the
process group of the most recent `read_line()` caller; it never signals the
thread.  The timer no longer polls UART input.  Console output remains polled
on `LSR.THRE`, and blocked readers still yield until a complete line is
available.

## Virtio input

Legacy virtio-mmio input devices use PLIC source `slot + 1`.  Without other
virtio devices the keyboard and tablet often land in the low slots; with a
block device present QEMU may use higher free slots (for example sources 7
and 8).  `virtio_input::init()` records the actual slot source, builds the
event queues, registers one top half per device and enables the sources.

The top half only reads `InterruptStatus`, writes `InterruptACK` and posts the
`INPUT_WAKE` semaphore.  It deliberately does not acknowledge from the input
thread: if a completion arrives between the thread's last used-ring read and
its ISR acknowledgement, that bug would lose the next wake.

The HIGH-priority `input-rx` kernel thread drains the used ring, copies events
into a 256-entry software ring, re-arms the descriptors and notifies the
device.  `has_event()` and `read_raw()` only inspect that software ring; the
timer no longer calls `virtio_input::poll()`.  Readers still yield on an empty
event queue, so the input thread wakes the CPU through its ordinary
HIGH-priority scheduling.

## Virtio block

`virtio_blk::init()` records the transport slot's PLIC source (`slot + 1`),
registers `blk_top_half` and enables the source after the queue is live.  The
top half only reads `InterruptStatus`, writes `InterruptACK` and posts
`BLK_WAKE`; the used ring is read by the submitting task, never by the top
half.

A request holds a sleeping `Mutex` (not an `IrqSpinLock`) so `submit()` can
block.  It publishes the descriptor, notifies the device and then waits on
`BLK_WAKE` with a two-second deadline.  `Semaphore::wait_until()` parks the
task and arms a `DeadlineWake` timer, so a lost interrupt cannot wedge the
filesystem.  Requests are serialized because the driver uses one request
page and one data page.

The `/persist` store lock and the per-process fd table are sleeping
`Mutex`es too: a write holds both across the block wait.  `/tmp`, `/run` and
`/dev/shm` keep `IrqSpinLock` because they never sleep.  `Store::is_phys()`
reads the arena address without taking the `/persist` lock, so page-table
teardown cannot block on a disk request.

The boot-time `/persist` load happens before the scheduler starts; there is
no task to block, so `submit()` polls the used ring with a bounded spin and
does not acknowledge the interrupt.  A stale interrupt left pending from
that boot path is acknowledged by the top half once interrupts are enabled
again; its semaphore token is harmless because the waiter always re-checks
`used.idx`.

## Test path

The boot self-test exercises the real QEMU path:

1. the console registers source 10 during boot and enables `IER.RX`;
2. the test switches the 16550 to loopback (`MCR.LOOP`) and writes `A` to
   the transmit holding register;
3. the looped byte raises PLIC source 10; trap cause 9 drains it into the
   software ring and wakes the `console-rx` kernel thread;
4. the HIGH-priority thread applies termios and queues `A`;
5. the test pops it from the input queue.

The test also reads back PLIC priority/enable state and waits for every hart's
`irq::init_local()` to re-enable source 10, which catches an OpenSBI warm-init
regression.  The interactive `init-smoke` path sends real bytes over QEMU
stdio and Ctrl-C to a foreground `sleep`, checking that the shell recovers.
Ctrl-Z, `bg` and `fg` were also exercised against the same path in an
interactive shell session.  `display-smoke` sends a QMP key through the
virtio-input IRQ path, and `xfce-interactive` drives Xorg with keyboard and
pointer events.

## Limits

- Executors and their futures are pinned to hart 0.  A wake from another
  hart sends an SBI IPI to hart 0; the woken future runs when its band
  outranks the running task or at the next schedule point.  The console-rx
  thread is pinned to hart 0 too.  These kernel threads are deliberately not
  marked stealable, so the scheduler's idle-pull work stealer never moves
  them; only explicitly marked background kernel tasks migrate.  User
  address spaces remain pinned for now.
- One handler per source: no shared interrupt lines and no per-registration
  argument (the handler receives only the source number).
- No MSI-X, no interrupt affinity control and no threaded/blockable top
  halves.
- The PLIC has no software-pending register; tests use the UART loopback.
- UART console TX is polled and `read_line()` yields until a line is ready;
  there is no console wait queue yet.
- The `input-rx` thread is pinned to hart 0 and readers still yield on an
  empty event ring; a full software ring drops events, but counts the loss
  and logs powers of two so overflow is no longer silent.
- Only one virtio-blk request is in flight.  The block wait is bounded by a
  two-second timer, but there is no request queue or retry policy beyond
  returning `EIO`.

## Future work: per-hart executors

The executor workers are already kernel threads (`mm == NULL`); they are
pinned to hart 0 by `exec::init()`.  The planned next step runs one executor
per priority band on every hart:

- `EXECUTORS` becomes `[Executor; MAX_CPUS * 3]`; `init()` spawns
  `exec-{high,med,low}-{cpu}` on each CPU.
- `AsyncTask::spawn_on(cpu, future, prio)` binds a future to that CPU's
  executor.  The existing `spawn()` keeps hart 0 as the default.
- `irq::enable_on(source, cpu)` enables a PLIC source only in that hart's
  S-mode context.  `enable()` remains "all harts".
- An interrupt taken on hart N wakes the bottom half on hart N, so the
  handoff needs no IPI and keeps the device state in that hart's cache.
- Single-queue devices are pinned to the hart that consumes their events;
  multi-queue devices can get one bottom half per queue and hart.
- The UART self-test should move to hart 1 and assert that both the top half
  and the console thread ran there; source 10 should be enabled only on that
  hart once per-source affinity exists.  The console and input threads
  follow the same placement rule as an executor.

This does not require the migratable pool: each executor remains a pinned
kernel thread, and a future never migrates after spawn.  The idle-pull work
stealer added for P2 only moves tasks explicitly marked stealable, so it
leaves these pinned threads and their futures alone.

A migratable executor pool is still deferred.  `Task::cpu` is now atomic and
an idle hart can take a stealable kernel task from another runqueue and run
it, but executors would additionally need an affinity mask and a wake-CPU
selection policy.  Migrating user address spaces needs a separate audit of
trap and satp state.
That is the right shape for a throughput-oriented background workqueue, not
for IRQ bottom halves: the interrupt is already on a hart, and moving its
bottom half adds an IPI and cold-cache latency.
