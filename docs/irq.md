# Interrupts and async bottom halves (0.18.0)

This layer turns a device interrupt into a short top half plus a prioritized
bottom-half future.  It is intentionally smaller than the Solaris or Linux
interrupt subsystems: there is no blockable interrupt thread, no per-priority
interrupt pool, and no SPL.  The top half runs in the external-interrupt trap
with interrupts disabled; it acknowledges the device and wakes a future.

## PLIC

QEMU `virt` exposes a SiFive PLIC at `0xc000000` with 95 sources.  The kernel
maps the 6 MiB register window during `paging::init()` and uses the S-mode
context of each hart (`2 * hart + 1`).

- `irq::init()` sets every context threshold to 0.
- `irq::init_local()` runs on each hart and enables `sie.SEIE`.
- `irq::register(source, handler)` installs one top half per source.
- `irq::enable(source)` sets priority 1 and the enable bit on every hart's
  S-mode context.
- `irq::dispatch()` claims one source, runs its handler, then completes it.
  A source without a handler is disabled instead of completed repeatedly.

Cause 9 in `trap_handler()` is the supervisor external interrupt and calls
`irq::dispatch()`.

Known source numbers on QEMU `virt` are virtio-mmio 1..8, UART0 10 and the
goldfish RTC 11.

## Executor

`src/exec.rs` provides three executor kernel tasks pinned to hart 0, one per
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

## Test path

The boot self-test exercises the real QEMU path:

1. spawn a UART0 bottom half in the medium band;
2. register the top half for PLIC source 10 and enable the source;
3. arm `IER.THRI`; the 16550 asserts an interrupt;
4. trap cause 9 claims source 10, the top half disarms the UART and calls
   `AsyncTask::wake`;
5. the medium-band executor runs the bottom half.

The test also reads back PLIC priority/enable state and checks that a claim
with no pending source returns zero.  The normal console remains polled; this
test does not change the UART driver model.

## Limits

- Executors and their futures are pinned to hart 0.  A wake from another
  hart sends an SBI IPI to hart 0; the woken future runs when its band
  outranks the running task or at the next schedule point.
- One handler per source: no shared interrupt lines and no per-registration
  argument (the handler receives only the source number).
- No MSI-X, no interrupt affinity control and no threaded/blockable top
  halves.
- The PLIC has no software-pending register; tests use a real UART interrupt.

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
  and the bottom half ran there.

This does not require scheduler load balancing: each executor remains a
pinned kernel thread, and a future never migrates after spawn.

A migratable executor pool is deferred.  It would require changing
`Task::cpu` into an affinity mask, adding cross-CPU runqueue migration and a
wake-CPU selection policy.  That is the right shape for a
throughput-oriented background workqueue, not for IRQ bottom halves: the
interrupt is already on a hart, and moving its bottom half adds an IPI and
cold-cache latency.
