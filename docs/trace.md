# In-kernel tracing (design)

Status: accepted design for a general low-overhead tracing framework.  The P0
subset is implemented in `arch/riscv64/src/trace.rs` on RISC-V and `arch/x86_64/src/trace.rs` on
x86_64: per-CPU binary rings, a 16-byte event header with a 24-byte payload, a
boot-stage ring, probe descriptors, drop counters, the legacy `SD_*`/`TM_*`
text dump, and the `canq.trace`/`canq.trace.all` switches.  Both architectures
use the same event format and probe IDs.  The binary consumer, aggregations,
per-probe runtime control and the userland decoder remain future work.

## Goals

- Near-zero cost when disabled.
- Per-CPU, bounded, allocation-free recording in probe context.
- Runtime enable/disable and per-probe selection.
- A userland consumer that decodes binary events, aggregates them and exports
  them; no serial printing in hot paths.
- Low-overhead latency metrics: IRQ-off duration, syscall latency,
  wake-to-run, COW/fork/mmap, TLB shootdown, input-to-X and lock contention.
- Keep the existing `canq.trace`/`trace-smoke` protocol validation working.

## Non-goals

- A full DTrace port or the D language.
- A general in-kernel bytecode VM in the first implementation.
- Dynamic function-boundary tracing (`fbt`/kprobes), instruction patching or
  single-stepping.
- Loadable tracing modules.
- Destructive probe actions such as `system()`, arbitrary kernel writes or
  stopping CPUs.
- Always-on tracing.  Production boots run with tracing disabled.

## Current state

`arch/riscv64/src/trace.rs` and `arch/x86_64/src/trace.rs` provide:

- per-CPU binary event rings (32768 events/CPU on RISC-V, 8192 on x86_64)
  with a 16-byte header and three `u64` payload words;
- a separate boot-stage ring;
- stable probe descriptors and IDs, including the legacy `SD_*`/`TM_*` set;
- `canq.trace` compatibility text mode and `canq.trace.all` for new probes;
- `trace::dump()` prints the text stream and the drop count at the end of the
  boot self-test;
- RISC-V IRQ/scheduler/COW/syscall probes and x86_64 IRQ/PIT/IPI/SMP/syscall
  probes as the architecture bring-up grows.

`scripts/trace-smoke.py` remains the RISC-V compatibility validator;
`arch/x86_64/trace-check.sh` validates the x86_64 P0 text dump in both modes.

The existing event IDs and text format remain a compatibility mode.  Remaining
P1 work is the binary consumer, per-probe runtime masks, aggregations and the
userland decoder.

## DTrace inspiration

The design borrows DTrace's architecture, not its implementation:

| DTrace idea | Canq |
| --- | --- |
| Providers and probes | `provider:probe` names with stable IDs and typed arguments |
| Static probes, dynamic enable | Compile-time probe sites behind a static key |
| Per-CPU buffers | One single-producer ring per CPU; drop counters |
| Aggregations | In-kernel count/sum/min/max/log2 histograms |
| Predicates and actions | Declarative filters first; a small safe VM later |
| Speculation | Optional later phase |
| Userland consumer/tooling | `canq trace` decodes, filters, aggregates and exports |
| Safety model | No allocation, sleep, locks or unbounded loops in probe context |

Not borrowed: the full D language and CTF type system, dynamic `fbt`/kprobes,
loadable providers, `system()`-style actions and DTrace's kernel-module
provider machinery.

## Probe model

A probe is identified by a stable `u16` ID and a `provider:probe` name.  A
static descriptor carries the name, argument schema and flags:

```rust
pub struct ProbeDesc {
    pub id: u16,
    pub provider: &'static str,
    pub name: &'static str,
    pub args: &'static [ArgType],
    pub flags: u32,
}
```

Probe sites are ordinary Rust statements behind a static key:

```rust
tracepoint!(SCHED_SWITCH, prev: u32, next: u32, prio: u8, cpu: u16);
```

When tracing is disabled, the site performs one predictable branch and never
touches the ring.  A future implementation may patch the branch to a NOP for
an even lower disabled cost; the first version does not.

Probe context rules:

- no allocation, no sleeping, no blocking locks, no page faults;
- payloads come from registers, stack values and fixed probe arguments;
- no user-memory access except dedicated fault-safe helpers;
- bounded stack unwinding only;
- the tracer must not trace itself;
- a full ring drops the event and increments a counter; it never blocks.

## Event format

Binary events are written to per-CPU rings:

```rust
#[repr(C)]
pub struct EventHeader {
    pub timestamp: u64, // monotonic nanoseconds
    pub probe: u16,
    pub cpu: u16,
    pub flags: u16,
    pub len: u16,       // payload length, excluding this header
}
```

- The header is 16 bytes; payloads are 8-byte aligned.
- `flags` records overflow/loss/sampling bits.
- Payload layout is defined by the probe descriptor; fields are little-endian.
- Event IDs are stable within a build.  The metadata table is exported to
  userland so the decoder does not hard-code layouts.

### Per-CPU rings

- Each CPU owns one 1-4 MiB ring (boot-configurable; default 1 MiB).
- A single producer (the CPU itself) reserves space, writes the header and
  payload, then publishes a release-store head.  A consumer reads from the
  tail.  No global lock is taken.
- Events that do not fit, or that arrive while the ring is being read, are
  dropped and counted.  A sequence number or per-CPU generation lets the
  consumer detect overwritten records.
- NMI/#MC paths either skip tracing or use a small nested emergency buffer.
  The first implementation skips them.
- Timestamps: `rdtsc`/`rdtscp` on x86_64 (with an `lfence` where ordering is
  needed) and `rdtime` on RISC-V, converted to nanoseconds.  Each CPU has a
  monotonic offset; the consumer sorts merged events by timestamp.

### Compatibility mode

The existing protocol events keep their IDs and text format:

```text
TRACE 1 <slot> <generation> <mask>     # SD_PUBLISH
TRACE 2 <slot> <hart> <generation>     # SD_ACK
TRACE 3 <slot> <generation> 0          # SD_DONE
TRACE 10 <task> <deadline> 0           # TM_ARM
TRACE 11 <task> <deadline> <now>       # TM_EXPIRE
TRACE 12 <task> <deadline> 0           # TM_CANCEL
```

`trace::dump()` remains available for `canq.trace` and `scripts/trace-smoke.py`.
New probes use binary events; they are not required to print text.

## Providers and probes

Initial provider set:

| Provider | Probes | Arguments / purpose |
| --- | --- | --- |
| `sched` | `switch`, `wakeup`, `enqueue`, `migrate`, `pi_boost` | prev/next tid, prio, cpu; wake-to-run latency |
| `irq` | `enter`, `exit`, `timer`, `ipi` | vector, duration; IRQ-off duration |
| `syscall` | `enter`, `exit` | nr, args (optional), ret, duration |
| `mm` | `fault`, `cow`, `fork`, `mmap`, `munmap`, `mprotect` | pid, va, pa, flags, duration |
| `paging` | `shootdown_begin`, `shootdown_end`, `invlpg` | va, pcid/asid, target mask, wait time |
| `sync` | `contend`, `acquire`, `release`, `turnstile` | lock id, owner, waiter, prio; PI events |
| `timer` | `arm`, `expire`, `cancel` | deadline, now; existing IDs |
| `input` | `irq`, `event`, `deliver` | device, code, value, latency |
| `futex` | `wait`, `wake`, `pi` | uaddr, tid |
| `profile` | `tick` | PC, stack sample |

The existing `SD_*` and `TM_*` events keep their current IDs and are owned by
the `paging` and `timer` providers.  New IDs are allocated in ranges:

| Range | Owner |
| --- | --- |
| 1-63 | Protocol validation and existing events |
| 64-127 | Scheduler and IRQ |
| 128-191 | MM and paging |
| 192-255 | Syscall, sync, timer, input, futex |
| 256+ | Extended probes (`u16` ID space) |

## Control interface

Tracing is controlled from userland, never from probe context.

Boot options:

- `canq.trace` — existing compatibility mode: enable the protocol ring and
  print the text dump at the end of the self-test.
- `canq.trace.buf=<KiB>` — per-CPU ring size.
- `canq.trace.probe=<provider:probe>` — enable a probe at boot (repeatable).

Runtime interface:

- `/proc/canq/trace` — text status: enabled probes, buffer sizes, per-CPU
  used/dropped counts.
- `/dev/canqtrace` — binary ring reader: `read`/`mmap` for events; `ioctl`
  for enable/disable, per-probe bitmap, buffer sizing and reset.
- Both are root-only by default.  A future unprivileged mode must sanitize
  kernel pointers and user data.

The implementation may start with a single character device and add procfs
status later; the ABI is not fixed until P1.

## Userland tooling

`canq trace` is the primary consumer:

```text
canq trace list
canq trace enable sched:* mm:cow paging:shootdown_*
canq trace run -- <command>
canq trace dump --format=text|json|perfetto
canq trace stat --probe=sched:switch --histogram
```

- Reads probe metadata, enables probes, consumes per-CPU rings and merges by
  timestamp.
- Exports JSON and Perfetto/Chrome tracing for timeline views.
- `canqtop` reports live latency histograms: IRQ-off, syscall, wake-to-run,
  COW, TLB shootdown and input.
- Symbolization uses the kernel symbol table first; user ELF symbols and
  USDT come later.

No compiler or expression parser runs in the kernel in the first version.

## Aggregations

High-rate probes should aggregate in the kernel rather than stream every
event:

- `count`, `sum`, `min`, `max`;
- log2 latency histograms (fixed buckets);
- per-probe, per-CPU and optionally per-pid counters;
- reset and read operations, with drop counters.

The userland consumer can also aggregate low-rate events.  The kernel-side
form is required for `profile` samples and scheduler/syscall events.

## Filters and predicates

Phase 1 uses declarative filters:

- probe name/provider;
- pid/tid (when available);
- CPU;
- minimum latency threshold;
- sample every N events.

Phase 2 may add a small safe VM for predicates and actions, inspired by
DTrace's safety model:

- no loops or backward jumps;
- bounded scratch memory;
- no allocation, blocking calls or syscalls;
- read-only access to probe arguments and a few kernel fields;
- no arbitrary kernel memory writes;
- a bounded output action (`trace`, `printf`-like, aggregation update).

Speculation (buffer until a commit condition) is a later optional feature.

## Sampling and stack traces

The `profile` provider samples at 100 Hz or 1 kHz:

- record the interrupted PC and a bounded frame-pointer stack;
- kernel stacks first; user stacks later with fault-safe reads;
- symbolize offline with the kernel symbol table and user ELF files;
- export to flame graphs/Perfetto.

Sampling is preferred over per-event probes for high-frequency code paths.
The sampling rate and stack depth must be boot-configurable; the default
should not perturb interactive latency.

## Safety and reentrancy

- Probe code runs with interrupts disabled on the local CPU; it must be
  short and bounded.
- A per-CPU `in_trace` guard prevents recursion when the tracer itself
  faults or takes a traced lock.
- Probes must not allocate, sleep, take a blocking lock, fault on user memory
  or call into the scheduler.
- Ring memory is allocated or reserved at boot; it never grows in probe
  context.
- A full ring drops events; the drop count is part of the ABI and is checked
  by tests.
- NMI/#MC and machine-check contexts are excluded initially.  If they are
  traced later, they need a separate emergency buffer and no normal ring
  access.
- Trace buffers can contain kernel pointers and user data.  Access is
  root-only; exported data must be treated as sensitive.

## Overhead

- Disabled probes should cost one predictable branch and no memory traffic.
  Measure this with a tight loop and publish the result.
- Enabled simple events should stay in the low-hundreds-of-nanoseconds
  range or better on the target CPU; latency histograms should include the
  tracing overhead itself.
- High-frequency probes use sampling or kernel-side aggregation.
- Every ring reports dropped events; `trace-smoke` requires zero drops in
  the validated window.
- Compare a workload with tracing off, on and aggregated; tracing must not
  become the dominant latency source.

## Low-latency metrics

The framework exists to measure and protect interactive latency:

| Metric | Probes | Reported |
| --- | --- | --- |
| IRQ-off duration | `irq:enter`/`irq:exit` (or lock wrappers) | max, p99, histogram |
| Syscall latency | `syscall:enter`/`exit` | per-number p50/p99/max |
| Wake-to-run | `sched:wakeup`/`switch` | max, p99 |
| COW/fork/mmap | `mm:*` | per-operation max/p99 |
| TLB shootdown | `paging:shootdown_*` | wait time, target count |
| Input-to-X | `input:*` + later user probes | kernel-side IRQ→evdev, end-to-end with USDT |
| Lock contention/PI | `sync:*` | wait time, boosts |
| Timer wake | `timer:arm`/`expire` | lateness |

These metrics should gate low-latency changes: per-mm locks, PCID/INVPCID,
one-shot timers, shared-mm `vfork` and scheduler preemption points.

## RISC-V and x86_64

The event format, probe registry and userland decoder are arch-neutral.
Architecture-specific pieces are:

- timestamp source (`rdtime` vs `rdtsc`/`rdtscp`);
- per-CPU identification and interrupt state;
- stack unwinding (frame pointers first);
- symbol tables;
- NMI/#MC handling on x86_64.

The existing RISC-V `canq.trace` text mode and `trace-smoke` remain working
during the transition.

## Implementation phases

### P0: framework

- Replace the global ring with per-CPU binary rings and drop counters.
- Add `EventHeader`, timestamp conversion, probe descriptors and the static
  tracepoint macro.
- Add runtime enable/disable and a minimal `canq trace` decoder.
- Keep `canq.trace` text compatibility and `scripts/trace-smoke.py` green.

### P1: probes and aggregations

- Add scheduler, IRQ, syscall, MM, paging, timer and input probes.
- Add count/sum/min/max and log2 histograms; add `canqtop` latency output.
- Add `/proc/canq/trace` status and JSON/Perfetto export.

### P2: sampling and stacks

- Add the `profile` provider, kernel stack unwinding and symbolization.
- Add flame graph/Perfetto output and declarative filters.

### P3: optional

- Small safe predicate/action VM.
- USDT and user stacks.
- Speculation.
- Dynamic probes only if static probes prove insufficient.

## Validation

- Unit tests for ring reserve/commit, wrap, full-ring drop and per-CPU
  sequence numbers.
- A binary trace smoke that enables probes, runs the scheduler/syscall/MM
  tests and verifies:
  - timestamps are monotonic per CPU;
  - no event is lost in the validated window;
  - probe IDs and payload lengths match the descriptor table;
  - no recursion guard trips;
  - merged ordering agrees with the existing text trace for `SD_*`/`TM_*`.
- The existing `make trace`/`trace-smoke` must keep passing.
- Measure and publish disabled/enabled overhead and low-latency histograms.

## Compatibility with the current trace

- Do not renumber `SD_PUBLISH`, `SD_ACK`, `SD_DONE`, `TM_ARM`, `TM_EXPIRE`
  or `TM_CANCEL`; `scripts/trace-smoke.py` depends on them.
- Keep `trace::dump()` and the `TRACE ...` lines for `canq.trace` until the
  host validator is migrated.
- New binary probes start above the compatibility range and do not change
  the text format.
- The existing event ring's 32768-entry capacity is replaced by per-CPU
  buffers; the compatibility dump may use a single merged view or a synthetic
  text stream.

## Open questions

- Default per-CPU buffer size and whether it is static or allocated from the
  frame allocator.
- Character device versus procfs for the binary ring; ioctl ABI.
- Filter language scope and when to introduce the safe VM.
- Sampling rate and stack depth defaults.
- Whether kernel stacks are frame-pointer or ORC-unwound on x86_64.
- USDT/user-stack support for Xorg/XFCE.
- Whether dynamic `fbt`/kprobes are ever worth the risk.

## References

- Solaris DTrace: providers, probes, aggregations, speculation and the
  safety model.
- Linux tracepoints, ftrace and perf: static probe metadata, per-CPU rings
  and tracefs-style control.
- `scripts/trace-smoke.py` and `specs/TlbShootdown.tla`/`Timer.tla`: the
  existing event ordering invariants that the new framework must preserve.
