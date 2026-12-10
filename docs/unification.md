# Unifying the RISC-V and x86_64 kernels

The repository currently contains two independent kernel crates:

| | root `src/` | `x86_64/` |
|---|---|---|
| binary | `canq` | `canq-x86` |
| architecture | RISC-V 64, QEMU `virt` | x86_64 long mode, Limine/QEMU `q35` |
| scheduler | per-CPU priority runqueues, work stealing | global per-priority FIFO buckets |
| PI | turnstiles + `FUTEX_LOCK_PI` | first PI futex port, bucket-aware |
| MM | Sv39, VMAs, COW, TLB shootdown | 4-level paging, VMAs, COW, TLB shootdown |
| userland | full Linux ABI, VFS, signals, IPC | desktop-oriented Linux subset |
| tests | `./check.sh`, Kani/Loom/fuzz | `x86_64/check.sh`, XFCE/fuzz |

They are **not one kernel with two backends today**.  The long-term target is
one source tree with:

```text
common/        pure protocol and data-structure code
kernel-core/   scheduler, MM, VFS, syscall layer (architecture-independent)
arch/riscv64   boot, trap entry, page-table primitives, timer/IPI, devices
arch/x86_64    boot, IDT/GDT, paging primitives, LAPIC/IOAPIC, devices
```

## What is already shared

- TLA+ models in `specs/` are repository-wide and now cover both priority
  buckets (`PriorityQueue.tla`) and PI futex donation/handoff (`FutexPi.tla`).
- `common/` now holds the priority levels and `MAX_PI_CHAIN`; both kernels
  depend on it instead of keeping private copies.
- The two ports deliberately use the same Linux futex ABI (`FUTEX_LOCK_PI`,
  `FUTEX_UNLOCK_PI`, `FUTEX_TRYLOCK_PI`) and the same priority semantics:
  higher effective priority runs first, FIFO within a priority, a boosted
  queued owner moves to its new bucket.

## Staged plan

### Stage 1: shared protocol core (current)

- Move pure, testable pieces into `common/`:
  - priority levels/chain bound (done);
  - Linux futex opcodes and word masks;
  - lexical path normalization (the x86 `ls .` bug was fixed here);
  - initramfs parsing, ELF header checks and other pure helpers.
- Keep boot, traps, page tables and drivers in the arch trees.

### Stage 2: one scheduler model

- Use the root kernel's per-CPU priority runqueue and turnstile PI as the
  semantic reference.  The x86 global bucket queue is a useful stage-1
  implementation, but per-CPU queues avoid scanning pinned-away tasks and
  make cross-CPU PI wakeups cheaper.
- Extract the scheduler state machine behind a small interface:
  `enqueue`, `dequeue`, `block`, `wake`, `raise_priority`, `switch`.
- Keep `Task` layout arch-specific at first; share the algorithms, not the
  intrusive links.
- Require both kernels to pass the same scheduler/PI self-tests and TLA
  models before changing the queue layout again.

### Stage 3: shared address-space core

- Put VMA lookup, COW refcount rules, fork-copy and TLB-shootdown sequencing
  in `kernel-core`; parameterize page-table walk/map/unmap/protect.
- Keep Sv39 and 4-level x86 page-table primitives in their arch crates.
- The existing `CowConcurrent.tla`, `MmFutexTlb.tla` and `SwitchHandoff.tla`
  remain the gate for this move.

### Stage 4: shared syscall/VFS/process layer

- The root kernel is the feature reference: VFS mounts, signals, IPC, PTYs,
  init, and the Linux ABI.
- Port the x86 syscall dispatcher to the shared interfaces incrementally,
  keeping the XFCE image and its smoke test green after each step.
- Share the path normalization and descriptor-table algorithms first; file
  systems and device backends remain arch- or platform-specific.

### Stage 5: drivers and boot

- Define arch traits for console, timer, IPI, interrupt controller, block and
  input devices.
- Keep `arch/riscv64` and `arch/x86_64` boot paths; only the interfaces are
  shared.
- A single build should produce both images from the same core sources.

## Invariants for the migration

1. No stage lands without the existing RISC-V `make check` and the x86
   boot/XFCE checks passing.
2. Concurrency protocols are modelled before they are changed
   (`PriorityQueue`, `FutexPi`, `FutexWake`, `MmFutexTlb`, `SwitchHandoff`).
3. The x86 desktop demo stays runnable while the shared core is extracted.
4. `common/` remains `no_std` and has no architecture dependencies.
5. Shared code is moved only after a behavior-preserving test exists; do not
   rewrite both copies at once.

## Near-term work after this document

- Extend the PI chain model (`PiChain.tla`) to cover the x86 multi-hop
  propagation and add a runtime nested-PI test.
- Move futex opcode/word-mask constants and path normalization into
  `common/`.
- Then start Stage 2 with the scheduler interface, not with a big-bang merge.
