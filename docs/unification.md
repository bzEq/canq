# Unifying the RISC-V and x86_64 kernels

The repository contains two kernel crates in one Cargo workspace (root
`Cargo.toml`), sharing the `common` data-structure crate and the
`kernel_core` policy crate layered above it:

| | `arch/riscv64/src/` | `arch/x86_64/` |
|---|---|---|
| binary | `canq` | `canq-x86` |
| architecture | RISC-V 64, QEMU `virt` | x86_64 long mode, Limine/QEMU `q35` |
| scheduler | shared per-priority FIFO buckets, per-task affinity | shared per-priority FIFO buckets |
| PI | turnstiles + `FUTEX_LOCK_PI` | PI futex table now backed by turnstiles |
| Task | `enum Task { Idle, Normal }` | `enum Task { Idle, Normal }` |
| MM | Sv39, VMAs, COW, TLB shootdown | 4-level paging, VMAs, COW, TLB shootdown |
| userland | full Linux ABI, VFS, signals, IPC | desktop-oriented Linux subset |
| tests | `./check.sh`, Kani/Loom/fuzz | `arch/x86_64/check.sh`, XFCE/fuzz |

They are **not one kernel with two backends today**.  The long-term target is
one source tree with:

```text
common/        pure protocol and data-structure code
kernel_core/   scheduler, MM, VFS, syscall layer (architecture-independent)
arch/riscv64   boot, trap entry, page-table primitives, timer/IPI, devices
arch/x86_64    boot, IDT/GDT, paging primitives, LAPIC/IOAPIC, devices
```

## Non-negotiable target

1. **PI is turnstile-based everywhere.**  A turnstile owns the owner and an
   intrusive priority/FIFO waiter list.  There is no separate PI waiter pool
   and no per-futex fixed waiter array.
2. **One global priority ready queue.**  CPUs keep only a current task and an
   idle context; RISC-V's per-CPU runqueues and work stealing are retired.
3. **`Task` is an enum.**  Idle contexts are a separate variant and can never
   be enqueued as runnable tasks.

The first two PI implementations deliberately differed.  The merged design
keeps the RISC-V turnstile semantics (owner, donation, handoff, `owned` /
`waiting_on`, Loom model) and the x86 PI semantics (`EOWNERDEAD`,
`OWNER_DIED`, `WAITERS`, `FUTEX_LOCK_PI2`, PI requeue, robust list, shared
key).  Because `Task` is an enum, the merged turnstile interface will use
generation-tagged `TaskRef` handles rather than raw intrusive `Task`
pointers; the current x86 binding still uses task-slot indices internally.

## Better-side choices

| Area | Better side | Merged result |
|---|---|---|
| Global priority queue | x86 | per-priority FIFO buckets, `on_cpu` handoff |
| `Task` enum | x86 | `Idle` is not runnable; `Normal` carries scheduler state |
| Task lifetime | RISC-V | reference count + generation-tagged slot reuse |
| Task reaping model | x86 | `TaskReap` + `GroupExit` + `SwitchHandoff` |
| Turnstile structure | RISC-V | owner/donation/handoff, intrusive waiters, Loom model |
| PI table engine | both | `kernel_core::pi::PiTable` + per-arch `PiQueue` binding |
| PI semantics | x86 | `EOWNERDEAD`, `WAITERS`, PI2, requeue, robust list, shared key |
| PI timeout | both | timed PI wait in the turnstile engine (`LOCK_PI2` on x86) |
| normal futex wake | x86 | immediate block/wake, `WAITERS`, bitsets |
| normal futex timeout/requeue | both | timed waits and `REQUEUE`/`CMP_REQUEUE` |
| robust list | x86 | set/get + exit walk |
| shared futex key | x86 | physical page + offset; private key root+VA |
| VMA/COW core | RISC-V | shared algorithm, arch paging backend |
| Linux ABI/VFS/signals/IPC | RISC-V | full ABI is the unified syscall layer |
| desktop/platform drivers | x86 | kept in `arch/x86_64` |
| exact-code proofs | RISC-V | Loom refcount/turnstile/shootdown |

## What is already shared

- `kernel_core/src/futex.rs`: Linux futex opcodes, flags, word masks, shared/
  private `Key`, waiter ordering and the bounded `Visited` set.
- `kernel_core/src/turnstile.rs`: the architecture-independent turnstile queue
  and PI chain ordering.
- `kernel_core/src/pi.rs`: the bounded PI table used by both kernels (lookup,
  allocation/eviction, owner lifetime transfer, waiter access, root
  teardown).  Each kernel supplies only a `PiQueue` binding.
- `common/src/buddy.rs`: the production buddy physical frame allocator
  with per-order free lists, split/merge and a flat free-block bitset.
  `common/src/frame_alloc.rs` keeps the bitmap allocator as the Kani/host
  reference and supplies the shared `PhysFrame`/`FrameError` types.  Each
  kernel keeps its memory-map setup and stack policy in `frames.rs`.
- `common/src/slab.rs`: the size-class slab allocator (allocation, free
  lists, chunk growth and stats).  Chunks are 64 KiB data pages in 2 MiB
  segments from `common/src/segment.rs`, whose metadata page owns the chunk
  headers.  Each kernel binds the slab as the `alloc` crate `GlobalAlloc`,
  so both kernels share the `Box`/`Vec`/`String` implementation.  Empty
  chunks return their pages and empty segments return their frames;
  fallback allocations above 64 KiB cache whole chunks and `trim()` releases
  them.  Chunks that do not fit the 31 data pages of one segment are backed
  by VMALLOC (`arch/riscv64/src/vmalloc.rs` on RISC-V, `arch/x86_64/src/vmalloc.rs`), which
  maps arbitrary physical frames into a contiguous virtual range and keeps
  a metadata page below the data.  A fragmented buddy allocator can also
  fall back to a virtual 2 MiB segment.  Freed VMALLOC ranges are quarantined
  until a scheduler/idle TLB flush, then returned to a coalescing VA free
  list; empty level-0 page tables are pruned.  The slab core also provides
  `try_alloc` so `GlobalAlloc` can return null on memory pressure instead of
  panicking.  Physical frames are cached per CPU (32 entries, batch refill);
  idle context drains those caches, trims the slab and, below a 32 MiB
  critical reserve, applies a shared largest-RSS OOM victim policy while
  protecting PID 1.
- `common/src/frame_refs.rs`: the COW frame reference table.  Sharing,
  concurrent release and the single last-release transition are one atomic
  implementation; each kernel only supplies its physical base and allocator
  lock.
- `common/src/fork_copy.rs`: the per-page fork-copy sequence.  The shared
  loop walks the source range, asks the architecture to prepare a page,
  installs the child leaf, and releases the extra frame reference if that
  install fails.  Sv39 walks every present user leaf (including `brk` pages
  outside the VMA table); x86 iterates VMAs.  Each arch keeps only its
  walk/protect/map primitives.
- `common/src/shootdown.rs`: the shootdown request slot, seqlock
  publication, per-CPU acknowledgement and completion rule.  RISC-V paging
  and the x86 TLB path both publish into this slot; each arch keeps its IPI
  delivery and local `sfence.vma`/`invlpg`.
- `common/src/cpio.rs`: the newc archive cursor.  Header validation,
  name/data bounds, four-byte alignment and trailer handling are shared by
  the x86 initramfs lookup and the RISC-V VFS index/scan paths.
- `kernel_core/src/syscall.rs`: the shared Linux syscall vocabulary and VFS
  handler bodies.  Error numbers, open flags, `AT_*`, `F_*`/`FD_CLOEXEC`,
  `O_*`, close-range flags and `lseek` whence values live in one place.
  Validation helpers cover open flags, access modes, `dup3` flags,
  close-range bounds and seek-offset arithmetic.  The shared `read_fd`,
  `write_fd`, `pread_fd`, `pwrite_fd`, `lseek_fd`, `fstat_fd`,
  `write_stat` and `getdents64` bodies run over the descriptor traits in
  `kernel_core::vfs`, so chunked user copies, `EAGAIN` retry policy, short reads,
  directory rewind and short-buffer handling exist once.  Native syscall
  numbers remain per architecture because the RISC-V generic ABI and the
  x86_64 legacy ABI disagree.
- `kernel_core::syscall::FdControlOps` and its handlers own descriptor lifecycle
  policy: `fcntl` duplication/flags/seals, `dup`, `dup2`, `dup3`,
  `close`, `close_range` and the generic `FIONBIO` ioctl.  RISC-V
  `RiscvFds` and x86 `X86Fds` adapt these to their descriptor tables and
  object-release rules, so `F_DUPFD*` clears/sets `FD_CLOEXEC`, `dup2`
  clears it on a replacement target, and x86 no longer loses nonblock or
  close-on-exec flags during `dup3`.
- `kernel_core/src/fd.rs`: descriptor-slot policy.  Both kernels implement the
  `Slot` trait for their payload and use the same lowest-free search,
  install, duplicate, replace and close rules.  Locking and object release
  stay with the kernel that owns the descriptor payload.
- `kernel_core/src/poll.rs`: `pollfd` layout, `POLL*` bits, `fd_set` encoding,
  the translation between `select` interest sets and `poll` readiness, and
  the shared `poll_scan`/`select_pollfds`/`collect_select_results` array
  helpers.  RISC-V `pselect6`/`ppoll` and x86 `select`/`poll` use this ABI
  and scan policy.
- `kernel_core/src/vfs.rs`: the path-component walk, directory-entry encoding and
  open VFS object traits.  Filesystems provide exact lookup,
  directory/symlink predicates and readlink; the shared resolver handles
  `.`/`..`, intermediate and final symlinks, the depth bound and the
  canonical path.  `FdOps` and `UserMemory` abstract a kernel's open
  descriptor table for the shared syscall handlers, while `StatLayout`
  keeps the native x86_64/riscv64 `struct stat` field layout local and
  `DirRecord` feeds the shared `getdents64` encoder.  `validate_open_node`
  and `open_flags_valid` own the common directory/read-only open policy.
  `NodeStat` is the common metadata shape; `MountTable` provides
  longest-prefix mount lookup.  RISC-V implements the traits over its
  `FdKind` table and x86 over `FileDesc`, keeping mounts, the writable
  overlay, device dispatch, blocking waits and object release behind the
  per-kernel adapters.
- `kernel_core/src/eventfd.rs`: the eventfd counter/semaphore state machine,
  overflow checks, 8-byte native read/write conversion and poll readiness.
  RISC-V `eventfd.rs` and x86 `event.rs` keep their fixed tables, reference
  counts, nonblock flags and wakeups around this object.
- `kernel_core/src/timerfd.rs`: the timerfd arm/disarm, absolute/relative and
  periodic expiry state machine, `itimerspec` codec, poll readiness and
  periodic tick marker.  Each kernel supplies its clock source and wakeups.
- `kernel_core/src/signalfd.rs`: sanitized signalfd mask state and
  lowest-pending-signal selection shared by both ports; pending-signal
  storage and atomic consumption stay with each kernel's task/process table.
- `kernel_core/src/epoll.rs`: the fixed-size epoll interest table (`ADD`/`MOD`/
  `DEL`, duplicate/table-full checks and close cleanup).  Readiness probes
  and native `epoll_event` record layouts remain per architecture.
- `common/src/ring.rs`: the fixed-capacity byte ring used by RISC-V pipes
  and AF_UNIX endpoints and by x86 AF_UNIX sockets/pipes.  Allocation,
  reference counts, binding and wakeup policy stay local.
- `kernel_core/src/unix_socket.rs`: the AF_UNIX endpoint core embedded in both
  kernels' socket tables as `UnixSocket<CAP>`.  It owns socket-kind parsing,
  bind/listen/connect/accept state validation, path matching, shutdown flags,
  stream ring send/recv with peer-close EOF, and poll readiness.  RISC-V
  keeps its reference counts, SCM_RIGHTS and datagram packet queues; x86
  keeps its fd-owned lifetime, pid-tagged backlog, passcred state and
  socketpair-backed pipes.
- `kernel_core/src/memfs.rs`: the shared in-memory file/overlay table core.
  `MemNode<PATH_MAX>` carries used/kind/path/size/inode/link metadata;
  `MemEntry` embeds it in each kernel's table entry.  Lookup, parent and
  immediate-child path rules, directory predicates, create/mkdir validation,
  hard-link/unlink/rename table updates, and file read/write/truncate data
  arithmetic (with reject-vs-clamp capacity policy) live here.  RISC-V keeps
  fixed data slots, `/persist` serialization, memfd seals and mmap backing;
  x86 keeps the static initramfs table, lazy block arena, device dispatch and
  `/persist` record format.
- `kernel_core/src/vma.rs`: the sorted VMA table, lookup/coverage tests,
  first-fit gap search, coalescing insertion and range removal/splitting.
  Both kernels now store their region type in this table; only the region
  representation (page count plus `PteFlags` on RISC-V, byte bounds plus
  `PROT_*` on x86) remains local.
- `common/src/task_ref.rs` and `common/src/generation.rs`: generation-tagged
  task-slot handles and the shared slot-generation table used by both kernels.
- `kernel_core/src/reap.rs`: the shared reap/free predicates for final switch-out
  and deferred zero-reference reclamation.
- `kernel_core/src/runqueue.rs`: the per-priority FIFO ready-queue core shared by
  both schedulers.  RISC-V and x86 keep only their affinity/on-CPU eligibility
  checks and context-switch machinery.
- `kernel_core/src/process.rs`: process state, exit/stop/continue transitions,
  `wait4` candidate classification and Linux wait-status encoding.  x86's
  table and RISC-V's `arch/riscv64/src/proc.rs` both embed `ProcessCore`; both wait loops
  use `WaitAction`.
- `common/src/child_table.rs`: the parent/child slot table and free-slot
  allocator used by the RISC-V scheduler and `wait`.
- `common/src/trap.rs`: the semantic trap/syscall frame contract.  Assembly
  still builds the native RISC-V `TrapFrame` or x86 `SyscallFrame`/interrupt
  register block, but shared code reads user mode, PC/SP, syscall number and
  arguments, fault address and the return register through `TrapContext` /
  `SyscallFrame`.  `complete_syscall` owns the return-value plus PC-advance
  protocol (a no-op advance on x86, `sepc += 4` on RISC-V), and `restart`
  leaves the frame untouched for `ERESTARTSYS` handling.
- `common/src/cpu.rs`: `CpuOps` for local-CPU policy: interrupt save/restore,
  current CPU, halt/wait, TLB invalidation and reschedule IPIs.  `IrqGuard`
  and `without_interrupts` are shared, and both ports run the same boot-time
  contract self-test.  RISC-V's `RiscvCpu` and x86's `X86Cpu` are only
  register-encoding adapters.
- `common/src/boot.rs`: the canonical boot phases
  (`early -> memory -> paging -> irq -> smp -> devices -> scheduler`),
  portable `BootInfo` validation and the `BootOps` runner.  RISC-V's
  `rust_main` and x86's `kmain` are now thin wrappers; each architecture
  implements the phase callbacks, including its own firmware handoff,
  page-table construction and device probing.  Secondary CPUs are started in
  `smp` but do not run user tasks until `devices` has completed, so device
  discovery still runs single-threaded on the boot CPU.
- `common/src/priority.rs`: priority levels and the legacy chain bound.
- `common/src/path.rs`: lexical path normalization.
- x86 PI futexes now use turnstiles (`arch/x86_64/src/turnstile.rs` binds the
  shared queue to task slots); the fixed `[PiWaiter; 1024]` pool is gone.
- RISC-V reports `EOWNERDEAD`, accepts `FUTEX_LOCK_PI2`, records
  uncontended PI owners so exit can publish `OWNER_DIED`, and implements
  `SYS_SET_ROBUST_LIST` / `SYS_GET_ROBUST_LIST` plus the exit walk.
- RISC-V PI chains use the shared `Visited` set bounded by `MAX_TASKS`;
  the PI table is 512 entries, matching x86.

## Staged plan

### Phase 0: freeze the baseline (done)

- Commit the x86 turnstile PI refactor and the RISC-V/Linux baseline.
- Keep the existing `check.sh` and XFCE gates green.

### Phase 1: shared futex ABI and turnstile algorithm (done)

- Move opcodes, word masks, key equality, waiter ordering and the visited
  set into `common/`.
- Move the turnstile queue algorithm into `common/`; x86 binds it to task
  slots while keeping its PI probes green.

### Phase 2: enum Task + global priority queue (done)

- x86 is already the reference: `enum Task`, per-priority global buckets,
  `on_cpu` / `PREV_TASK` handoff.
- RISC-V now uses `enum Task { Idle(TaskData), Normal(TaskData) }` with a
  `Deref` view so existing field accesses stay readable.  The enum payload
  means `__switch_to` receives pointers to the saved `sp` slots rather than
  `Task` pointers.
- RISC-V's per-CPU runqueues and work stealing are retired.  A single
  `GLOBAL_RQ` serves every hart; `spawn_on` pins a task with an `affinity`
  field, while `spawn_on_stealable` leaves it unpinned.  The outgoing task
  crosses the assembly switch in `Cpu.prev_task`.
- Task handles are generation-tagged in both kernels.  `common::task_ref`
  carries `(slot, generation)`; `common::generation::GenerationTable` supplies
  the counter.  RISC-V assigns a generation on registration and bumps it on
  unregister; turnstile waiter links store `TaskRef`, owner references carry a
  generation that is checked on every PI read, and `find_task_ref` /
  `resolve_task_ref` make lookup generation-safe.  x86 uses the same table for
  its scheduler slots and turnstile bindings.
- `kernel_core::runqueue::PriorityQueue` is the shared per-priority FIFO bucket
  core.  One bucket exists per priority; enqueue, unlink and highest-bucket
  selection are shared.  Both kernels keep their architecture-specific
  per-CPU affinity/on-CPU eligibility pass and link storage, but they no
  longer implement separate bucket algorithms.  RISC-V queue entries are
  generation-tagged `TaskRef`s, matching x86.
- RISC-V now has a real process table (`arch/riscv64/src/proc.rs`) built on
  `kernel_core::process::ProcessCore`.  It owns pid, parent/child links, process
  group/session, signal dispositions, the address-space snapshot and the
  exit/wait status.  Threads keep only per-thread state; a process becomes a
  zombie when its last task switches away.  Both kernels therefore have a
  process table and a per-priority task-slot runqueue.
- Retire `WorkStealing.tla` as the scheduler model; use
  `PriorityQueue.tla` / `GlobalQueue.tla` plus `SwitchHandoff.tla`.
- Gate: RISC-V `check.sh`, x86 `check.sh`/XFCE, `make tlc`.

### Phase 3: one turnstile PI engine

- Both kernels now own a `kernel_core::pi::PiTable`; only the user-word protocol
  and the `PiQueue` external handle (raw task pointer vs. slot index) stay per
  architecture.  Shared turnstile waiter links are generation-tagged
  `TaskRef`s on both sides.
- Run both kernels' PI futexes through `kernel_core::turnstile`.
- Port x86's `EOWNERDEAD`/`WAITERS`/PI2/requeue/robust/shared-key
  semantics onto the shared engine; keep RISC-V's PI timeout.
- RISC-V now keys shared PI/normal futexes by physical page plus offset and
  implements `WAIT_REQUEUE_PI`/`CMP_REQUEUE_PI`; the waiter performs the PI
  lock when it consumes the requeue target, so the PI table lock ordering is
  unchanged.
- Gate: `PiDeath`, `PiRequeue`, `RobustList`, `PiPool`, `PiKey`,
  `FutexPi` and the Loom turnstile model; x86 PI probes and RISC-V IPC test.

### Phase 4: task reclamation and process tables (done)

- `kernel_core::reap` now owns the rules both schedulers apply: a task is reapable
  only after exit, off-CPU, on the CPU that performed the final switch, with a
  still-valid generation; deferred records are freed only at zero references
  and after every online CPU has passed their free epoch.  RISC-V keeps its
  refcount/epoch free list and x86 keeps its per-CPU reap inventory, but both
  call the same predicates.
- `common::child_table` now owns the parent/child slot table used by the
  RISC-V wait/reaper path.  `kernel_core::process` owns the process record
  (`ProcessCore`), exit/stop/continue transitions, wait candidate
  classification and wait-status encoding.  x86's process table and
  RISC-V's `arch/riscv64/src/proc.rs` both embed `ProcessCore`; RISC-V keeps only task
  state (tid, stack, FPU, masks) in `TaskData`.
- Gate: `TaskReap`, `GroupExit`, `SwitchHandoff`, Loom refcount, runtime
  reaping checks.

### Phase 5: normal futex parity

- x86 normal futexes now honour relative (`FUTEX_WAIT`) and absolute
  (`FUTEX_WAIT_BITSET`) timeouts through the timer sweep; a wake and a
  deadline race on the futex table entry, so exactly one outcome wins.
  `FutexWake.tla` models the timeout transition.
- RISC-V normal futexes now implement `WAIT_BITSET`/`WAKE_BITSET` filtering;
  zero bitsets are rejected.  For normal (non-PI) futexes `FUTEX_WAITERS` is
  a userspace-owned protocol bit, matching Linux; the kernel does not modify
  the word.  x86's kernel-side setting is a desktop compatibility shim and
  is left for the shared engine extraction.
- x86 `FUTEX_LOCK_PI2` now takes a relative timeout; `FUTEX_LOCK_PI`
  ignores the argument as Linux does.  UNLOCK_PI reserves the handoff target
  under the PI lock before writing the word, so a timeout that races the
  handoff either claims ownership or leaves the queue safely
  (`PiTimeout.tla`).
- Gate: `FutexWake`, `PiTimeout`, `MmFutexTlb`; musl pthread/condvar
  tests.

### Phase 6: shared address-space core

- The bitmap physical frame allocator (`common::frame_alloc`) is shared.
- The sorted VMA table (`kernel_core::vma`) is shared: lookup, coverage,
  first-fit gap search, coalescing insertion and range removal/splitting
  now have one implementation used by both kernels.  Region storage stays
  architecture-specific.
- The COW frame reference table (`common::frame_refs`) is shared: both
  kernels use the same share/release CAS loop and the same exactly-one
  last-release rule.
- The per-page fork-copy sequence (`common::fork_copy`) is shared: page
  order, child installation and failed-map rollback are common; each arch
  supplies walk/protect/map adapters.
- The shootdown request/acknowledgement slot (`common::shootdown`) is
  shared by RISC-V paging and the x86 TLB path; Loom still compiles the same
  source.  Remaining architecture policy: RISC-V shoots down the parent's
  active mask after fork, while x86 fork still relies on the fault path for
  stale writable entries.
- Keep Sv39 and 4-level x86 paging primitives in the arch crates; use the
  x86 page-identity hook for shared futex keys.
- Gate: `CowConcurrent`, `AddressSpaceCopy`, `TlbShootdown`.

### Phase 7: shared syscall/VFS/process layer

- Use the root kernel as the feature reference: VFS mounts, signals, IPC,
  PTYs, init and the Linux ABI.
- The newc CPIO parser is shared (`common::cpio`); the x86 initramfs and the
  RISC-V VFS index/scan paths no longer carry separate header parsers.
- Path resolution is shared (`kernel_core::vfs`); RISC-V's mount-aware resolver
  and the x86 overlay resolver now use the same component/symlink walk.
- Directory enumeration is shared: both `getdents64` paths use the same
  `linux_dirent64` record and `d_type` encoding.
- Node metadata is shared through `NodeStat`; the native `struct stat`
  layouts stay architecture-specific.  `MountTable` drives every RISC-V
  mount (`/tmp`, `/run`, `/dev`, `/dev/shm`, `/dev/pts`, `/proc`,
  `/persist`, `/sys` and `/`) with longest-prefix lookup; `/dev` and `/`
  directory listings are generated from the same table.
- Signal policy is shared (`common::signal`): numbering, default
  dispositions, the unblockable SIGKILL/SIGSTOP mask, wait4 stop/continue
  status words and the 128-byte `signalfd_siginfo` encoding.  Both kernels
  sanitize `rt_sigprocmask` through the same helper.
- x86 now generates stop/continue events: SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU
  park the process, SIGCONT resumes it, SIGKILL still terminates a stopped
  process, and `wait4` reports `WUNTRACED`/`WCONTINUED` statuses.  wait4 no
  longer turns its own SIGCHLD/SIGCONT notification into `EINTR`.
- x86 `signalfd4` is implemented on the shared record encoder, integrates
  with poll/epoll readiness, fd duplication/CLOEXEC and close-on-last-ref.
- x86 process groups and sessions are real: `setpgid`, `getpgid`, `getsid`
  and `setsid` maintain per-process group/session ids, `kill(-pgid)` and
  `kill(0)` signal whole groups, and `TIOCSPGRP`/`TIOCGPGRP` drive the PTY
  foreground group.  A background read from a PTY slave now raises SIGTTIN.
- The x86 PTY line discipline interprets VINTR/VQUIT/VSUSP under ISIG and
  signals the foreground process group, echoing `^C`/`^\`/`^Z`.  The user
  test opens a real `/dev/ptmx` + `/dev/pts/N` pair, checks that Ctrl-C
  kills the foreground child, and checks that a background write under
  TOSTOP stops the writer with SIGTTOU.  `/dev/pts` is now a resolvable
  directory.
- x86 fd semantics cover `F_DUPFD`/`F_DUPFD_CLOEXEC` with a minimum fd,
  `pread64` without moving the file offset, `ftruncate` with zero-filled
  growth on overlay files, and `fchdir` from a directory descriptor.
- x86 also reports `sysinfo` memory/frame data and accepts the
  `epoll_pwait2` timespec timeout form.
- x86 pending signals are split by target: process-directed signals stay in
  the process table while `tkill`/`tgkill` queue on the named task.  Fatal,
  stop and continue dispositions still act on the whole thread group.  The
  user test signals a helper thread in another process and verifies the
  handler runs there.
- x86 delivers pending signals at syscall exit and from the 100 Hz LAPIC
  timer ISR, so a CPU-bound task with interrupts enabled runs its handler
  without another syscall.  User page faults now post SIGSEGV through the
  same signal frame path, and `wait4` reports the raw terminating signal
  instead of `128 + sig`, matching Linux.
- RISC-V now mirrors x86's process-table boundary: `arch/riscv64/src/proc.rs` owns
  pid/parent/child links, process groups and sessions, process-wide signal
  dispositions, the address-space snapshot and exit/wait state.  `wait4`
  reads zombies from the process table and reaps only after the status copy
  succeeds, so an EFAULT does not consume the child.
- Phase 7's syscall/signal/process gaps are closed; next is Phase 8
  (architecture traits for drivers and boot).
- Keep the XFCE image and smoke test green after each step.

### Phase 8: drivers and boot

- `common::arch` defines the shared device interfaces: `Console`, `Timer`,
  `Ipi`, `InterruptController`, `BlockDevice` and `InputDevice`, plus the
  architecture-neutral `InputEvent` record.  `BlockDevice` owns the
  byte-granularity read/write helpers (partial-sector read-modify-write),
  covered by host tests with a mock device.
- RISC-V adapters map the interfaces to UART0/PLIC/SBI timer and IPI,
  virtio-blk and virtio-input.  x86 adapters map them to COM1, the PIT,
  LAPIC IPIs, IOAPIC redirection masking, PS/2 input and a transitional
  `virtio-blk-pci` device (legacy I/O BAR, INTx completion).  Both boot
  paths print a `arch devices` summary through the shared `summarize`
  helper.
- x86 virtio-blk completes through the device's INTx line: the driver
  disables INTx on other functions sharing the q35 PIRQ, routes the line as
  level-triggered/active-low through the IOAPIC, and wakes the blocked
  request through the shared IRQ table.  Boot-time requests still poll.
- x86 now owns a real block store.  The virtio-blk driver reserves sector 0
  for a persistent boot counter, and `/persist` keeps small overlay files
  in a one-megabyte region serialized on every mutation.  `check.sh`
  attaches the same 8 MiB disk on repeated boots and requires both the
  kernel counter and a userland counter to advance, proving the data
  survives a reboot.
- `common::virtio` owns the legacy split-ring layout (descriptor, available
  and used ring offsets, descriptor writes, index publication) and the
  virtio-blk request/status encoding.  The RISC-V MMIO and x86 PCI drivers
  only program their transport and completion source.
- `common::irq` is the shared top-half registry: one handler per source,
  an enabled flag and a hit counter, with atomics so dispatch takes a single
  load.  RISC-V uses it for every PLIC source (console RX and virtio-blk),
  and x86 uses it for IOAPIC-routed keyboard and mouse vectors instead of
  hard-coded IDT match arms.  Both sides run a registration/dispatch/unregister
  self-test at boot, and the table has host tests.
- `make x86-check` runs the x86 boot/regression smoke, and
  `scripts/gate.sh` now includes it, so a gate run covers both kernels.
- The optional guest clang image (`CANQ_XFCE_CLANG=1`) exercised Linux ABI
  gaps that the desktop alone did not: `pwrite64`, `lseek` past EOF,
  writable `MAP_SHARED` overlay mappings, `execve` argument tables larger
  than a kernel stack frame, and clearing the FS base on `execve`.  The
  x86 demo now compiles and runs its pthread ping-pong sample with both
  `ld.lld` and `ld.bfd`.
- x86 normal `FUTEX_WAIT` still publishes `FUTEX_WAITERS` for owner-word
  futexes (robust/PI handoff), but leaves musl's value `2` untouched: it is
  both the regular-mutex contention marker and the per-waiter protocol word
  of musl's condvar, and Linux never writes it from the kernel.
- Trap and syscall entry are now described by `common::trap`: RISC-V's
  `TrapFrame` and x86's `SyscallFrame`/`InterruptTrap` implement
  `TrapContext` and `SyscallFrame`, syscall argument capture uses the shared
  `SyscallArgs`, and `complete_syscall` is the one return protocol.  The
  signal frames, `sret`/`iretq`/`sysret` and the assembly that builds the
  native register block stay architecture-specific.
- `common::cpu` now owns the local-CPU contract used by shared policy:
  interrupt save/restore and `IrqGuard`, current CPU, halt/wait, TLB flush
  and reschedule IPIs.  Both kernels expose only a zero-sized selector type
  (`RiscvCpu`, `X86Cpu`) and run the shared contract self-test at boot.
- `common::boot` owns the boot phase order and `BootInfo` validation.
  `rust_main` and `kmain` are thin wrappers around `boot::run`; the
  architecture-specific `BootOps` implementations still contain firmware
  parsing, page-table construction and device probing.  Secondary CPUs
  start in the `smp` phase but cannot run user tasks before `scheduler`, so
  device discovery remains single-threaded on the boot CPU.
- Keep `arch/riscv64` and `arch/x86_64` boot paths; a single build should
  produce both images from the same core sources.

### Phase 9: syscall/VFS/fd policy (done)

- `kernel_core::syscall` owns the Linux syscall ABI vocabulary that is identical
  on both ports: errno values, open flags, `AT_*`, `F_*`, `O_*`, close-range
  flags, `lseek` whence decoding and the small validation helpers used by
  `fcntl`, `dup3`, `close_range` and `lseek`.  It also owns the shared
  handler bodies for read, write, pread64/pwrite64, lseek, fstat/getdents64
  and the user-copy chunking/retry loops they need.
- `kernel_core::vfs` provides the object traits those handlers run over:
  `UserMemory` for user copies, `FdOps` for descriptor read/write/seek/stat
  and directory operations, `StatLayout` for native `struct stat` encoding,
  and `validate_open_node` for shared open policy.  RISC-V's `RiscvFds`
  adapter wraps `AddressSpace`/`FdKind`; x86's `X86Fds` adapter wraps the
  process table, initramfs overlay, devices, PTYs and event objects.  Both
  `read`/`write`/`pread64`/`pwrite64`/`lseek`/`fstat`/`newfstatat`/
  `getdents64`/`openat` handlers now call the shared bodies; mount/overlay
  backends, blocking waits, event dispatch and object release stay local.
- `kernel_core::fd` owns descriptor-slot policy.  RISC-V `FdKind` and x86
  `FileDesc` still hold architecture-specific payloads and object release
  rules, but the lowest-free search, install, duplicate, replace and close
  operations are shared.
- `kernel_core::poll` owns the `pollfd` layout, poll event bits, `fd_set`
  encoding and the `select`/`poll` readiness translation.  The readiness
  probes themselves (`AddressSpace::poll_fd` on RISC-V, `ready_mask` on x86)
  remain architecture-specific because the object set differs.
- `kernel_core::vfs::ResolveError::errno` supplies the one path-resolution error
  mapping.  The filesystem backend implementations (RISC-V mounts/tmpfs/
  devfs/procfs and the x86 initramfs overlay) are still separate, but plan
  their interface through the shared object traits.

### Phase 10: IPC/event objects (done)

- `kernel_core::eventfd`, `kernel_core::timerfd`, `kernel_core::signalfd` and
  `kernel_core::epoll` now own the object state machines and validation shared
  by both ports.  RISC-V `eventfd.rs`, `timerfd.rs`, `signalfd.rs`,
  `epoll.rs` and x86 `event.rs`/`net.rs` keep only fixed-table storage,
  reference/fd flags, clock/wait hooks and readiness probes.
- `common::ring::ByteRing` is the single byte-ring implementation behind
  RISC-V pipes and `unix_socket.rs` endpoints and x86 `net.rs` sockets
  (which also back x86 pipes).  Socket path binding, ancillary descriptors,
  accept queues and wakeup calls remain per architecture.
- x86 timerfd now shares the Linux `itimerspec` encoding, old-value return,
  disarm-on-zero and one-shot expiry count semantics with RISC-V; x86 epoll
  shares interest-table update/error rules and close cleanup.

### Phase 11: AF_UNIX socket core (done)

- `kernel_core::unix_socket` now defines the shared `SocketKind`, `SocketState`
  and `UnixSocket<CAP>` endpoint embedded by both ports.  Type validation,
  bind/listen/connect/accept transitions, path matching, shutdown flags,
  stream ring sends/reads with peer-close EOF and poll readiness are one
  implementation; `SocketTableEntry` lets the shared helpers split and
  borrow two entries in either kernel's table.
- RISC-V `arch/riscv64/src/unix_socket.rs` keeps its 256-slot table, per-object
  reference counts, datagram packet queue, `SCM_RIGHTS` control records and
  peer credentials above the shared endpoint.
- x86 `arch/x86_64/src/net.rs` keeps its 512-slot table, pid/diagnostic
  bookkeeping, passcred state and fd-owned lifetime; it now shares bind,
  listen, connect, accept, stream transfer, peer-close EOF and poll rules,
  and implements real `shutdown(how)` on the shared flags.  A full peer
  ring reports `EAGAIN` instead of spinning on a zero-byte send.
- Both user smoke suites exercise `shutdown(SHUT_WR)` through a socketpair
  to verify EOF propagation over the shared state.

### Phase 12: memory file/overlay core (done)

- `kernel_core::memfs` now owns the memory-file metadata (`MemNode`/`MemKind`),
  entry-table operations (`find`, `insert_entry`, `unlink_entry`,
  `rename_entry`, `link_entry`, `remove_entry`), directory/path helpers and
  file-data read/write/truncate rules.  `MemEntry` lets each kernel keep its
  own per-entry extras while sharing the table algorithms.
- RISC-V `tmpfs::Store` keeps its fixed per-file data slots, `/persist`
  metadata/data serialization, memfd anonymous slots, seals and physical
  mmap backing; its lookup, create, directory enumeration, hard links,
  rename, unlink and file data paths now call the shared core.
- x86 `arch/x86_64/src/vfs.rs` keeps the read-only initramfs table, device/PTY
  indices, lazy 64 MiB overlay arena and `/persist` overlay serialization;
  writable node metadata, create/unlink/rename rules, symlink storage,
  directory-child matching and overlay read/write/truncate arithmetic use
  the same core.
- Both ports still implement their filesystem backends and persistence
  formats behind the shared core and `kernel_core::vfs` traits.

### Phase 13: descriptor lifecycle and poll/syscall policy (done)

- `kernel_core::syscall::FdControlOps` abstracts each kernel's descriptor table
  enough for one `fcntl`, `dup`, `dup2`, `dup3`, `close`, `close_range` and
  `FIONBIO` implementation.  Shared tests cover duplicate allocation,
  `FD_CLOEXEC` clearing/setting, target replacement, seal commands,
  close-range modes and invalid descriptors.
- x86's inline `dup`/`dup2`/`dup3` dispatch now uses the shared handlers;
  `dup3` preserves unrelated status flags instead of replacing them, and
  RISC-V gains the `close_range` syscall with the same validation.
- `kernel_core::poll` adds `PollReady`, `poll_scan`, `select_pollfds` and
  `collect_select_results`.  x86 `poll`/`ppoll`/`select` use the shared
  scanners; both ports keep their timer/interrupt wait mechanics and native
  readiness probes.
- RISC-V `FIONBIO` and x86 `FIONBIO` now share the user-copy and
  nonblocking-update body over their `FdControlOps` adapters.

### Phase 14: terminal and PTY core (done)

- `common::tty` owns the shared Linux `termios` constants/defaults and the
  native 36-byte wire codec.  Both kernels re-export the same type and
  constants; their `user.rs` termios encode/decode copies are gone.
- `kernel_core::pty::PtyPool<N>` owns PTY slot allocation, master/slave lifetime
  and reference policies, byte rings, `TIOCPKT` status prefixes,
  `OPOST|ONLCR` output processing, minimal echo, `ISIG` signal-character
  detection and poll readiness.  Master writes return a small deferred
  signal batch so adapters release the pool lock before signalling; `common/`
  stays free of scheduler and process-table dependencies.
- RISC-V `arch/riscv64/src/pty.rs` and x86 `arch/x86_64/src/pty.rs` keep only their pool size,
  lock, wakeup hooks, process-group lookup, signal delivery and descriptor
  reference model (`PerDescriptor` on RISC-V, `PerObject` on x86 with its
  global fd-ref cleanup).  RISC-V now shares x86's line-discipline echo and
  Ctrl-C/Ctrl-Z signal generation.
- Shared tests cover termios round-trips, slot reuse/exhaustion, both slave
  reference policies, packet mode, CR-NL processing, echo, signal batches,
  poll readiness and hangup/error paths.  The x86 PTY job-control smoke and
  RISC-V PTY packet-mode checks exercise the adapters at runtime.

### Phase 15: workspace and architecture layout (done)

- The root `Cargo.toml` became a virtual workspace with members `common`
  and both architecture crates (`kernel_core` joined in Phase 16).
  `arch/riscv64` is the default member, so
  `cargo build --release` from the repository root still produces the RISC-V
  image at `target/riscv64gc-unknown-none-elf/release/canq`; profiles live once
  at workspace level.
- The RISC-V manifest, build script, linker script and sources moved from the
  repository root into `arch/riscv64/`.  Its build script resolves the shared
  `user/`, `user/musl/` and workspace paths relative to the workspace root.
  The x86 tree moved from `x86_64/` to `arch/x86_64/`; its `.cargo/config.toml`
  keeps `target-dir = "target"` so the existing image, userland, desktop and
  smoke scripts continue to use `arch/x86_64/target/`.
- The x86 userland and desktop crates and the standalone proof/model crates are
  excluded from the kernel workspace and retain their own workspaces/locks.
  The obsolete per-kernel x86 lock file was removed; the workspace
  `Cargo.lock` covers both kernel crates and `common`.
- Kani (`verify/src/lib.rs`), Loom (`loom_models/src/refcount.rs`), Makefile,
  image builders, `limine` discovery and documentation paths were updated for
  the new layout.  Both kernel checks and the common tests run unchanged from
  the repository root.

### Phase 16: kernel_core policy crate (done)

- `kernel_core/` is now a workspace crate (`canq-kernel-core`) that depends on
  `common` and owns the architecture-independent kernel policy layer.  The
  syscall ABI/handler bodies, VFS traits and resolver, memory-file table,
  descriptor slots, poll/select helpers, process/runqueue/turnstile/PI/futex
  policy, eventfd/timerfd/signalfd/epoll, AF_UNIX, PTY, OOM, reap and VMA
  modules moved there from `common/`.
- `common/` remains the bottom layer with no kernel-policy dependencies:
  boot/CPU/trap/arch contracts, allocator and memory bookkeeping, generation
  and task handles, ring/path/signal/termios protocols, CPIO and virtio
  helpers.  `arch/riscv64` and `arch/x86_64` depend on both crates and import
  the moved modules from `canq_kernel_core`.
- `make check` now runs both `common` (83 host tests) and `kernel_core` (87
  host tests) before the runtime checks.  Kani's path-included `process`,
  `reap` and `oom` modules and all documentation/source references were
  updated to the new crate boundary.

## Invariants for the migration

1. No phase lands without the existing RISC-V `make check` and the x86
   boot/XFCE checks passing.
2. Concurrency protocols are modelled before they are changed.
3. The x86 desktop demo stays runnable while the shared core is extracted.
4. `common/` remains `no_std` and has no architecture dependencies.
5. Shared code is moved only after a behavior-preserving test exists; do not
   rewrite both copies at once.
6. PI waiters are task handles inside a turnstile; no new PI waiter pool may
   be introduced.

## Remaining gaps

- RISC-V's scheduler conversion is complete (enum `Task`, per-task affinity)
  and both kernels now run the shared `kernel_core::runqueue::PriorityQueue`
  buckets.  Both use generation-tagged `TaskRef` handles for turnstile
  waiters, and RISC-V validates its turnstile owner generation on every PI
  read.  What remains per architecture is the link storage, affinity/on-CPU
  eligibility and the context switch itself.
- Both kernels now have a process table built around `ProcessCore`.  The
  remaining split is inside each architecture's implementation: x86
  associates runqueue slots with its `Process` table, RISC-V keeps a separate
  task table and looks up the process by `tgid`; context switch, trap entry
  and boot firmware handoff stay per architecture.  Trap/syscall frames, the
  boot phase sequence, the syscall/VFS/fd ABI vocabulary, VFS object traits
  and the common read/write/seek/stat/open/getdents handler bodies are now
  shared contracts, as are the eventfd/timerfd/signalfd/epoll and AF_UNIX
  endpoint state machines, the byte ring, the memory-file/overlay table core,
  descriptor lifecycle/poll-scan policy, the file syscall handler bodies and
  the termios/PTY pair state machine.  What remains is per-architecture
  object storage, static initramfs/device and mount dispatch, persistence
  formats, ancillary/accept queues, native wait loops, and the remaining
  task/process, MM and console/device splits.  The source tree now has the
  `common/` + `kernel_core/` + `arch/riscv64/` + `arch/x86_64/` workspace
  layout; architecture-independent scheduler/MM/VFS logic still embedded in
  the architecture crates can continue moving behind `kernel_core/` APIs.
- RISC-V shared normal/PI futex keys and PI requeue are implemented and
  covered by `PiRequeue.tla`/`PiKey.tla` plus a runtime self-test and IPC
  test.
- RISC-V normal futexes support bitset filtering and the shared
  robust-list/`clear_child_tid` wake path.  Normal-futex `WAITERS` remains
  userspace-owned by design; PI `WAITERS` is kernel-managed on both sides.
- x86 normal futex timed waits and PI `LOCK_PI2` timeouts are implemented
  and covered by the futex self-tests, `FutexWake.tla` and `PiTimeout.tla`.
- x86 stop/continue state is per process and covers SIGKILL/SIGCONT plus
  wait4 events.  Process groups, sessions, PTY foreground groups,
  Ctrl-C/Ctrl-Z signal generation, TOSTOP background writes and
  thread-directed `tkill`/`tgkill` are implemented.
