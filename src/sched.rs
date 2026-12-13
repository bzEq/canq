//! Task and scheduler, modelled on Linux's `__schedule()` / `switch_to()`:
//!
//! * one global runqueue, protected by a spinlock; it picks the highest
//!   *effective* priority task among those eligible on this CPU (FIFO within
//!   the same priority)
//! * `switch_to()` saves only callee-saved state and switches stacks
//! * `need_resched` is set by the timer/IPI and consumed by `schedule()`
//! * a `TASK_DEAD` task is never enqueued; its stack is reaped later by
//!   the task that switched away from it (`finish_task_switch`)
//! * tasks may be pinned to one CPU or left unpinned for the shared queue
//! * a Task struct is freed only after its last reference is gone and every
//!   online CPU has passed a scheduling point, so transient lookups and
//!   preempt-disabled PI/wake paths never touch freed memory
//!
//! Priority inheritance: `base_prio` is the static priority, `pi` packs the
//! effective one with a sequence number.  A waiter donates its `eprio` to the
//! turnstile owner; if the owner is itself blocked, `propagate_priority()`
//! walks the turnstile chain through `waiting_on` (bounded, with cycle
//! detection).  `recompute_priority()` restores the maximum of the base
//! priority and all turnstiles the task still owns, so nested-lock donations
//! survive releasing an unrelated lock.

use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

use intrusive_collections::LinkedList;

use crate::asm::{first_switch, __switch_to};
use canq_common::child_table::ChildTable;
use canq_common::generation::GenerationTable;
use canq_common::reap::{deferred_free_ready, may_reap, ReapFacts};
use canq_common::runqueue::{BucketTask, PriorityQueue, QUEUE_LEVELS};
use canq_common::task_ref::TaskRef;
use crate::cpu::{irq_save, irq_restore, irqs_enabled, this_cpu, CPUS};
use crate::mm::AddressSpace;
use crate::sbi;
use crate::signal::SigAction;
use crate::slab_kernel;
use crate::sync::{IrqSpinLock, OwnerAdapter, Turnstile};
use crate::trap::TrapFrame;

pub const TASK_RUNNING: u8 = 0;
pub const TASK_RUNNABLE: u8 = 1;
pub const TASK_BLOCKED: u8 = 2;
pub const TASK_DEAD: u8 = 3;
pub const TASK_STOPPED: u8 = 4;
/// Maximum simultaneously registered tasks (kernel + user).  Reaped tasks
/// release their slot.
pub const MAX_TASKS: usize = 256;

/// Last `execve` path, exposed through `/proc/<pid>/exe` and `cmdline`.
pub struct TaskPath {
    bytes: [u8; 64],
    len: usize,
}

impl TaskPath {
    pub const fn new() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }

    pub fn set(&mut self, path: &[u8]) {
        let len = core::cmp::min(path.len(), self.bytes.len());
        self.bytes[..len].copy_from_slice(&path[..len]);
        self.len = len;
    }

    pub fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Static priorities. Higher wins; idle is always runnable last.
/// Value of `Task::on_cpu` when the task is not executing anywhere.
pub const NO_CPU: u32 = u32::MAX;

use canq_common::futex::Visited;
pub use canq_common::priority::{PRIO_HIGH, PRIO_IDLE, PRIO_LOW, PRIO_MAX, PRIO_MED};

/// ra + sp + s0..s11, see asm/switch.S.
const CTX_FRAME_SIZE: usize = 112;

pub use canq_common::child_table::MAX_CHILDREN;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FpuState {
    pub regs: [u64; 32],
    pub fcsr: u64,
}

impl FpuState {
    pub const fn zero() -> Self {
        Self {
            regs: [0; 32],
            fcsr: 0,
        }
    }

    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self as *mut FpuState as *mut u64
    }

    pub fn as_ptr(&self) -> *const u64 {
        self as *const FpuState as *const u64
    }
}

#[repr(C)]
pub struct TaskData {
    /// Saved kernel stack pointer. MUST stay at offset 0 of TaskData;
    /// asm/switch.S receives a pointer to this field, not to Task.
    pub sp: usize,
    pub state: AtomicU8,
    /// Task is currently linked in a runqueue (Linux: on_rq).
    pub on_rq: AtomicBool,
    /// CPU running this task, or `NO_CPU` when it is off-CPU.  Set from
    /// selection until the outgoing context is saved by a switch-out
    /// (Linux: on_cpu).  A task with an owner must stay on that CPU, even if
    /// it is still linked in the runqueue by a wake that raced with it.
    pub on_cpu: AtomicU32,
    /// CPU this task last ran on, or `NO_CPU` before its first run.
    pub cpu: AtomicU32,
    /// CPU this task is pinned to, or `NO_CPU` when the global queue may
    /// run it anywhere.  Matches the x86_64 scheduler's affinity field.
    pub affinity: AtomicU32,
    pub id: u32,
    /// Registration slot and generation used by generation-tagged handles.
    pub slot: u16,
    pub generation: u32,
    pub name: &'static str,
    pub kstack: *const u8,
    /// Per-process address space; null for kernel threads and idle.
    pub mm: *mut AddressSpace,
    /// User-mode entry point, initial user sp and argument.  Zero for kernel
    /// tasks; used by the `user_entry` trampoline.
    pub user_entry: usize,
    pub user_sp: usize,
    pub user_arg: usize,
    /// Full initial trap frame used by `fork`; `None` builds one from the
    /// fields above.
    pub user_frame: Option<TrapFrame>,
    /// Process parent and children.  Parent and orphan-table links hold a
    /// reference, so the child's Task stays alive until `wait` or the
    /// orphan reaper releases it.
    pub parent: AtomicPtr<Task>,
    pub exit_status: AtomicUsize,
    pub children: ChildTable<Task>,
    /// Intrusive links and priority bucket for the global runqueue.
    pub rq_next: TaskRef,
    pub rq_prev: TaskRef,
    pub rq_prio: u8,
    /// Intrusive link/ticket for a turnstile wait queue.
    pub wait_next: TaskRef,
    pub wait_ticket: u64,
    /// Intrusive link for the orphan list.
    pub orphan_next: *mut Task,
    /// Intrusive link for the deferred-free list.
    pub free_next: *mut Task,
    /// Number of times this task blocked on a turnstile.
    pub blocks: AtomicU32,
    pub reaped: AtomicBool,
    /// Static priority, fixed at spawn time.
    pub base_prio: u8,
    /// Effective priority in the low 8 bits and a PI sequence in the upper
    /// 24 bits.  Packing both in one word lets a lowering update be a single
    /// CAS against the sequence, so it cannot overwrite a concurrent
    /// donation.
    pub pi: AtomicU32,
    /// Turnstiles currently owned by this task.  Only the owner mutates the
    /// list, except that an unlocker links the turnstile into the blocked
    /// handoff target before waking it.
    pub owned: LinkedList<OwnerAdapter>,
    /// Floating-point register state, saved/restored on every task switch.
    pub fpu: FpuState,
    /// Turnstile this task is blocked on; null when not blocked.
    /// Read lock-free by the PI chain walk.
    pub waiting_on: AtomicPtr<Turnstile>,
    /// Process group and session ids.  Tasks start as their own leader.
    pub pgid: AtomicU32,
    pub sid: AtomicU32,
    /// Pending/blocked signals and per-signal dispositions.
    pub pending: AtomicU32,
    pub blocked: AtomicU32,
    pub sigactions: [SigAction; 32],
    /// Non-zero when the task died from a signal (wait4 encodes this).
    pub term_signal: AtomicU32,
    /// Stop/continue events for wait4(WUNTRACED|WCONTINUED).
    pub stop_signal: AtomicU32,
    pub stop_pending: AtomicBool,
    pub continued_pending: AtomicBool,
    /// Last exec path; separate from `mm` so procfs can read it without
    /// racing an in-flight exec on another hart.
    pub exec_path: IrqSpinLock<TaskPath>,
    /// Thread-group id: equal to `id` for a process leader.
    pub tgid: AtomicU32,
    /// User address cleared and futex-woken when this thread exits.
    pub clear_child_tid: AtomicUsize,
    /// PI mutex VA installed by FUTEX_CMP_REQUEUE_PI, low bit = shared flag.
    pub futex_requeue: AtomicUsize,
    /// Robust futex list head and its user-supplied length.
    pub robust_list: AtomicUsize,
    pub robust_list_len: AtomicUsize,
    /// Set when another thread called exit_group(); the scheduler checks it
    /// at trap exit and blocking syscall boundaries.
    pub group_exit: AtomicBool,
    pub group_status: AtomicUsize,
    /// vfork parent waiting for this child to exec or exit.
    pub vfork_parent: AtomicPtr<Task>,
    /// Set by a vfork child when it has exec'd or exited.
    pub vfork_done: AtomicBool,
    /// Strong references: one for the live task, one for a parent-table or
    /// orphan-list link, and one per spawner pin.  The last drop moves the
    /// task to the deferred-free list.
    refs: AtomicU32,
    /// Epoch after which the task may be freed; used by `reclaim_tasks`.
    free_epoch: u64,
}

pub enum Task {
    Idle(TaskData),
    Normal(TaskData),
}

impl Task {
    pub fn data(&self) -> &TaskData {
        match self {
            Self::Idle(data) | Self::Normal(data) => data,
        }
    }

    pub fn data_mut(&mut self) -> &mut TaskData {
        match self {
            Self::Idle(data) | Self::Normal(data) => data,
        }
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle(_))
    }

    /// Pointer to the saved kernel stack slot consumed by asm/switch.S.
    /// Passing the slot pointer keeps the switch free of Task layout
    /// assumptions (the enum payload is not at offset 0).
    pub fn sp_ptr(&mut self) -> *mut usize {
        &mut self.data_mut().sp
    }
}

impl core::ops::Deref for Task {
    type Target = TaskData;
    fn deref(&self) -> &TaskData {
        self.data()
    }
}

impl core::ops::DerefMut for Task {
    fn deref_mut(&mut self) -> &mut TaskData {
        self.data_mut()
    }
}

impl TaskData {
    #[inline]
    pub fn eprio(&self) -> u8 {
        (self.pi.load(Ordering::Relaxed) & 0xff) as u8
    }

    /// Raise the effective priority to at least `prio` and bump the PI
    /// sequence.  Returns `(old, new)`; the sequence bump also records
    /// structural changes such as a new lower-priority waiter, so a
    /// concurrent recomputation retries.
    fn raise_priority(&self, prio: u8) -> (u8, u8) {
        loop {
            let word = self.pi.load(Ordering::Acquire);
            let old = (word & 0xff) as u8;
            let new = old.max(prio);
            let next = (word & !0xff).wrapping_add(1 << 8) | new as u32;
            if self
                .pi
                .compare_exchange_weak(word, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return (old, new);
            }
        }
    }
}

const _: () = assert!(core::mem::offset_of!(TaskData, sp) == 0);

/// Tasks whose last reference is gone.  Entries are freed only after every
/// online CPU has passed through a scheduling point.  Code that holds a raw
/// Task pointer across a scheduling point must take a reference; transient
/// lookups run with IRQs disabled (or under the task-table lock), so a CPU
/// cannot schedule while the pointer is live.
struct FreeList {
    head: *mut Task,
}

impl FreeList {
    const fn new() -> Self {
        Self {
            head: core::ptr::null_mut(),
        }
    }

    unsafe fn push(&mut self, task: *mut Task) {
        (*task).free_next = self.head;
        self.head = task;
    }

    unsafe fn pop(&mut self) -> Option<*mut Task> {
        let task = self.head;
        if task.is_null() {
            return None;
        }
        self.head = (*task).free_next;
        (*task).free_next = core::ptr::null_mut();
        Some(task)
    }

    fn is_empty(&self) -> bool {
        self.head.is_null()
    }
}

static TASK_FREE: IrqSpinLock<FreeList> = IrqSpinLock::new(FreeList::new());
static TASK_EPOCH: AtomicU64 = AtomicU64::new(1);
static TASK_FREES: AtomicUsize = AtomicUsize::new(0);

/// Children whose parent exited before reaping them.  The reaper kernel task
/// removes entries once the child is dead; live entries stay queued.
struct OrphanList {
    head: *mut Task,
    tail: *mut Task,
    len: usize,
}

impl OrphanList {
    const fn new() -> Self {
        Self {
            head: core::ptr::null_mut(),
            tail: core::ptr::null_mut(),
            len: 0,
        }
    }

    unsafe fn push_back(&mut self, task: *mut Task) {
        (*task).orphan_next = core::ptr::null_mut();
        if self.tail.is_null() {
            self.head = task;
        } else {
            (*self.tail).orphan_next = task;
        }
        self.tail = task;
        self.len += 1;
    }

    unsafe fn pop_front(&mut self) -> Option<*mut Task> {
        let task = self.head;
        if task.is_null() {
            return None;
        }
        self.head = (*task).orphan_next;
        if self.head.is_null() {
            self.tail = core::ptr::null_mut();
        }
        (*task).orphan_next = core::ptr::null_mut();
        self.len = self.len.saturating_sub(1);
        Some(task)
    }

    fn len(&self) -> usize {
        self.len
    }
}

static ORPHANS: IrqSpinLock<OrphanList> = IrqSpinLock::new(OrphanList::new());


static NEXT_ID: AtomicU32 = AtomicU32::new(0);

/// Number of Task structs returned to the slab (test/debug).
pub fn task_reclaimed_count() -> usize {
    TASK_FREES.load(Ordering::Acquire)
}

/// Pin a task that is already kept alive by a table/queue reference.  The
/// caller must `task_release` it.
pub fn task_retain(t: *mut Task) -> *mut Task {
    assert!(!t.is_null());
    unsafe {
        (*t).refs.fetch_add(1, Ordering::AcqRel);
    }
    t
}

/// Drop a reference previously taken by the spawner, a parent/orphan link,
/// or `task_retain`.
pub fn task_release(t: *mut Task) {
    assert!(!t.is_null());
    unsafe { drop_task_ref(t) };
}

unsafe fn drop_task_ref(t: *mut Task) {
    let old = (*t).refs.fetch_sub(1, Ordering::AcqRel);
    assert!(old > 0, "task refcount underflow");
    if old == 1 {
        defer_task_free(t);
    }
}

unsafe fn defer_task_free(t: *mut Task) {
    debug_assert_eq!((*t).refs.load(Ordering::Relaxed), 0);
    (*t).free_epoch = TASK_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    TASK_FREE.lock().push(t);
}

unsafe fn free_task_struct(t: *mut Task) {
    debug_assert_eq!((*t).state.load(Ordering::Relaxed), TASK_DEAD);
    debug_assert_eq!((*t).on_cpu.load(Ordering::Acquire), NO_CPU);
    debug_assert!(!(*t).on_rq.load(Ordering::Relaxed));
    debug_assert!((*t).kstack.is_null());
    debug_assert!((*t).mm.is_null());
    debug_assert_eq!((*t).children.count(), 0);
    slab_kernel::free(
        t as *mut u8,
        core::mem::size_of::<Task>(),
        core::mem::align_of::<Task>(),
    );
    TASK_FREES.fetch_add(1, Ordering::Relaxed);
}

/// Free deferred tasks once every online CPU has scheduled since their last
/// reference was dropped.  Called at a scheduling point; the caller's own
/// epoch is refreshed first, so an IRQ-disabled lookup that started before
/// the free request has completed.
fn reclaim_tasks() {
    let mut online = 0usize;
    let mut min_epoch = u64::MAX;
    let mut cpu = 0;
    while cpu < CPUS.len() {
        if CPUS[cpu].online.load(Ordering::Acquire) {
            online += 1;
            min_epoch = min_epoch.min(CPUS[cpu].task_epoch.load(Ordering::Acquire));
        }
        cpu += 1;
    }
    if online == 0 {
        return;
    }

    let mut list = TASK_FREE.lock();
    if list.is_empty() {
        return;
    }
    let mut keep = [core::ptr::null_mut::<Task>(); MAX_TASKS];
    let mut kept = 0usize;
    while let Some(t) = unsafe { list.pop() } {
        if unsafe { deferred_free_ready(0, (*t).free_epoch, min_epoch) } {
            unsafe { free_task_struct(t) };
        } else if kept < keep.len() {
            keep[kept] = t;
            kept += 1;
        }
    }
    for &task in &keep[..kept] {
        unsafe { list.push(task) };
    }
}

pub fn current_task() -> *mut Task {
    this_cpu().current.load(Ordering::Relaxed)
}

static TASKS: IrqSpinLock<[Option<*mut Task>; MAX_TASKS]> = IrqSpinLock::new([None; MAX_TASKS]);
/// Generations for the reusable entries of `TASKS`.  `unregister_task` bumps
/// the generation so handles to the previous occupant fail validation.
static TASK_GENERATIONS: GenerationTable<MAX_TASKS> = GenerationTable::new();

/// True when the current hart is running a real task rather than its boot/idle
/// context.  Boot-time paths such as loading /persist from virtio-blk run on
/// the idle context and must not block.
pub fn in_task() -> bool {
    let cpu = this_cpu();
    let current = cpu.current.load(Ordering::Relaxed);
    !current.is_null() && !unsafe { (*current).is_idle() }
}

fn register_task(t: *mut Task) -> Option<u16> {
    let mut tasks = TASKS.lock();
    let mut i = 0;
    while i < MAX_TASKS {
        if tasks[i].is_none() {
            let slot = i as u16;
            let generation = TASK_GENERATIONS.get(i);
            unsafe {
                (*t).slot = slot;
                (*t).generation = generation;
            }
            tasks[i] = Some(t);
            return Some(slot);
        }
        i += 1;
    }
    None
}

fn unregister_task(t: *mut Task) {
    let mut tasks = TASKS.lock();
    let mut i = 0;
    while i < MAX_TASKS {
        if tasks[i] == Some(t) {
            tasks[i] = None;
            TASK_GENERATIONS.bump(i);
            return;
        }
        i += 1;
    }
}

/// Current generation-tagged handle for a task that is still registered.
/// This does not take the task-table lock, so it must only be used on a
/// pointer that a reference keeps valid.
pub fn task_ref_of(t: *mut Task) -> Option<TaskRef> {
    if t.is_null() {
        return None;
    }
    let task = unsafe { &*t };
    let slot = task.slot as usize;
    if slot >= MAX_TASKS || task.generation == 0 {
        return None;
    }
    if TASK_GENERATIONS.get(slot) != task.generation {
        return None;
    }
    Some(TaskRef::new(task.slot, task.generation))
}

/// Resolve a generation-tagged handle to a live registered task.  The caller
/// must keep IRQs disabled or hold a reference before using the pointer.
pub fn resolve_task_ref(task_ref: TaskRef) -> Option<*mut Task> {
    if task_ref.is_none() || task_ref.generation == 0 {
        return None;
    }
    let slot = task_ref.slot as usize;
    if slot >= MAX_TASKS {
        return None;
    }
    let tasks = TASKS.lock();
    let task = tasks[slot]?;
    let data = unsafe { &*task };
    if data.generation == task_ref.generation
        && TASK_GENERATIONS.get(slot) == task_ref.generation
    {
        Some(task)
    } else {
        None
    }
}

/// Look up a live task by id and return its generation-tagged handle.  A
/// stale handle cannot name the next occupant of a recycled slot.
pub fn find_task_ref(id: u32) -> Option<TaskRef> {
    let tasks = TASKS.lock();
    let mut i = 0;
    while i < MAX_TASKS {
        if let Some(t) = tasks[i] {
            if unsafe { (*t).id == id && (*t).state.load(Ordering::Acquire) != TASK_DEAD } {
                return Some(TaskRef::new(i as u16, TASK_GENERATIONS.get(i)));
            }
        }
        i += 1;
    }
    None
}

/// Look up a live task by id.  The caller must keep IRQs disabled until it
/// stops using the pointer (or hold a reference), because the task table
/// lock is released before return and deferred reclamation may free an
/// unreferenced task after the next scheduling point.
pub fn find_task(id: u32) -> *mut Task {
    find_task_ref(id)
        .and_then(resolve_task_ref)
        .unwrap_or(core::ptr::null_mut())
}

/// Run `f` on a live user task (one with an address space) while the task
/// table lock is held.  Callers must not touch the task's `mm` from `f`.
pub fn with_user_task<R>(id: u32, f: impl FnOnce(&Task) -> R) -> Option<R> {
    let tasks = TASKS.lock();
    let mut i = 0;
    while i < MAX_TASKS {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).id == id
                    && (*t).state.load(Ordering::Acquire) != TASK_DEAD
                    && !(*t).mm.is_null()
            } {
                return Some(f(unsafe { &*t }));
            }
        }
        i += 1;
    }
    None
}

/// Collect user-process RSS candidates for the OOM policy.
pub fn oom_candidates(out: &mut [canq_common::oom::Candidate]) -> usize {
    let tasks = TASKS.lock();
    let mut n = 0;
    let mut i = 0;
    while i < MAX_TASKS && n < out.len() {
        if let Some(t) = tasks[i] {
            let task = unsafe { &*t };
            if !task.mm.is_null()
                && task.state.load(Ordering::Acquire) != TASK_DEAD
                && task.tgid.load(Ordering::Acquire) == task.id
            {
                let rss = unsafe { (*task.mm).memory_stats().rss_bytes } as u64;
                out[n] = canq_common::oom::Candidate {
                    pid: task.id,
                    rss_bytes: rss,
                    protected: task.id == 1,
                };
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// Terminate a user process selected by the OOM policy.  The caller must use
/// scheduler/idle context, not an allocator lock.
pub fn oom_kill(pid: u32) -> bool {
    let leader = tgid_leader(pid);
    if leader.is_null() {
        return false;
    }
    unsafe {
        (*leader)
            .term_signal
            .store(crate::signal::SIGKILL, Ordering::Release);
    }
    mark_group_exit(pid, 128 + crate::signal::SIGKILL as usize);
    true
}

/// Page-table bytes across live thread-group leaders.  Shared mm objects
/// are counted once because only the leader is visited.
pub fn total_page_table_bytes() -> usize {
    let tasks = TASKS.lock();
    let mut total = 0;
    let mut i = 0;
    while i < MAX_TASKS {
        if let Some(t) = tasks[i] {
            let task = unsafe { &*t };
            if !task.mm.is_null()
                && task.state.load(Ordering::Acquire) != TASK_DEAD
                && task.tgid.load(Ordering::Acquire) == task.id
            {
                total += unsafe { (*task.mm).page_table_bytes() };
            }
        }
        i += 1;
    }
    total
}

/// Snapshot live user pids for procfs directory listings.
pub fn user_pids(out: &mut [u32]) -> usize {
    let tasks = TASKS.lock();
    let mut n = 0;
    let mut i = 0;
    while i < MAX_TASKS && n < out.len() {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).state.load(Ordering::Acquire) != TASK_DEAD
                    && !(*t).mm.is_null()
                    && (*t).tgid.load(Ordering::Acquire) == (*t).id
            } {
                out[n] = unsafe { (*t).id };
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// Snapshot tasks in a thread group.  The table lock is released before
/// return; callers must keep IRQs disabled while using the pointers.
pub fn tgid_tasks(tgid: u32, out: &mut [*mut Task]) -> usize {
    let tasks = TASKS.lock();
    let mut n = 0;
    let mut i = 0;
    while i < MAX_TASKS && n < out.len() {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).tgid.load(Ordering::Acquire) == tgid
                    && (*t).state.load(Ordering::Acquire) != TASK_DEAD
            } {
                out[n] = t;
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// Return the process leader (`id == tgid`) for a thread group.  Callers
/// must keep IRQs disabled while using the pointer (see `find_task`).
pub fn tgid_leader(tgid: u32) -> *mut Task {
    let tasks = TASKS.lock();
    let mut i = 0;
    while i < MAX_TASKS {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).id == tgid
                    && (*t).tgid.load(Ordering::Acquire) == tgid
                    && (*t).state.load(Ordering::Acquire) != TASK_DEAD
            } {
                return t;
            }
        }
        i += 1;
    }
    core::ptr::null_mut()
}

pub fn tgid_thread_count(tgid: u32) -> usize {
    let mut tasks = [core::ptr::null_mut(); MAX_TASKS];
    tgid_tasks(tgid, &mut tasks)
}

/// Return the id of the `index`th live thread in `tgid` under the task-table
/// lock, so callers never hold a raw `Task` pointer after unlock.
pub fn tgid_task_id(tgid: u32, index: usize) -> Option<u32> {
    let tasks = TASKS.lock();
    let mut n = 0usize;
    let mut i = 0;
    while i < MAX_TASKS {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).tgid.load(Ordering::Acquire) == tgid
                    && (*t).state.load(Ordering::Acquire) != TASK_DEAD
            } {
                if n == index {
                    return Some(unsafe { (*t).id });
                }
                n += 1;
            }
        }
        i += 1;
    }
    None
}

pub fn group_exit_pending(t: *mut Task) -> bool {
    !t.is_null() && unsafe { (*t).group_exit.load(Ordering::Acquire) }
}

fn resched_cpu(cpu: usize) {
    if cpu == this_cpu().id as usize {
        this_cpu().need_resched.store(true, Ordering::Relaxed);
    } else {
        CPUS[cpu].need_resched.store(true, Ordering::Relaxed);
        sbi::send_ipi(1usize << cpu);
    }
}

/// Mark every thread in `tgid` for termination.  Running threads see the
/// flag at trap exit; blocked/stopped threads are made runnable so they can
/// observe it too.
pub fn mark_group_exit(tgid: u32, status: usize) {
    let cur = current_task();
    let mut tasks = [core::ptr::null_mut(); MAX_TASKS];
    let n = tgid_tasks(tgid, &mut tasks);
    let mut i = 0;
    while i < n {
        let t = tasks[i];
        if t != cur {
            unsafe {
                (*t).group_status.store(status, Ordering::Release);
                (*t).group_exit.store(true, Ordering::Release);
                let state = (*t).state.load(Ordering::Acquire);
                if state == TASK_BLOCKED || state == TASK_STOPPED {
                    make_runnable(t);
                } else if state == TASK_RUNNING {
                    resched_cpu((*t).cpu.load(Ordering::Acquire) as usize);
                }
            }
        }
        i += 1;
    }
}

/// Terminate the current thread group.  The caller exits with `status`.
pub fn exit_group(status: usize) -> ! {
    let cur = current_task();
    let tgid = unsafe { (*cur).tgid.load(Ordering::Acquire) };
    mark_group_exit(tgid, status);
    task_exit_with_status(status)
}

/// Snapshot tasks in a process group.  The task table lock is released before
/// the caller sends signals, so signal delivery may take scheduler locks.
/// Callers must keep IRQs disabled while using the pointers (see
/// `find_task`).
pub fn pgrp_tasks(pgid: u32, out: &mut [*mut Task]) -> usize {
    let tasks = TASKS.lock();
    let mut n = 0;
    let mut i = 0;
    while i < MAX_TASKS && n < out.len() {
        if let Some(t) = tasks[i] {
            if unsafe {
                (*t).pgid.load(Ordering::Acquire) == pgid
                    && (*t).state.load(Ordering::Acquire) != TASK_DEAD
            } {
                out[n] = t;
                n += 1;
            }
        }
        i += 1;
    }
    n
}

const _: () = assert!(core::mem::size_of::<Task>() <= canq_common::slab::MAX_BLOCK);
const _: () = assert!(core::mem::align_of::<Task>() <= 64);

/// Roll back a task that was allocated but never activated.  The task table
/// slot, address-space reference, kernel stack and task object are all
/// dropped; the caller returns `EAGAIN` to user mode.
unsafe fn abort_spawn(t: *mut Task) {
    (*t).state.store(TASK_DEAD, Ordering::Release);
    (*t).parent.store(core::ptr::null_mut(), Ordering::Release);
    unregister_task(t);

    let mm = (*t).mm;
    (*t).mm = core::ptr::null_mut();
    if !mm.is_null() {
        if crate::mm::AddressSpace::release(mm) {
            crate::mm::AddressSpace::destroy(mm);
            crate::mm::note_reaped();
        }
    }
    let kstack = (*t).kstack;
    (*t).kstack = core::ptr::null_mut();
    if !kstack.is_null() {
        crate::frames::free_stack(kstack);
    }
    // No other reference exists yet: not registered, not in a child table
    // and not on a runqueue.  Drop the live (and optional pin) references.
    (*t).refs.store(1, Ordering::Release);
    task_release(t);
}

unsafe fn alloc_task_struct(
    cpu: usize,
    name: &'static str,
    prio: u8,
    unpinned: bool,
    idle: bool,
) -> Option<*mut Task> {
    let p = slab_kernel::alloc(
        core::mem::size_of::<Task>(),
        core::mem::align_of::<Task>(),
    ) as *mut Task;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let data = TaskData {
            sp: 0,
            state: AtomicU8::new(TASK_RUNNABLE),
            on_rq: AtomicBool::new(false),
            on_cpu: AtomicU32::new(NO_CPU),
            cpu: AtomicU32::new(cpu as u32),
            affinity: AtomicU32::new(if unpinned { NO_CPU } else { cpu as u32 }),
            id,
            slot: u16::MAX,
            generation: 0,
            name,
            kstack: core::ptr::null(),
            mm: core::ptr::null_mut(),
            user_entry: 0,
            user_sp: 0,
            user_arg: 0,
            user_frame: None,
            parent: AtomicPtr::new(core::ptr::null_mut()),
            exit_status: AtomicUsize::new(0),
            children: ChildTable::new(),
            rq_next: TaskRef::NONE,
            rq_prev: TaskRef::NONE,
            rq_prio: 0,
            wait_next: TaskRef::NONE,
            wait_ticket: 0,
            orphan_next: core::ptr::null_mut(),
            free_next: core::ptr::null_mut(),
            blocks: AtomicU32::new(0),
            reaped: AtomicBool::new(false),
            base_prio: prio,
            pi: AtomicU32::new(prio as u32),
            owned: LinkedList::new(OwnerAdapter::new()),
            fpu: FpuState::zero(),
            waiting_on: AtomicPtr::new(core::ptr::null_mut()),
            pgid: AtomicU32::new(id),
            sid: AtomicU32::new(id),
            pending: AtomicU32::new(0),
            blocked: AtomicU32::new(0),
            sigactions: [SigAction::default(); 32],
            term_signal: AtomicU32::new(0),
            stop_signal: AtomicU32::new(0),
            stop_pending: AtomicBool::new(false),
            continued_pending: AtomicBool::new(false),
            exec_path: IrqSpinLock::new(TaskPath::new()),
            tgid: AtomicU32::new(id),
            clear_child_tid: AtomicUsize::new(0),
            futex_requeue: AtomicUsize::new(0),
            robust_list: AtomicUsize::new(0),
            robust_list_len: AtomicUsize::new(0),
            group_exit: AtomicBool::new(false),
            group_status: AtomicUsize::new(0),
            vfork_parent: AtomicPtr::new(core::ptr::null_mut()),
            vfork_done: AtomicBool::new(false),
            refs: AtomicU32::new(1),
            free_epoch: 0,
    };
    core::ptr::write(p, if idle { Task::Idle(data) } else { Task::Normal(data) });
    if register_task(p).is_none() {
        slab_kernel::free(
            p as *mut u8,
            core::mem::size_of::<Task>(),
            core::mem::align_of::<Task>(),
        );
        return None;
    }
    Some(p)
}

/// Build the initial switch frame so that the first `__switch_to` into
/// this task "returns" into `first_switch` with s0=entry, s1=arg.
unsafe fn init_context(stack_top: usize, entry: extern "C" fn(usize), arg: usize) -> usize {
    let sp = stack_top - CTX_FRAME_SIZE;
    let frame = sp as *mut usize;
    frame.add(0).write(first_switch as usize); // ra
    frame.add(1).write(stack_top); // saved sp (informational)
    frame.add(2).write(entry as usize); // s0
    frame.add(3).write(arg); // s1
    let mut i = 4;
    while i < 14 {
        frame.add(i).write(0); // s2..s11
        i += 1;
    }
    sp
}

/// Create the idle context for a hart. Its kernel stack is the hart's
/// boot stack; the saved sp is filled in the first time it switches away.
pub fn create_idle(cpu: usize) -> *mut Task {
    let t = unsafe { alloc_task_struct(cpu, "idle", PRIO_IDLE, false, true) }
        .expect("idle task table full");
    unsafe {
        (*t).state.store(TASK_RUNNING, Ordering::Relaxed);
        (*t).on_cpu.store(cpu as u32, Ordering::Release);
        let c = &CPUS[cpu];
        c.idle.store(t, Ordering::Relaxed);
        c.current.store(t, Ordering::Relaxed);
    }
    t
}

/// Create a kernel task pinned to `cpu`.
pub fn spawn_on(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
) -> *mut Task {
    spawn_with_mm(
        cpu,
        name,
        entry,
        arg,
        prio,
        core::ptr::null_mut(),
        false,
    )
}

/// Create an unpinned kernel task that any CPU may run.
pub fn spawn_on_stealable(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
) -> *mut Task {
    spawn_with_mm(cpu, name, entry, arg, prio, core::ptr::null_mut(), true)
}

/// Spawn a task with an address space.  `mm` is installed before the task is
/// made visible to the scheduler, so it can never run with the wrong satp.
pub fn spawn_with_mm(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
    mm: *mut AddressSpace,
    unpinned: bool,
) -> *mut Task {
    spawn_with_mm_impl(cpu, name, entry, arg, prio, mm, unpinned, false)
}

/// Spawn a kernel task with an extra reference for the caller.  The caller
/// must `task_release` the returned task when it is done with it.
pub fn spawn_with_mm_pinned(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
    mm: *mut AddressSpace,
) -> *mut Task {
    spawn_with_mm_impl(cpu, name, entry, arg, prio, mm, false, true)
}

fn spawn_with_mm_impl(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
    mm: *mut AddressSpace,
    unpinned: bool,
    pin: bool,
) -> *mut Task {
    assert!(prio > PRIO_IDLE && prio <= PRIO_MAX, "invalid task priority");
    let t = match unsafe { alloc_task_struct(cpu, name, prio, unpinned, false) } {
        Some(t) => t,
        None => panic!("task table full"),
    };
    if pin {
        unsafe { (*t).refs.fetch_add(1, Ordering::Relaxed) };
    }
    let stack = crate::frames::alloc_stack();
    unsafe {
        (*t).kstack = stack;
        (*t).mm = mm;
        if !mm.is_null() {
            (*t).exec_path.lock().set((*mm).exec_path());
        }
        (*t).sp = init_context(stack as usize + crate::frames::STACK_SIZE, entry, arg);
    }
    unsafe { activate(t, cpu, prio) };
    t
}

/// User entry context for a task that starts in U-mode.
#[derive(Clone, Copy)]
pub struct UserContext {
    /// Kernel trampoline entered by `first_switch` (normally `user_entry`).
    pub kentry: extern "C" fn(usize),
    pub entry: usize,
    pub sp: usize,
    pub arg: usize,
    /// Parent process for `fork`; null for the initial process/threads.
    pub parent: *mut Task,
    /// Exact trap frame to restore (used by `fork`).
    pub frame: Option<TrapFrame>,
    /// Add a reference for the spawner; the caller must `task_release`.
    pub pin: bool,
    /// Allow the task to run on any CPU.  User address spaces are not
    /// migrated yet, so current callers pass false.
    pub stealable: bool,
    /// Thread-group id for a CLONE_THREAD child; 0 means "own id".
    pub tgid: u32,
    /// User address to clear and futex-wake on thread exit.
    pub clear_child_tid: usize,
    /// Parent whose signal state and process group ids a thread inherits.
    pub signal_parent: *mut Task,
    /// Parent to wake when a vfork child execs or exits.
    pub vfork_parent: *mut Task,
}

/// Spawn a U-mode task.  Takes ownership of one `mm` reference; the caller
/// must have acquired it for this task.  Used for both the initial process
/// and `clone`d threads sharing the same address space.
pub fn spawn_user_task(
    cpu: usize,
    name: &'static str,
    prio: u8,
    mm: *mut AddressSpace,
    ctx: UserContext,
) -> *mut Task {
    assert!(prio > PRIO_IDLE && prio <= PRIO_MAX, "invalid task priority");
    assert!(!mm.is_null(), "user task without address space");
    // The flag is plumbed through so migration can be enabled after the
    // trap/satp interaction is audited, but it is deliberately closed today.
    assert!(
        !ctx.stealable,
        "user address-space migration is not supported yet"
    );
    let t = match unsafe { alloc_task_struct(cpu, name, prio, ctx.stealable, false) } {
        Some(t) => t,
        None => {
            unsafe {
                if crate::mm::AddressSpace::release(mm) {
                    crate::mm::AddressSpace::destroy(mm);
                    crate::mm::note_reaped();
                }
            }
            return core::ptr::null_mut();
        }
    };
    if ctx.pin {
        unsafe { (*t).refs.fetch_add(1, Ordering::Relaxed) };
    }
    // Publish the address space on the task before any fallible step so the
    // abort path releases exactly the reference this spawn took over.
    unsafe { (*t).mm = mm; }
    let stack = match crate::frames::try_alloc_stack() {
        Some(stack) => stack,
        None => {
            unsafe { abort_spawn(t) };
            return core::ptr::null_mut();
        }
    };
    unsafe {
        (*t).kstack = stack;
        (*t).exec_path.lock().set((*mm).exec_path());
        (*t).user_entry = ctx.entry;
        (*t).user_sp = ctx.sp;
        (*t).user_arg = ctx.arg;
        (*t).user_frame = ctx.frame;
        (*t).sp = init_context(stack as usize + crate::frames::STACK_SIZE, ctx.kentry, 0);
        if ctx.tgid != 0 {
            (*t).tgid.store(ctx.tgid, Ordering::Release);
        }
        if !ctx.vfork_parent.is_null() {
            (*t)
                .vfork_parent
                .store(ctx.vfork_parent, Ordering::Release);
        }
        (*t).clear_child_tid
            .store(ctx.clear_child_tid, Ordering::Release);
        if !ctx.signal_parent.is_null() {
            (*t).pgid.store(
                (*ctx.signal_parent).pgid.load(Ordering::Acquire),
                Ordering::Release,
            );
            (*t).sid.store(
                (*ctx.signal_parent).sid.load(Ordering::Acquire),
                Ordering::Release,
            );
            crate::signal::copy_state(ctx.signal_parent, t);
        }
    }
    if !ctx.parent.is_null() {
        unsafe {
            (*t).parent.store(ctx.parent, Ordering::Release);
            (*t).pgid.store(
                (*ctx.parent).pgid.load(Ordering::Acquire),
                Ordering::Release,
            );
            (*t).sid
                .store((*ctx.parent).sid.load(Ordering::Acquire), Ordering::Release);
            crate::signal::copy_state(ctx.parent, t);
            // The parent's child table is a strong reference until wait()
            // or the orphan reaper drops it.
            (*t).refs.fetch_add(1, Ordering::Relaxed);
            let parent = &*ctx.parent;
            if parent.children.add(t).is_none() {
                abort_spawn(t);
                return core::ptr::null_mut();
            }
            check_children(ctx.parent);
        }
    }
    unsafe { activate(t, cpu, prio) };
    t
}

/// Validate the parent/child table after a lifecycle transition.
pub fn check_children(parent: *mut Task) {
    assert!(!parent.is_null());
    let parent_ref = unsafe { &*parent };
    let mut seen = [core::ptr::null_mut::<Task>(); MAX_CHILDREN];
    let mut n = 0;
    let mut i = 0;
    while i < MAX_CHILDREN {
        let child = parent_ref.children.get(i);
        if !child.is_null() {
            assert!(!seen[..n].contains(&child), "duplicate child slot");
            assert_eq!(
                unsafe { (*child).parent.load(Ordering::Acquire) },
                parent,
                "child parent link mismatch"
            );
            let state = unsafe { (*child).state.load(Ordering::Acquire) };
            assert!(
                state == TASK_RUNNING
                    || state == TASK_RUNNABLE
                    || state == TASK_BLOCKED
                    || state == TASK_DEAD
                    || state == TASK_STOPPED,
                "invalid child state"
            );
            seen[n] = child;
            n += 1;
        }
        i += 1;
    }
    assert_eq!(parent_ref.children.count(), n, "child slot count mismatch");
}

/// Global per-priority FIFO ready queue.  Entries are generation-tagged task
/// slots; CPUs keep only their current task and idle context.
static GLOBAL_RQ: IrqSpinLock<PriorityQueue<QUEUE_LEVELS>> =
    IrqSpinLock::new(PriorityQueue::new());

/// Runqueue link accessors for the shared bucket core.
struct RunQueueOps;

impl BucketTask for RunQueueOps {
    fn next(handle: TaskRef) -> Option<TaskRef> {
        let task = resolve_task_ref(handle)?;
        let next = unsafe { (*task).rq_next };
        (!next.is_none()).then_some(next)
    }

    fn set_next(handle: TaskRef, next: Option<TaskRef>) {
        if let Some(task) = resolve_task_ref(handle) {
            unsafe {
                (*task).rq_next = next.unwrap_or(TaskRef::NONE);
            }
        }
    }

    fn prev(handle: TaskRef) -> Option<TaskRef> {
        let task = resolve_task_ref(handle)?;
        let prev = unsafe { (*task).rq_prev };
        (!prev.is_none()).then_some(prev)
    }

    fn set_prev(handle: TaskRef, prev: Option<TaskRef>) {
        if let Some(task) = resolve_task_ref(handle) {
            unsafe {
                (*task).rq_prev = prev.unwrap_or(TaskRef::NONE);
            }
        }
    }

    fn priority(handle: TaskRef) -> u8 {
        resolve_task_ref(handle).map_or(0, |task| unsafe { (*task).rq_prio })
    }
}

/// Must be called with IRQs disabled and the ready-queue lock held.
pub unsafe fn enqueue_locked(rq: &mut PriorityQueue<QUEUE_LEVELS>, t: *mut Task) {
    if (*t).on_rq.load(Ordering::Relaxed) {
        return;
    }
    debug_assert_ne!(
        (*t).state.load(Ordering::Relaxed),
        TASK_DEAD,
        "enqueued a dead task"
    );
    let handle = task_ref_of(t).expect("enqueued task has no live handle");
    let priority = (*t).eprio();
    (*t).rq_prio = priority;
    (*t).on_rq.store(true, Ordering::Relaxed);
    (*t).state.store(TASK_RUNNABLE, Ordering::Relaxed);
    rq.push::<RunQueueOps>(handle, priority);
}

/// Take the highest-priority runnable task eligible for `cpu`.  Within one
/// bucket the order is: pinned to this CPU, unpinned last run here, then any
/// unpinned task.  Tasks still current on another CPU are skipped.
unsafe fn dequeue_locked(
    rq: &mut PriorityQueue<QUEUE_LEVELS>,
    current: *mut Task,
    cpu: usize,
) -> Option<*mut Task> {
    for priority in (0..QUEUE_LEVELS).rev() {
        if rq.bucket_empty(priority as u8) {
            continue;
        }
        for pass in 0..3 {
            let mut cursor = rq.head(priority as u8);
            while let Some(handle) = cursor {
                let task = resolve_task_ref(handle)
                    .expect("runqueue handle references a dead task");
                let next = (*task).rq_next;
                let state = (*task).state.load(Ordering::Relaxed);
                if state != TASK_RUNNABLE && state != TASK_RUNNING {
                    // Drop an entry left behind by a wake/exit race.
                    rq.remove::<RunQueueOps>(handle);
                    (*task).on_rq.store(false, Ordering::Relaxed);
                    cursor = (!next.is_none()).then_some(next);
                    continue;
                }
                // A task with on_cpu set is still executing somewhere.  Only
                // the local current task may be picked again (the
                // wake-while-running path returns to it); a task that is
                // mid-handoff must be left queued, not dropped.
                if (*task).on_cpu.load(Ordering::Acquire) != NO_CPU && task != current {
                    cursor = (!next.is_none()).then_some(next);
                    continue;
                }
                if state == TASK_RUNNING && task != current {
                    cursor = (!next.is_none()).then_some(next);
                    continue;
                }
                let affinity = (*task).affinity.load(Ordering::Acquire);
                let eligible = match pass {
                    0 => affinity != NO_CPU && affinity as usize == cpu,
                    1 => affinity == NO_CPU && (*task).cpu.load(Ordering::Acquire) as usize == cpu,
                    _ => affinity == NO_CPU,
                };
                if eligible {
                    rq.remove::<RunQueueOps>(handle);
                    (*task).on_rq.store(false, Ordering::Relaxed);
                    return Some(task);
                }
                cursor = (!next.is_none()).then_some(next);
            }
        }
    }
    None
}

/// Move a queued task to the bucket for its current effective priority.
pub unsafe fn reprioritize(task: *mut Task) {
    if task.is_null() {
        return;
    }
    let flags = irq_save();
    {
        let mut rq = GLOBAL_RQ.lock_raw();
        if (*task).on_rq.load(Ordering::Relaxed) {
            if let Some(handle) = task_ref_of(task) {
                if rq.remove::<RunQueueOps>(handle) {
                    let priority = (*task).eprio();
                    (*task).rq_prio = priority;
                    rq.push::<RunQueueOps>(handle, priority);
                }
            }
        }
    }
    irq_restore(flags);
}

/// Remove `task` from the ready queue if it is linked there.
unsafe fn remove_task_locked(rq: &mut PriorityQueue<QUEUE_LEVELS>, task: *mut Task) {
    if !(*task).on_rq.load(Ordering::Relaxed) {
        return;
    }
    if let Some(handle) = task_ref_of(task) {
        if rq.remove::<RunQueueOps>(handle) {
            (*task).on_rq.store(false, Ordering::Relaxed);
        }
    }
}

unsafe fn activate(t: *mut Task, cpu: usize, prio: u8) {
    let flags = irq_save();
    {
        let mut rq = GLOBAL_RQ.lock_raw();
        unsafe { enqueue_locked(&mut rq, t) };
    }
    if cpu == this_cpu().id as usize {
        let cur = current_task();
        if !cur.is_null() && prio > unsafe { (*cur).eprio() } {
            this_cpu().need_resched.store(true, Ordering::Relaxed);
        }
    } else {
        sbi::send_ipi(1usize << cpu);
    }
    irq_restore(flags);
}

/// Make a stopped/blocked task runnable again (SIGCONT, wake).
pub fn make_runnable(t: *mut Task) {
    let flags = irq_save();
    let mut queued = false;
    {
        let mut rq = GLOBAL_RQ.lock_raw();
        unsafe {
            let state = (*t).state.load(Ordering::Relaxed);
            if (state == TASK_BLOCKED || state == TASK_STOPPED)
                && (*t)
                    .state
                    .compare_exchange(
                        state,
                        TASK_RUNNABLE,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                enqueue_locked(&mut rq, t);
                queued = true;
            }
        }
    }
    if queued {
        let target_cpu = unsafe { (*t).cpu.load(Ordering::Acquire) };
        let target = if target_cpu == NO_CPU {
            this_cpu().id as usize
        } else {
            target_cpu as usize
        };
        if target == this_cpu().id as usize {
            this_cpu().need_resched.store(true, Ordering::Relaxed);
        } else {
            sbi::send_ipi(1usize << target);
        }
    }
    irq_restore(flags);
}

/// Linux-style scheduler core. Must be called with IRQs disabled.
pub fn schedule() {
    let cpu = this_cpu();
    debug_assert!(!irqs_enabled(), "schedule() with IRQs enabled");
    // This is a quiescent point for transient Task pointers.  Refresh the
    // per-CPU epoch before draining tasks whose last reference is gone.
    cpu.task_epoch
        .store(TASK_EPOCH.load(Ordering::Acquire), Ordering::Release);
    reclaim_tasks();

    let prev = cpu.current.load(Ordering::Relaxed);
    debug_assert!(!prev.is_null());

    let next;
    {
        let mut rq = GLOBAL_RQ.lock_raw();
        unsafe {
            let idle = cpu.idle.load(Ordering::Relaxed);
            let state = (*prev).state.load(Ordering::Relaxed);

            if prev == idle {
                // Idle is never linked in the ready queue.
                if state == TASK_RUNNING {
                    (*prev).state.store(TASK_RUNNABLE, Ordering::Relaxed);
                }
            } else if state == TASK_RUNNING || state == TASK_RUNNABLE {
                // A waker may have queued us already while we were still
                // running; enqueue_locked() is idempotent via on_rq.
                enqueue_locked(&mut rq, prev);
            }

            let selected = dequeue_locked(&mut rq, prev, cpu.id as usize);
            let n = selected.unwrap_or(idle);
            debug_assert_ne!(
                (*n).state.load(Ordering::Relaxed),
                TASK_DEAD,
                "scheduler picked a dead task"
            );
            debug_assert!(
                (*n).on_cpu.load(Ordering::Acquire) == NO_CPU || n == prev,
                "scheduler picked a task that is still running"
            );
            (*n).state.store(TASK_RUNNING, Ordering::Relaxed);
            cpu.need_resched.store(false, Ordering::Relaxed);

            if n == prev {
                return;
            }
            (*n).cpu.store(cpu.id, Ordering::Release);
            (*n).on_cpu.store(cpu.id, Ordering::Release);
            cpu.current.store(n, Ordering::Relaxed);
            crate::trace::record(
                crate::trace::SCHED_SWITCH,
                (*prev).id as u64,
                (*n).id as u64,
                cpu.id as u64,
            );
            next = n;
        }
    }

    // Keep the outgoing task in per-CPU storage across the address-space and
    // FPU helpers.  A task that resumes on another hart must not read this
    // CPU's handoff slot, and finish_task_switch() runs in the incoming
    // context.
    debug_assert!(
        cpu.prev_task.load(Ordering::Acquire).is_null(),
        "CPU started a switch with an unfinished handoff"
    );
    debug_assert_eq!(unsafe { (*prev).on_cpu.load(Ordering::Acquire) }, cpu.id);
    cpu.prev_task.store(prev, Ordering::Release);

    // Switch the address space before the stack.  Kernel mappings are
    // shared by every AS, so the current kernel stack stays mapped while
    // satp changes.
    unsafe {
        crate::mm::switch_to((*prev).mm, (*next).mm);
    }

    // Save the outgoing user FPU state and install the incoming one before
    // switching stacks.  FS is enabled for kernel mode at boot.
    unsafe {
        crate::asm::fpu_save((*prev).fpu.as_mut_ptr());
        crate::asm::fpu_restore((*next).fpu.as_ptr());
    }

    let prev = cpu.prev_task.load(Ordering::Acquire);
    let prev_sp = unsafe { (*prev).sp_ptr() };
    let next_sp = unsafe { (*next).sp_ptr() };
    unsafe {
        __switch_to(prev_sp, next_sp);
        finish_task_switch();
    }
}

/// Runs in the context of the newly switched-in task.
pub(crate) unsafe fn finish_task_switch() {
    let last = this_cpu()
        .prev_task
        .swap(core::ptr::null_mut(), Ordering::AcqRel);
    debug_assert!(!last.is_null(), "finish_task_switch without a pending switch");
    if last.is_null() {
        return;
    }
    debug_assert_eq!(
        (*last).on_cpu.load(Ordering::Acquire),
        this_cpu().id,
        "finish_task_switch for a task owned by another CPU"
    );
    // The outgoing task's context is now saved.
    (*last).on_cpu.store(NO_CPU, Ordering::Release);
    if (*last).state.load(Ordering::Relaxed) == TASK_DEAD {
        // The task is off-CPU and will never run again: release its address
        // space and stack.  We are running on `next`'s satp, so freeing the
        // dead root and user pages is safe.
        debug_assert!(may_reap(ReapFacts {
            exited: true,
            on_cpu: false,
            last_cpu: this_cpu().id,
            this_cpu: this_cpu().id,
            generation_valid: task_ref_of(last).is_some(),
        }));
        (*last).reaped.store(true, Ordering::Relaxed);
        unregister_task(last);
        let mm = (*last).mm;
        let last_ref = if !mm.is_null() {
            (*last).mm = core::ptr::null_mut();
            crate::mm::AddressSpace::release(mm)
        } else {
            false
        };
        // Free the kernel stack before the address space so that the test's
        // "reaped" accounting sees both resources already returned.
        let kstack = (*last).kstack;
        if !kstack.is_null() {
            crate::frames::free_stack(kstack);
            (*last).kstack = core::ptr::null();
        }
        if last_ref {
            crate::mm::AddressSpace::destroy(mm);
            crate::mm::note_reaped();
        }
        // Drop the live reference; parent/orphan links and explicit pins
        // keep a zombie's Task around until wait()/the reaper releases it.
        drop_task_ref(last);
    }
}

/// First activation of a task, entered from asm/switch.S::first_switch.
#[no_mangle]
pub extern "C" fn first_switch_rust(
    _prev: *mut Task,
    entry: extern "C" fn(usize),
    arg: usize,
) -> ! {
    unsafe { finish_task_switch() };
    crate::cpu::enable_irqs();
    entry(arg);
    task_exit()
}

pub fn yield_now() {
    let flags = irq_save();
    schedule();
    irq_restore(flags);
}

/// Move every child of a dying task to the global orphan queue.  The child
/// keeps running; a kernel reaper removes its entry after it dies.
unsafe fn orphan_children(parent: *mut Task) {
    let mut list = ORPHANS.lock_raw();
    let mut i = 0;
    while i < MAX_CHILDREN {
        let child = (*parent).children.take(i);
        if !child.is_null() {
            (*child).parent.store(core::ptr::null_mut(), Ordering::Release);
            list.push_back(child);
        }
        i += 1;
    }
}

/// Kernel reaper: drop dead orphan entries and leave live children queued.
pub(crate) extern "C" fn reaper_main(_arg: usize) {
    loop {
        {
            let mut list = ORPHANS.lock();
            let n = list.len();
            let mut i = 0;
            while i < n {
                let Some(task) = (unsafe { list.pop_front() }) else {
                    break;
                };
                unsafe {
                    if (*task).state.load(Ordering::Acquire) == TASK_DEAD {
                        (*task).parent.store(core::ptr::null_mut(), Ordering::Release);
                        task_release(task);
                    } else {
                        list.push_back(task);
                    }
                }
                i += 1;
            }
        }
        yield_now();
        crate::cpu::wfi();
    }
}

pub fn orphan_count() -> usize {
    ORPHANS.lock().len()
}

pub fn task_exit() -> ! {
    task_exit_with_status(0)
}

pub fn task_exit_with_status(status: usize) -> ! {
    let cur = current_task();
    let ctid = unsafe { (*cur).clear_child_tid.swap(0, Ordering::AcqRel) };
    if ctid != 0 {
        let zero = 0u32.to_ne_bytes();
        let _ = crate::user::copy_to_user(ctid, &zero);
        crate::futex::wake_addr(unsafe { (*cur).mm }, ctid, 1);
    }
    let _flags = irq_save();
    unsafe {
        let robust = (*cur).robust_list.swap(0, Ordering::AcqRel);
        if robust != 0 {
            crate::user::robust_list_exit((*cur).id, robust);
        }
        crate::futex::task_exit(cur);
        debug_assert!((*cur).waiting_on.load(Ordering::Relaxed).is_null());
        assert!((*cur).owned.is_empty(), "task exited while holding a turnstile");
        orphan_children(cur);
        (*cur).exit_status.store(status, Ordering::Release);
        // Threads are not waitable children; only a process leader reports
        // SIGCHLD to the parent.
        if canq_common::process::is_leader(
            (*cur).id,
            (*cur).tgid.load(Ordering::Acquire),
        ) {
            let parent = (*cur).parent.load(Ordering::Acquire);
            if !parent.is_null() {
                crate::signal::send(parent, crate::signal::SIGCHLD);
            }
        }
        (*cur).state.store(TASK_DEAD, Ordering::Release);
        // A wake that raced with the transition above may still have queued
        // us on this CPU.  Remove that entry now so no scheduler can pick a
        // dead task again.
        let mut rq = GLOBAL_RQ.lock_raw();
        remove_task_locked(&mut rq, cur);
        drop(rq);
        let vfork_parent = (*cur).vfork_parent.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !vfork_parent.is_null() {
            (*vfork_parent).vfork_done.store(true, Ordering::Release);
        }
    }
    schedule();
    unreachable!("a TASK_DEAD task was scheduled again")
}

pub fn idle_loop() -> ! {
    crate::cpu::enable_irqs();
    loop {
        yield_now();
        crate::vmalloc::reclaim_delayed();
        crate::slab_kernel::reclaim_if_low();
        crate::oom::poll();
        crate::cpu::wfi();
    }
}

/// Wake a task that was already granted ownership of a turnstile mutex.
/// Called with IRQs disabled, after the turnstile lock has been dropped.
pub unsafe fn wake_after_handoff(t: *mut Task) {
    debug_assert!(!irqs_enabled());
    {
        let mut rq = GLOBAL_RQ.lock_raw();
        if (*t)
            .state
            .compare_exchange(
                TASK_BLOCKED,
                TASK_RUNNABLE,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }
        if !(*t).on_rq.load(Ordering::Relaxed) {
            enqueue_locked(&mut rq, t);
        }
    }
    let target_cpu = (*t).cpu.load(Ordering::Acquire);
    crate::trace::record(
        crate::trace::SCHED_WAKEUP,
        (*t).id as u64,
        target_cpu as u64,
        0,
    );
    if target_cpu == this_cpu().id {
        // The woken task may outrank whatever is running right now.
        let cur = current_task();
        if !cur.is_null() && (*t).eprio() > (*cur).eprio() {
            this_cpu().need_resched.store(true, Ordering::Release);
        }
    } else {
        sbi::send_ipi(1usize << target_cpu);
    }
}

/// Ask the CPU running `t` to reschedule. Harmless if `t` is blocked or
/// already running; the IPI is only a latency optimisation.
unsafe fn kick_task(t: *mut Task) {
    let cpu = (*t).cpu.load(Ordering::Acquire) as usize;
    if cpu == this_cpu().id as usize {
        return;
    }
    CPUS[cpu].need_resched.store(true, Ordering::Release);
    sbi::send_ipi(1usize << cpu);
}

/// Raise `task` to at least `prio`, then follow its turnstile chain and
/// donate to each blocked owner until a runnable task is reached.
///
/// Called with IRQs disabled while the caller holds a turnstile lock; the
/// chain is read through atomics, so no other turnstile lock is taken.
pub unsafe fn propagate_priority(mut task: *mut Task, mut prio: u8) {
    let mut seen = Visited::<*mut Task, MAX_TASKS>::new();

    while !task.is_null() {
        if !seen.insert(task) {
            // Turnstile chain cycle: the locks are already deadlocked.
            break;
        }

        let (old, new) = (*task).raise_priority(prio);
        if new == old {
            // Already at least this high.  The chain was propagated when the
            // task was raised or when it blocked on its current turnstile.
            break;
        }
        reprioritize(task);
        kick_task(task);

        let ts = (*task).waiting_on.load(Ordering::Relaxed);
        if ts.is_null() {
            break;
        }
        prio = new;
        task = (*ts).owner_ptr();
    }
}

/// Recompute `task`'s effective priority from its base priority and all
/// turnstiles it currently owns.
///
/// Called after a turnstile is released (or handed off), with IRQs disabled
/// and no turnstile lock held.  The PI word's sequence makes the lowering
/// CAS safe against a concurrent donation: a donation bumps the sequence or
/// raises the priority first, so a stale lowering either fails its CAS or is
/// immediately overwritten.
pub unsafe fn recompute_priority(task: *mut Task) {
    debug_assert!(!task.is_null());
    debug_assert!(!irqs_enabled());

    let mut tries = 0;
    // A bounded retry leaves the priority high rather than risking a stale
    // low value under a donation storm; high is always safe for correctness.
    while tries < 8 {
        tries += 1;
        let before = (*task).pi.load(Ordering::Acquire);
        let mut candidate = (*task).base_prio;
        for ts in (*task).owned.iter() {
            let waiter = ts.max_waiter_prio();
            if waiter > candidate {
                candidate = waiter;
            }
        }
        let futex = crate::futex::max_waiter_prio(task);
        if futex > candidate {
            candidate = futex;
        }
        if (*task).pi.load(Ordering::Acquire) != before {
            continue;
        }

        let old = (before & 0xff) as u8;
        if candidate > old {
            // A donation should already have raised us; repair defensively
            // without propagating a lower value.
            let _ = (*task).raise_priority(candidate);
            reprioritize(task);
            return;
        }
        if candidate == old {
            return;
        }
        let next = (before & !0xff) | candidate as u32;
        if (*task)
            .pi
            .compare_exchange(before, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            reprioritize(task);
            return;
        }
    }
}

/// Validate the turnstile ownership and effective-priority state of `task`.
/// Test/debug: call when the relevant tasks are quiescent.
pub unsafe fn check_pi(task: *mut Task) {
    assert!(!task.is_null());
    let flags = irq_save();
    let task_ref = &*task;
    let mut candidate = task_ref.base_prio;
    let mut seen = [core::ptr::null_mut::<Turnstile>(); 32];

    for (n, ts) in task_ref.owned.iter().enumerate() {
        assert!(n < seen.len(), "too many held turnstiles");
        let ptr = ts as *const Turnstile as *mut Turnstile;
        assert!(!seen[..n].contains(&ptr), "duplicate held turnstile");
        seen[n] = ptr;
        assert_eq!(ts.owner_ptr(), task, "held turnstile owner mismatch");
        let waiter = ts.max_waiter_prio();
        if waiter > candidate {
            candidate = waiter;
        }
    }
    let futex = crate::futex::max_waiter_prio(task);
    if futex > candidate {
        candidate = futex;
    }

    assert_eq!(
        task_ref.eprio(),
        candidate,
        "effective priority does not match held turnstiles"
    );
    irq_restore(flags);
}
