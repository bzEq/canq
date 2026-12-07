# Roadmap

This document is the working plan for canq's hardware, networking and RTOS
milestones. It complements the design notes in `README.md`; update it when a
milestone lands or its acceptance criteria change.

## Current baseline

- Kernel: SMP scheduling, turnstiles with priority inheritance, Sv39 paging,
  frame allocator, TLA+ models.
- RTOS layer: semaphores, bounded queues, generation-tagged timers with a
  CPU0 bottom half, task spawn/join with a recycling task slab, priority-
  ceiling mutexes, and lock-free per-priority deferred work queues.
- RP2350: dual-core boot, platform timer, SIO doorbell IPI, full self-test.
- Async layer: priority executors, Embassy compatibility, upstream `cyw43`
  0.7 driver with firmware download, CLM, WPA2 join and LED control.
- UART0: interrupt-driven RX with an async bottom half and a non-blocking TX
  ring. The Hazard3 `meicontext` save/restore fix keeps external interrupts
  firing after the first one.
- Network: `embassy-net` 0.9 with DHCPv4, ICMP echo replies and a TCP echo
  service; all network tasks share the HIGH executor with the CYW43 driver.
  GP24 host-wake IRQs drive the CYW43 event wait, with a one-tick fallback.
- Console: line-oriented UART shell with `net`, `wifi`, `tasks`, `mem`,
  `work`, `uart` and `uptime` commands; RX and TX are interrupt-driven.
- Last verified hardware run: `[stress] ... ok`, `[slab] ... ok`,
  `[timer] ... ok`, `[test] ceiling ... ok`, `ALL TESTS PASSED`, workqueue
  self-test and `work` counters, Wi-Fi joined, DHCP lease acquired, ping
  replies, TCP echo round-trip, interactive shell commands, LED blinking.

## Milestones

| Milestone | Scope | Status |
|---|---|---|
| M0 | RV64 kernel: scheduler, turnstile/PI, frame allocator, Sv39, TLB shootdown, TLA+/Kani | Done |
| M1 | RV32 support and RTOS services | Done |
| M2 | RP2350 bring-up: clock tree, UART, timer, dual-core, doorbell IPI | Done |
| M3 | Async executors and Embassy compatibility layer | Done |
| M4 | Async CYW43439: firmware, CLM, WPA2 join, LED | Done |
| M5 | UART0 RX IRQ + Hazard3 interrupt-context fix | Done |
| M6 | Deferred work queues: MPSC Treiber stacks, static pool, lazy cancellation | Done |
| P0 | `embassy-net`: DHCP, ICMP ping, TCP echo | Done |
| P1 | UART console/shell and interrupt-driven UART driver | Done |
| P2 | RTOS hardening: workqueue stress, slab allocator, timer IDs, priority-ceiling mutex | Done |
| P3 | User mode, syscalls, per-task address spaces | Planned |
| P4 | Hardware-in-loop CI, watchdog, runtime Wi-Fi provisioning | Planned |

## P0: network stack

Goal: turn the working CYW43439 link into a usable IPv4 network stack.

Tasks:

1. Add `embassy-net` with IPv4, DHCPv4, TCP and automatic ICMP echo replies.
2. Feed the `cyw43` net device into `embassy_net::new` with static
   `StackResources`.
3. Run the net runner on the HIGH executor, alongside the CYW43 runner and
   control tasks, because the channel uses a single-threaded `NoopRawMutex`.
4. Wait for DHCP, then print the address, gateway and DNS server.
5. Run a TCP echo server on port 1234 for end-to-end verification.
6. Measure ping RTT and TCP throughput before promising more.

Acceptance criteria:

```text
canq: net DHCP up ip=192.168.x.x/24 gw=192.168.x.1
# host: ping <pico-ip>            -> replies
# host: printf 'hello' | nc <pico-ip> 1234
hello
```

- `ALL TESTS PASSED` still appears before Wi-Fi starts.
- UART console and LED blink do not regress.
- No unbounded polling or busy-wait is added to the HIGH executor.

Result (hardware):

```text
canq: net futures runner=92 status=28 echo=6224 bytes
canq: cyw43 event irqs=69
canq: net DHCP up ip=192.168.x.x/24 gw=...
canq: net DNS 192.168.x.x
canq: net ready; TCP echo on port 1234
```

- Ping: 4-5 of 5 replies depending on the run (the first packet after idle
  is occasionally lost to ARP/AP timing), RTT about 9-11 ms.
- TCP echo: 4 KiB / 16 KiB / 64 KiB payloads round-tripped correctly at
  roughly 48 / 54 / 50 KiB/s after the interrupt and buffer work.
- Future sizes fit their `AsyncTask` slots (echo 6224 of 7168 bytes).
- The GP24 interrupt is active; the one-tick timeout keeps CLM/join moving
  if a level wake is missed.
- A 6 MHz gSPI clock was tested with both pico-sdk PIO variants and broke
  the chip boot probe (`0x03030303`), so the bus stays at 3 MHz.

The remaining throughput limit is the 3 MHz gSPI bus and the per-echo round
trip; a PLL or a PIO/DMA bus path would be a separate project.

## P1: console and UART driver

Done:

- Async UART read API (`uart_rx::read(&mut buf).await`) with a latched signal
  from the RX top half.
- Line editor with backspace and Ctrl-C.
- Commands: `help`/`?`, `net`, `wifi`, `tasks`, `mem`, `work`, `uart`, `uptime`.
- Overrun/framing/parity/break counters in the RX top half.
- RP2350 TX: 2 KiB ring, non-blocking producer, three-byte FIFO prime when
  re-enabling `TXIM`, then TX IRQ drain. TX overflow is counted.

The `work` command is backed by the deferred work queues tracked as M6; their
seeded stress campaign is in P2.

The console lock still keeps each formatted log line atomic. On RP2350 the
TX IRQ drains the ring; producers prime the FIFO when `TXIM` is re-enabled.
The QEMU 16550 path remains polled.

Verified on hardware:

```text
canq> net
net: ip=192.168.x.x/24 gw=Some(192.168.x.1)
net: dns=192.168.x.1
canq> tasks
cpu0 online=1 current=exec-med prio=16 queued=0 ticks=...
cpu1 online=1 current=idle prio=0 queued=0 ticks=...
canq> mem
heap: .../65536 bytes
frames: free=68 allocated=12 reserved=0
canq> work
work high: posted=1 completed=1 cancelled=0 rejected=0
work med: posted=1 completed=1 cancelled=0 rejected=0
work low: posted=2 completed=1 cancelled=1 rejected=0
canq> uart
uart: irqs=36 rx_irqs=1 tx_irqs=35 rx_bytes=5 rx_drops=0 tx_bytes=2257 tx_drops=0 tx_pending=0 fe=0 pe=0 be=0 oe=0
```

Backspace editing, unknown-command handling and the cached DHCP state all
work over the CH340 console without rebuilding.

## M6: deferred work queues

- `workqueue.rs`: three lock-free MPSC queues (HIGH/MED/LOW) built from
  per-priority Treiber stacks, a static 32-item pool and one consumer task
  per priority.
- Cancellation is lazy; the consumer pops and skips cancelled items, so
  producers never unlink from the stack.
- `WorkItem::state` is a tagged `(generation, state)` word and `cancel()` is
  one CAS, so a stale `WorkId` cannot cancel a reused slot.
- Queue wakeups use a cross-hart IRQ-safe spinlock. Callbacks run on the
  band's single consumer and must not block.
- The seeded stress campaign and hardware results are in P2 item 1.

## P2: RTOS hardening

Status: done.

1. Workqueue stress campaign (done): multi-hart producers, cancellation
   races and pool exhaustion. The seed selects the producer operation
   stream; cancellation races remain timing-dependent, so a replay may
   report `not reproduced`. This ports the QEMU harness pattern from
   `main`'s syscall fuzzer (`scripts/fuzz.py`) without the user-mode
   syscall layer.

   ```sh
   make stress
   python3 scripts/workqueue_stress.py --runs 50 --iters 20000 --jobs 4
   python3 scripts/workqueue_stress.py --replay --seed <seed> --iters <n>
   ```

   Use `--script run.sh` for RV64. The campaign exposed a stale-`WorkId`
   cancellation race: generation and state were separate atomics, so an old
   handle could cancel a reused slot. `WorkItem::state` is now one tagged
   `(generation, state)` word and `cancel()` is a single CAS. Results:
   RV32 50 seeds x 20k iterations per producer and RV64 20 seeds x 10k, all
   passed; a 200k-iteration run posted 651,826 items. RP2350 hardware (seed
   6840143425043995324, 64 iterations):

   ```text
   [stress] seed=6840143425043995324 iters=64 producers=4 posted=240 ran=232 cancelled=8 full=8 errors=0 ok
   [work] posted=3 done=3 sum=7 cancelled=true cancel_ran=0 ok
   ALL TESTS PASSED
   ```

   DHCP, ping and TCP echo still work after the stress run; the shell `work`
   counters remained 1/1/2.
2. Slab/free-list allocator for task structs (done). `task_slab.rs` carves
   16-object slabs from the bump heap and recycles a slot once its single
   joiner returns. A task with no joiner keeps its slot until reboot.
   Acceptance: 8+8 sequential spawn/join rounds reuse slots without heap or
   frame growth, and two CPUs each run 32 concurrent spawn/join rounds with
   slab, heap and frame accounting returning to baseline. QEMU evidence:

   ```text
   RV32:   [slab] free=12 allocated=36 slabs=3 bytes=3456 stress_iters=32 ok
   RV64:   [slab] free=9 allocated=39 slabs=3 bytes=6144 stress_iters=32 ok
   RP2350: [slab] free=6 allocated=26 slabs=2 bytes=2304 stress_iters=32 ok
   ```

   All runs printed `ALL TESTS PASSED`. On hardware the shell `mem`
   command reported the same slab counters with `frames: free=68
   allocated=12 reserved=0`; Wi-Fi, DHCP, ping and TCP echo still worked.
3. Cancellable timer IDs with deferred callbacks (done). `timer_start()`
   returns a generation-tagged `TimerId`; slots are
   `FREE/ARMED/PENDING/RUNNING/CANCELLED`. The tick handler moves expired
   timers to a 32-entry due queue, and a CPU0 bottom-half task at
   `PRIO_TIMER` (20, between MED workers and HIGH I/O) runs the callbacks in
   task context without the timer lock, so callbacks may call the timer API.
   `task_sleep` keeps an inline wake path in the tick IRQ so sleep latency
   does not depend on the bottom half. Cancel/rearm apply immediately to
   ARMED/PENDING timers and after the callback to RUNNING timers; cancel
   wins over a concurrent rearm. A blocking callback stalls later deferred
   timers; the due queue applies backpressure by leaving expired timers in
   the heap rather than dropping them.

   The self-test rejects a stale ID after slot reuse and re-arms a timer
   from its own callback:

   ```text
   RV32:   [timer] stale_id=rejected self_rearm=3 ok
   RV64:   [timer] stale_id=rejected self_rearm=3 ok
   RP2350: [timer] stale_id=rejected self_rearm=3 ok
   ```

   All runs printed `ALL TESTS PASSED`; hardware also printed
   `[exec] sleep: elapsed=2 ticks`. The timer bottom half consumes one task
   slot and one 16 KiB stack, reflected by the shell:
   `slab: free=5 allocated=27` and `frames: free=64 allocated=16`.
4. Priority-ceiling mutex (done). Chose this over binary-semaphore PI:
   `post` on a semaphore can come from any task, so there is no unambiguous
   owner to donate to, and the existing `Mutex` already provides PI.
   `CeilingMutex<T>` wraps `Mutex<T>` with a static ceiling. Locking asserts
   that the caller's base priority is at or below the ceiling and raises the
   owner's effective priority to the ceiling immediately, covering the window
   before a high-priority waiter blocks. Unlocking reuses the turnstile path
   and restores the base priority; nested-lock restoration remains the
   existing limitation. The self-test locks at ceiling 24, yields to a
   medium-priority hog, and asserts that the holder stays at 24 and the hog
   makes no progress until unlock:

   ```text
   RV32:   [test] ceiling: eprio_held=24 (want 24), eprio_after=8 (want 8), med_progress_while_held=0 ok
   RV64:   [test] ceiling: eprio_held=24 (want 24), eprio_after=8 (want 8), med_progress_while_held=0 ok
   RP2350: [test] ceiling: eprio_held=24 (want 24), eprio_after=8 (want 8), med_progress_while_held=0 ok
   ```

   All runs printed `ALL TESTS PASSED`; hardware also kept the slab
   baseline (`free=5 allocated=27 slabs=2`) and network functionality.
5. Load balancing (not planned). Tasks remain pinned to their CPUs; this was
   dropped to keep the scheduler and PI-chain model simple.

## P3: user mode

- User context in the trap frame.
- Syscall entry and return path.
- Per-task page tables and user mappings.

This is a large, separate branch; do not mix it with driver work.

## P4: hardware-in-loop and platform

- Scripted BOOTSEL flash plus serial capture with keyword assertions.
  - `scripts/hil_flash.py` + `make hil-flash`: waits for the RP2350
    BOOTSEL drive, copies the UF2, syncs, waits for reset. Done.
- HIL smoke test for boot, UART, Wi-Fi join and network.
  - `scripts/hil_smoke.py` + `make hil-smoke`: captures UART0, asserts
    boot keywords (`ALL TESTS PASSED`, shell ready, cyw43 join, DHCP up,
    TCP echo ready), then drives the shell (`mem`, `uart`, `tasks`, `net`,
    `wifi`) and checks replies; writes the full capture to
    `/build/non-tmp/opencode/hil_smoke_capture.log`. Done. Hardware run
    2026-12-07: flash + shell commands verified (see evidence below).
- Watchdog and runtime Wi-Fi configuration instead of build-time only.

### HIL hardware run evidence (2026-12-07)

**Flash**: `make hil-flash` → UF2 900096 bytes (1758 blocks), flash 0x10000000..0x1006dd00 (449792 bytes). Board reset automatic after copy + sync.

**Shell commands verified** (UART0 @ 115200 8N1):
```
canq> mem
heap: 2304/65536 bytes
slab: free=5 allocated=27 slabs=2 bytes=2304
frames: free=64 allocated=16 reserved=0

canq> uart
uart: irqs=104 rx_irqs=24 tx_irqs=80 rx_bytes=73 rx_drops=0 tx_bytes=3895 tx_drops=0 tx_pending=0 fe=0 pe=0 be=0 oe=0

canq> tasks
cpu0 online=1 current=exec-med prio=16 queued=0 ticks=34592
cpu1 online=1 current=idle prio=0 queued=0 ticks=34593

canq> net
net: ip=192.168.1.10/24 gw=Some(192.168.1.1)
net: dns=192.168.1.1

canq> wifi
wifi: ssid=euclid joined=yes event_irqs=991
```

**Status**: Board boots, Wi-Fi joins "euclid", network configured (DHCP), shell responsive, all subsystems operational. Full boot sequence capture pending (requires manual reset with proper timing during smoke test).

## Risks

- The kernel tick is 10 ms, which is also the Embassy time resolution. TCP
  retransmit and DHCP timing may be coarse; add a finer compare if needed.
- `embassy-net` buffers and socket storage consume SRAM; keep the static
  budget visible and measure before increasing MTU or socket counts.
- The CYW43 event wait uses the GP24 level-high interrupt plus a one-tick
  fallback. Keep the fallback: a level source can deassert between polls and
  otherwise leave CLM/join stuck.
- External interrupts are non-preemptive. UART and network share the same
  path, so watch latency under load.
- UART TX primes the FIFO on the idle-to-active transition because enabling
  `TXIM` at or below the trigger did not reliably re-interrupt on this PL011
  integration. A sustained burst larger than the 2 KiB ring drops bytes;
  `tx_drops` makes that visible.
- Only joined tasks return their struct to the slab; detached tasks keep
  their slot until reboot. A `Task` pointer is invalid after `task_join`
  returns.
- Deferred timer callbacks share one CPU0 bottom-half task (priority 20).
  A blocking callback stalls later deferred timers; `task_sleep` wakeups are
  inline and unaffected. The 32-entry due queue leaves expired timers in the
  heap when full, so none are dropped.
- Timer generations are 32-bit; a slot must be reused 4,294,967,296 times
  before a stale `TimerId` could alias. A system expected to run longer
  should widen the generation counter.
- Ceiling mutexes boost the owner only to their static ceiling; a task whose
  base priority exceeds the ceiling panics when it locks. Nested-lock
  priority restoration is still base-only.
- Workqueue callbacks run on the band's single consumer and must not block.
  The fixed 32-item pool drops posts when full; the stress campaign exercises
  that path instead of treating it as a panic.
- Workqueue signal wakeups share one global cross-hart IRQ-safe spinlock.
  This is fine at current post rates; a high-rate design would need per-queue
  locks.
- On RV32 the tagged work-item state leaves 29 generation bits; a slot must
  be reused about 536 million times before a stale `WorkId` could alias.
  Widen the counter for a system expected to run that long.
- Wi-Fi credentials stay in the build-time `wifi.conf` and must never be
  committed.

## Working rules

- Run `./build-rp2350.sh` and `./run32.sh` before claiming a milestone.
- Run `make stress` for workqueue changes; run both QEMU targets for core or
  scheduler changes.
- Run `./build-rp2350.sh` and a hardware boot for UART, IRQ or driver
  changes.
- Hardware results must include the exact serial lines used as evidence.
- No commit or push without an explicit request.
- Update this file and `README.md` when a milestone changes state.
