//! BSP/AP task scheduler: kernel threads and ring-3 tasks.
//!
//! One global FIFO ready queue is protected by `SCHED_LOCK`; each CPU has a
//! current task slot and a per-CPU idle context.  `Task` is an enum: idle
//! contexts are not runnable tasks, so they can never be enqueued or stolen.
//! A normal task keeps a hard affinity hint, and an unpinned task may run on
//! any CPU.  During a handoff a task can be in the queue while still
//! `on_cpu`; `queue_pop_for` skips it until `finish_switch` clears the flag.
//! `PerCpu.current_task` is the local fast path, while `CURRENT[]` remains the
//! remote-visible copy.  APs start their boot context as an idle context and
//! are woken by a targeted reschedule IPI.  `tlb` provides cross-CPU shootdown
//! and the user remap syscall uses it; wiring it into the remaining user
//! unmap/COW paths is future work.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};
use crate::{apic, cpu, frames, gdt, mm, percpu, vmalloc};

pub const MAX_TASKS: usize = 256;
const STACK_PAGES: usize = 64;

/// Fixed-priority buckets.  Higher values run first; equal priorities are
/// FIFO within one bucket.
pub use canq_common::priority::{PRIO_HIGH, PRIO_IDLE, PRIO_LOW, PRIO_MAX, PRIO_NORMAL};
const PRIO_LEVELS: usize = 32;
const TASK_NIL: u16 = u16::MAX;

global_asm!(
    r#"
    .section .text
    .global task_context_switch
task_context_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

    .global task_trampoline
task_trampoline:
    call task_start
1:
    cli
    hlt
    jmp 1b
"#
);

extern "C" {
    fn task_context_switch(prev_rsp: *mut u64, next_rsp: u64);
    fn task_trampoline();
}

#[derive(Clone, Copy)]
enum TaskStart {
    None,
    Kernel(fn()),
    User { rip: u64, rsp: u64, arg: u64 },
    ForkedUser(crate::user::UserContext),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TaskState {
    Unused,
    Ready,
    Running,
    Blocked,
    Exited,
}

#[derive(Clone, Copy)]
struct Thread {
    id: u64,
    state: TaskState,
    /// Static priority; effective priority is `base_prio` plus PI donations.
    base_prio: u8,
    eprio: u8,
    /// Intrusive links for the global ready bucket list.  These are task
    /// indices, not pointers, so `Thread` stays `Copy`.
    queued: bool,
    q_prio: u8,
    q_next: u16,
    q_prev: u16,
    rsp: u64,
    stack_top: u64,
    stack_pages: usize,
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
    /// CPU this task is currently running on, or last ran on while queued.
    cpu: usize,
    /// Hard affinity for normal tasks; unused for idle contexts.
    affinity: Option<usize>,
    /// True while this context is current on its CPU.  A task that is still
    /// on-CPU may sit in the ready queue briefly after a block/wake race, but
    /// no other CPU may select it until `yield_now` finishes the switch.
    on_cpu: bool,
    /// Owning process, or 0 for kernel tasks and raw user test tasks.
    pid: u64,
    /// Thread id reported by `gettid`; equals `pid` for the main thread.
    tid: u64,
    exit_status: i64,
    /// `exit_group` asked this thread to terminate.  Running and ready
    /// threads may still be inside a syscall (and holding kernel locks), so
    /// they exit at the next return to user mode instead of being marked
    /// `Exited` under their feet.
    force_exit: bool,
    /// Non-zero when a signal terminated this task; wait4 reports it raw.
    term_signal: u64,
    fs_base: u64,
    /// `CLONE_CHILD_CLEARTID` address, cleared when the thread exits.
    clear_child_tid: u64,
    /// Robust futex list head and its user-supplied length.
    robust_list: u64,
    robust_list_len: u64,
    /// PI requeue target set by FUTEX_CMP_REQUEUE_PI for this waiter.
    futex_requeue: u64,
    futex_requeue_pending: bool,
    /// Blocked signal mask (bits 0..63 correspond to signals 1..64).
    blocked: u64,
    /// Thread-directed pending signals (tkill/tgkill).  Process-directed
    /// signals stay in the process table.
    pending: u64,
    /// Wait generation observed when this task blocked in poll/epoll/wait4,
    /// or the epoch current when a timed futex waiter blocked.
    /// Zero for untimed futex waits and other non-poll blocking.
    wait_epoch: u64,
    /// PIT tick at which a blocked wait times out; zero means no deadline.
    wake_at: u64,
    /// Futex wake generation; bumped by wake_task even when the waiter is
    /// still Running between registration and block_current.
    wake_seq: u64,
    /// Last syscall number entered, for diagnostics.
    last_syscall: u64,
    /// Intrusive link in the PI turnstile waiter list (task index).
    pi_next: u16,
    /// Turnstile this task is blocked on, or null when not waiting.
    pi_waiting: *mut crate::turnstile::Turnstile,
    /// FIFO ticket assigned when the task was enqueued on a turnstile.
    pi_ticket: u64,
}

#[derive(Clone, Copy)]
enum Task {
    Idle(Thread),
    Normal(Thread),
}

impl Thread {
    const EMPTY: Self = Self {
        id: 0,
        state: TaskState::Unused,
        base_prio: PRIO_LOW,
        eprio: PRIO_LOW,
        queued: false,
        q_prio: 0,
        q_next: TASK_NIL,
        q_prev: TASK_NIL,
        rsp: 0,
        stack_top: 0,
        stack_pages: 0,
        start: TaskStart::None,
        root: 0,
        owns_root: false,
        aspace: ptr::null_mut(),
        cpu: 0,
        affinity: None,
        on_cpu: false,
        pid: 0,
        tid: 0,
        exit_status: 0,
        force_exit: false,
        term_signal: 0,
        fs_base: 0,
        clear_child_tid: 0,
        robust_list: 0,
        robust_list_len: 0,
        futex_requeue: 0,
        futex_requeue_pending: false,
        blocked: 0,
        pending: 0,
        wait_epoch: 0,
        wake_at: 0,
        wake_seq: 0,
        last_syscall: 0,
        pi_next: TASK_NIL,
        pi_waiting: ptr::null_mut(),
        pi_ticket: 0,
    };
}

impl Task {
    const EMPTY: Self = Self::Normal(Thread::EMPTY);

    /// Context saved for both idle and normal tasks.
    fn context(&self) -> &Thread {
        match self {
            Self::Idle(thread) | Self::Normal(thread) => thread,
        }
    }

    fn context_mut(&mut self) -> &mut Thread {
        match self {
            Self::Idle(thread) | Self::Normal(thread) => thread,
        }
    }
}

/// A task index proven to refer to a normal Ready task.  Queue operations take
/// this type so an idle context can never be enqueued by construction.
#[derive(Clone, Copy)]
struct RunnableTask(usize);

impl RunnableTask {
    /// Parse a task-table index into a runnable task, rejecting idle contexts
    /// and tasks that are not Ready.
    fn new(index: usize) -> Option<Self> {
        assert!(index < MAX_TASKS, "task index out of range");
        let t = unsafe { &*task(index) };
        matches!(t, Task::Normal(thread) if thread.state == TaskState::Ready).then_some(Self(index))
    }

    fn index(self) -> usize {
        self.0
    }
}

/// One FIFO bucket per priority.  `nonempty` makes finding the highest
/// occupied bucket O(1); `heads`/`tails` and the per-thread links make
/// enqueue, selection and arbitrary removal O(1) apart from skipping tasks
/// that are pinned elsewhere or still `on_cpu`.
#[derive(Clone, Copy)]
struct ReadyQueue {
    heads: [u16; PRIO_LEVELS],
    tails: [u16; PRIO_LEVELS],
    nonempty: u32,
}

impl ReadyQueue {
    const EMPTY: Self = Self {
        heads: [TASK_NIL; PRIO_LEVELS],
        tails: [TASK_NIL; PRIO_LEVELS],
        nonempty: 0,
    };
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static PREEMPT_ENABLED: AtomicBool = AtomicBool::new(false);
static SCHED_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static TASKS: SyncUnsafeCell<[Task; MAX_TASKS]> = SyncUnsafeCell::new([Task::EMPTY; MAX_TASKS]);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct FpuState([u8; 512]);

static FPU: SyncUnsafeCell<[FpuState; MAX_TASKS]> =
    SyncUnsafeCell::new([FpuState([0; 512]); MAX_TASKS]);

fn fpu_state(index: usize) -> *mut u8 {
    assert!(index < MAX_TASKS, "FPU slot out of range");
    unsafe { FPU.get().cast::<FpuState>().add(index).cast::<u8>() }
}

unsafe fn init_fpu_state(index: usize) {
    let mut mxcsr: u32 = 0x1f80;
    asm!(
        "fninit",
        "ldmxcsr [{}]",
        "fxsave64 [{}]",
        in(reg) &mut mxcsr,
        in(reg) fpu_state(index),
        options(nostack),
    );
}

/// Save the running task's SSE/x87 state from the interrupt/syscall path.
#[no_mangle]
pub extern "C" fn task_fpu_save() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let index = current_index();
    if index >= MAX_TASKS {
        return;
    }
    unsafe {
        asm!("fxsave64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}

/// Restore the running task's SSE/x87 state before returning to user mode.
#[no_mangle]
pub extern "C" fn task_fpu_restore() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let index = current_index();
    if index >= MAX_TASKS {
        return;
    }
    unsafe {
        asm!("fxrstor64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}

/// Save the running task's SSE/x87 state so a forked child can inherit it.
pub fn save_current_fpu() {
    let index = current_index();
    unsafe {
        asm!("fxsave64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}
static READY: SyncUnsafeCell<ReadyQueue> = SyncUnsafeCell::new(ReadyQueue::EMPTY);
/// CPUs currently halted in the idle loop, as a bitmask.
static IDLE_CPUS: AtomicU64 = AtomicU64::new(0);
/// Per-CPU idle context index.  Not part of the runnable task set.
static IDLE_TASKS: [AtomicUsize; percpu::MAX_CPUS] =
    [const { AtomicUsize::new(usize::MAX) }; percpu::MAX_CPUS];
static CURRENT: [AtomicUsize; percpu::MAX_CPUS] = [const { AtomicUsize::new(0) }; percpu::MAX_CPUS];
/// Task that the current CPU is switching away from.  The incoming context
/// clears its `on_cpu` flag after the stack switch completes.
static PREV_TASK: [AtomicUsize; percpu::MAX_CPUS] =
    [const { AtomicUsize::new(usize::MAX) }; percpu::MAX_CPUS];
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Generation for each reusable scheduler slot.  It starts at one and is
/// bumped whenever a slot is emptied; stale handles compare differently.
static GENERATIONS: [AtomicU32; MAX_TASKS] =
    [const { AtomicU32::new(1) }; MAX_TASKS];

pub fn generation(index: usize) -> u32 {
    if index >= MAX_TASKS {
        return 0;
    }
    GENERATIONS[index].load(Ordering::Acquire)
}

fn bump_generation(index: usize) {
    if index >= MAX_TASKS {
        return;
    }
    let mut generation = GENERATIONS[index].load(Ordering::Relaxed);
    loop {
        let next = generation.wrapping_add(1);
        let next = if next == 0 { 1 } else { next };
        match GENERATIONS[index].compare_exchange_weak(
            generation,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(observed) => generation = observed,
        }
    }
}

/// A handle to a live normal task slot, tagged with its current generation.
pub fn task_ref(index: usize) -> Option<canq_common::task_ref::TaskRef> {
    if index >= MAX_TASKS {
        return None;
    }
    match unsafe { &*task(index) } {
        Task::Normal(thread) if thread.state != TaskState::Unused => Some(
            canq_common::task_ref::TaskRef::new(index as u16, generation(index)),
        ),
        _ => None,
    }
}
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static SWITCHES_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
static EXITED: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Bumped whenever a waited-on object becomes readable, writable or ready to
/// reap.  Blocked poll waiters compare this with the generation they slept on.
static WAIT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Poll waiters blocked on each CPU, used to skip wake IPIs to idle CPUs.
static WAITERS_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Last generation processed by each CPU.
static SEEN_EPOCH: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(1) }; percpu::MAX_CPUS];

fn task(index: usize) -> *mut Task {
    assert!(index < MAX_TASKS, "task index out of range");
    unsafe { TASKS.get().cast::<Task>().add(index) }
}

/// Normal-task payload for an index that must not be an idle context.
unsafe fn normal(index: usize) -> &'static Thread {
    match &*task(index) {
        Task::Normal(thread) => thread,
        Task::Idle(_) => panic!("idle context used as a normal task index={index}"),
    }
}

#[track_caller]
unsafe fn normal_mut(index: usize) -> &'static mut Thread {
    match &mut *task(index) {
        Task::Normal(thread) => thread,
        Task::Idle(_) => panic!(
            "idle context used as a normal task index={index} caller={:?}",
            core::panic::Location::caller()
        ),
    }
}

fn this_cpu() -> usize {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

/// Current task index.  This is one GS-relative load from the per-CPU block,
/// so it cannot observe a CPU change between two separate reads.
fn current_index() -> usize {
    unsafe { percpu::current_task() }
}

/// Keep the local fast-path copy and the remote-visible array in sync.
fn set_current(cpu: usize, index: usize) {
    CURRENT[cpu].store(index, Ordering::Release);
    unsafe {
        (*percpu::get(cpu)).current_task = index as u64;
    }
}

/// Append a ready task to its effective-priority bucket.
fn queue_push(index: RunnableTask) {
    let i = index.index();
    let t = unsafe { normal_mut(i) as *mut Thread };
    let queue = READY.get();
    unsafe {
        assert!(!(*t).queued, "task queued twice");
        let p = (*t).eprio as usize;
        assert!(p < PRIO_LEVELS, "bad task priority");
        let head = (*queue).heads[p];
        let tail = (*queue).tails[p];
        (*t).queued = true;
        (*t).q_prio = p as u8;
        (*t).q_prev = tail;
        (*t).q_next = TASK_NIL;
        if head == TASK_NIL {
            (*queue).heads[p] = i as u16;
        } else {
            let tail_t = normal_mut(tail as usize) as *mut Thread;
            (*tail_t).q_next = i as u16;
        }
        (*queue).tails[p] = i as u16;
        (*queue).nonempty |= 1u32 << p;
    }
    wake_idle_cpus();
    kick_lower_priority(unsafe { (*t).eprio }, unsafe { (*t).affinity });
}

/// Unlink a queued task from its bucket.  O(1) with the embedded indices.
fn queue_unlink(index: usize) -> bool {
    let t = unsafe { normal_mut(index) as *mut Thread };
    let queue = READY.get();
    unsafe {
        if !(*t).queued {
            return false;
        }
        let p = (*t).q_prio as usize;
        assert!(p < PRIO_LEVELS, "bad queued priority");
        let prev = (*t).q_prev;
        let next = (*t).q_next;
        if prev != TASK_NIL {
            let prev_t = normal_mut(prev as usize) as *mut Thread;
            (*prev_t).q_next = next;
        } else {
            (*queue).heads[p] = next;
        }
        if next != TASK_NIL {
            let next_t = normal_mut(next as usize) as *mut Thread;
            (*next_t).q_prev = prev;
        } else {
            (*queue).tails[p] = prev;
        }
        (*t).queued = false;
        (*t).q_prio = 0;
        (*t).q_next = TASK_NIL;
        (*t).q_prev = TASK_NIL;
        if (*queue).heads[p] == TASK_NIL {
            (*queue).nonempty &= !(1u32 << p);
        }
        true
    }
}

/// Remove a queue entry for a normal task.  The task may already have left
/// the Ready state (running handoff or another thread marking it Exited), so
/// this takes the raw index rather than a `RunnableTask`.
fn queue_remove(index: usize) -> bool {
    queue_unlink(index)
}

/// Find the first eligible task in one bucket.  Within a priority the order
/// is: pinned to this CPU, unpinned last run here, then any unpinned.  The
/// three passes preserve the current affinity heuristic.
unsafe fn bucket_find(p: usize, cpu: usize) -> Option<usize> {
    if p >= PRIO_LEVELS {
        return None;
    }
    let queue = READY.get();
    let tasks = TASKS.get().cast::<Task>();
    for pass in 0..3 {
        let mut index = (*queue).heads[p];
        while index != TASK_NIL {
            let i = index as usize;
            let Task::Normal(thread) = &*tasks.add(i) else {
                return None;
            };
            let next = thread.q_next;
            if thread.queued
                && thread.q_prio as usize == p
                && thread.state == TaskState::Ready
                && !thread.on_cpu
            {
                let eligible = match pass {
                    0 => thread.affinity == Some(cpu),
                    1 => thread.affinity.is_none() && thread.cpu == cpu,
                    _ => thread.affinity.is_none(),
                };
                if eligible {
                    return Some(i);
                }
            }
            index = next;
        }
    }
    None
}

/// Highest priority bucket with an eligible task for this CPU.
fn queue_highest_for(cpu: usize) -> Option<u8> {
    let queue = READY.get();
    unsafe {
        for p in (0..PRIO_LEVELS).rev() {
            if (*queue).nonempty & (1u32 << p) == 0 {
                continue;
            }
            if bucket_find(p, cpu).is_some() {
                return Some(p as u8);
            }
        }
    }
    None
}

/// Can this CPU run any queued task?  A task pinned to another CPU does not
/// make this CPU runnable.
fn queue_has_work_for(cpu: usize) -> bool {
    queue_highest_for(cpu).is_some()
}

/// Pop the next highest-priority eligible task for this CPU.  FIFO holds
/// within one priority and one affinity pass.  The caller must hold
/// `SCHED_LOCK`.
fn queue_pop_for(cpu: usize) -> Option<RunnableTask> {
    let p = queue_highest_for(cpu)? as usize;
    let index = unsafe { bucket_find(p, cpu) }?;
    queue_unlink(index);
    Some(RunnableTask::new(index).expect("selected task is not runnable"))
}

/// Move a queued task to the bucket for its current effective priority.
/// The caller must already have updated `thread.eprio`.
fn queue_reprioritize(index: usize) {
    if !unsafe { normal(index).queued } {
        return;
    }
    queue_unlink(index);
    let runnable = RunnableTask::new(index).expect("queued task is not runnable");
    queue_push(runnable);
}

/// Send a reschedule IPI to one CPU, if it is online and not the caller.
fn kick(cpu: usize) {
    if cpu == this_cpu() {
        return;
    }
    let pc = percpu::get(cpu);
    if pc.is_null() || unsafe { (*pc).online } == 0 {
        return;
    }
    unsafe {
        apic::send_ipi_to((*pc).lapic_id as u8, apic::RESCHEDULE_VECTOR);
    }
}

fn eprio_of(index: usize) -> u8 {
    match unsafe { &*task(index) } {
        Task::Normal(thread) => thread.eprio,
        Task::Idle(_) => PRIO_IDLE,
    }
}

/// Wake a CPU whose current task is lower priority than the new arrival so a
/// boosted owner or a woken high-priority waiter does not wait for the next
/// timer tick.
fn kick_lower_priority(prio: u8, affinity: Option<usize>) {
    for cpu in 0..percpu::MAX_CPUS {
        if cpu == this_cpu() {
            continue;
        }
        if let Some(home) = affinity {
            if home != cpu {
                continue;
            }
        }
        let pc = percpu::get(cpu);
        if pc.is_null() || unsafe { (*pc).online } == 0 {
            continue;
        }
        let current = CURRENT[cpu].load(Ordering::Acquire);
        if eprio_of(current) < prio {
            kick(cpu);
        }
    }
}

/// Wake CPUs parked in the idle loop.  Called after a global enqueue; the
/// idle loop re-checks the queue after setting its bit, so a task cannot be
/// stranded between the enqueue and the halt.
fn wake_idle_cpus() {
    let idle = IDLE_CPUS.load(Ordering::Acquire);
    if idle == 0 {
        return;
    }
    let current = this_cpu();
    for cpu in 0..percpu::MAX_CPUS {
        if cpu != current && idle & (1u64 << cpu) != 0 {
            kick(cpu);
        }
    }
}

/// Set up the boot context as task 0.  Must run on the BSP before the APs are
/// released.
pub fn init() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }

    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(0) };
        *t = Task::Normal(Thread {
            id: 0,
            state: TaskState::Running,
            base_prio: PRIO_NORMAL,
            eprio: PRIO_NORMAL,
            queued: false,
            q_prio: 0,
            q_next: TASK_NIL,
            q_prev: TASK_NIL,
            rsp: 0,
            stack_top: percpu::bsp_kernel_stack_top(),
            stack_pages: 0,
            start: TaskStart::None,
            root: crate::page_table::kernel_root(),
            owns_root: false,
            aspace: ptr::null_mut(),
            cpu: 0,
            affinity: Some(0),
            on_cpu: true,
            pid: 0,
            tid: 0,
            exit_status: 0,
            force_exit: false,
            term_signal: 0,
            fs_base: 0,
            clear_child_tid: 0,
            robust_list: 0,
            robust_list_len: 0,
            futex_requeue: 0,
            futex_requeue_pending: false,
            blocked: 0,
            pending: 0,
            wait_epoch: 0,
            wake_at: 0,
            wake_seq: 0,
            last_syscall: 0,
            pi_next: TASK_NIL,
            pi_waiting: ptr::null_mut(),
            pi_ticket: 0,
        });
        IDLE_TASKS[0].store(0, Ordering::Release);
        set_current(0, 0);
        unsafe {
            init_fpu_state(0);
        }
    }
}

/// Register an AP's boot context as its idle task.  The AP stack is owned by
/// `smp`, so it is never freed by the scheduler.
///
/// # Safety
/// Must run on the AP after GS/TSS setup and after [`init`].
pub unsafe fn init_ap(cpu_index: usize, stack_top: u64) {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(
        cpu_index > 0 && cpu_index < percpu::MAX_CPUS,
        "bad AP index"
    );

    {
        let _guard = SCHED_LOCK.lock();
        match &*task(cpu_index) {
            Task::Normal(thread) if thread.state == TaskState::Unused => {}
            _ => panic!("AP task slot busy"),
        }
        *task(cpu_index) = Task::Idle(Thread {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            state: TaskState::Running,
            base_prio: PRIO_IDLE,
            eprio: PRIO_IDLE,
            queued: false,
            q_prio: 0,
            q_next: TASK_NIL,
            q_prev: TASK_NIL,
            rsp: 0,
            stack_top,
            stack_pages: 0,
            start: TaskStart::None,
            root: crate::page_table::kernel_root(),
            owns_root: false,
            aspace: ptr::null_mut(),
            cpu: cpu_index,
            affinity: Some(cpu_index),
            on_cpu: true,
            pid: 0,
            tid: 0,
            exit_status: 0,
            force_exit: false,
            term_signal: 0,
            fs_base: 0,
            clear_child_tid: 0,
            robust_list: 0,
            robust_list_len: 0,
            futex_requeue: 0,
            futex_requeue_pending: false,
            blocked: 0,
            pending: 0,
            wait_epoch: 0,
            wake_at: 0,
            wake_seq: 0,
            last_syscall: 0,
            pi_next: TASK_NIL,
            pi_waiting: ptr::null_mut(),
            pi_ticket: 0,
        });
        IDLE_TASKS[cpu_index].store(cpu_index, Ordering::Release);
        set_current(cpu_index, cpu_index);
        init_fpu_state(cpu_index);
    }
    activate_stack(cpu_index);
}

/// Update the boot task's kernel stack after the VMALLOC guard-page stack has
/// been mapped.  `stack_pages` stays zero because the boot stack is owned by
/// `main`, not by the scheduler.
pub fn set_boot_stack(top: u64) {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(0) };
        let Task::Normal(thread) = t else {
            panic!("boot task is an idle context");
        };
        thread.stack_top = top;
        thread.stack_pages = 0;
    }
    unsafe {
        activate_stack(0);
    }
}

/// Point this CPU's syscall and privilege-transition stack at `index`.
unsafe fn activate_stack(index: usize) {
    let t = (*task(index)).context();
    if t.stack_top == 0 {
        return;
    }
    let pc = percpu::current();
    if pc.is_null() {
        return;
    }
    let cpu_index = (*pc).cpu_index as usize;
    assert_eq!(t.cpu, cpu_index, "task activated on the wrong CPU");
    (*pc).kernel_rsp = t.stack_top;
    gdt::set_tss_rsp0(cpu_index, t.stack_top);
}

/// Create a runnable kernel thread on the current CPU.
///
/// # Safety
/// The scheduler must be initialized; the new thread may start on the next
/// yield and must not return a reference to stack data.
pub unsafe fn spawn(entry: fn()) -> u64 {
    spawn_on(this_cpu(), entry)
}

/// Create a runnable kernel thread pinned to `cpu`.
///
/// # Safety
/// Same requirements as [`spawn`]; `cpu` must be an online CPU index.
pub unsafe fn spawn_on(cpu: usize, entry: fn()) -> u64 {
    spawn_on_prio(cpu, entry, PRIO_NORMAL)
}

/// Spawn a kernel thread at an explicit base priority.  Used by the PI and
/// priority-bucket self-tests; production kernel threads use `spawn_on`.
pub unsafe fn spawn_on_prio(cpu: usize, entry: fn(), prio: u8) -> u64 {
    spawn_raw(
        TaskStart::Kernel(entry),
        crate::page_table::kernel_root(),
        false,
        ptr::null_mut(),
        cpu,
        0,
        0,
        0,
        0,
        true,
        prio,
    )
}

/// Create a kernel thread that runs on `root`, which must contain the shared
/// kernel half (including this crate's VMALLOC stack mapping).  The scheduler
/// owns the root and tears down its user half when the task exits.
///
/// # Safety
/// Same requirements as [`spawn`], plus: `root` must be a valid page-table
/// root with the kernel half copied and no CPU using it yet.
pub unsafe fn spawn_in(entry: fn(), root: u64) -> u64 {
    spawn_raw(
        TaskStart::Kernel(entry),
        root,
        root != crate::page_table::kernel_root(),
        ptr::null_mut(),
        this_cpu(),
        0,
        0,
        0,
        0,
        false,
        PRIO_NORMAL,
    )
}

/// Create a ring-3 task on the current CPU.  The address-space object and its
/// root stay owned by the caller; the scheduler only switches to them.
///
/// # Safety
/// `root` must contain the shared kernel half and the user mappings for
/// `rip`/`rsp`; `aspace` must remain valid until the task is destroyed by the
/// caller.  Syscall MSRs and the per-CPU GS base must already be configured.
pub unsafe fn spawn_user(
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    spawn_user_on(this_cpu(), rip, rsp, arg, root, aspace)
}

/// Create a ring-3 task pinned to `cpu`.  The address-space object and its
/// root stay owned by the caller; the scheduler only switches to them.
///
/// # Safety
/// `cpu` must be online; `root` must contain the shared kernel half and the
/// user mappings for `rip`/`rsp`; `aspace` must remain valid until the caller
/// destroys it.
pub unsafe fn spawn_user_on(
    cpu: usize,
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    spawn_user_on_prio(cpu, rip, rsp, arg, root, aspace, PRIO_NORMAL)
}

/// Create a raw ring-3 task at an explicit priority.  Used by the PI futex
/// self-test; normal user tasks use [`spawn_user_on`].
pub unsafe fn spawn_user_on_prio(
    cpu: usize,
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    prio: u8,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "user task CPU out of range");
    spawn_raw(
        TaskStart::User { rip, rsp, arg },
        root,
        false,
        aspace,
        cpu,
        0,
        0,
        0,
        0,
        true,
        prio,
    )
}

/// Create a ring-3 task that belongs to a process on `cpu`.
///
/// Process tasks stay on their home CPU for now.  The address-space lock in
/// `mm` makes page-table and VMA updates safe, and the boot smoke passes with
/// unpinned tasks, but desktop-scale unpinned threads still expose a separate
/// TLB/poll issue.  Keep process tasks pinned until that path is fixed.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; `pid` must name a live process
/// whose address space is `aspace`.
pub unsafe fn spawn_user_process_on(
    cpu: usize,
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "user task CPU out of range");
    assert!(pid != 0, "process task without a pid");
    spawn_raw(
        TaskStart::User { rip, rsp, arg },
        root,
        false,
        aspace,
        cpu,
        pid,
        pid,
        0,
        0,
        false,
        PRIO_NORMAL,
    )
}

/// Create a ring-3 task that resumes a forked user context on `cpu`.
///
/// Like [`spawn_user_process_on`], the forked task stays on its home CPU
/// until desktop-scale unpinned threads are safe.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; the context must describe a valid
/// user instruction pointer and stack in `aspace`.
pub unsafe fn spawn_forked_user_on(
    cpu: usize,
    context: crate::user::UserContext,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "forked task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "forked task CPU out of range");
    assert!(pid != 0, "forked task without a pid");
    spawn_raw(
        TaskStart::ForkedUser(context),
        root,
        false,
        aspace,
        cpu,
        pid,
        pid,
        current_fs_base(),
        0,
        false,
        PRIO_NORMAL,
    )
}

/// Create a ring-3 thread that shares `pid`'s address space and file table.
///
/// Threads stay on their home CPU for the same reason as process tasks; the
/// address-space lock already serializes page-table changes for the unpinned
/// kernel and boot-test paths.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; the context must describe a valid
/// user instruction pointer and stack in `aspace`.
pub unsafe fn spawn_thread_user_on(
    cpu: usize,
    context: crate::user::UserContext,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
    tid: u64,
    fs_base: u64,
    clear_child_tid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "thread without an address space");
    assert!(cpu < percpu::MAX_CPUS, "thread CPU out of range");
    assert!(pid != 0 && tid != 0, "thread without a pid/tid");
    spawn_raw(
        TaskStart::ForkedUser(context),
        root,
        false,
        aspace,
        cpu,
        pid,
        tid,
        fs_base,
        clear_child_tid,
        false,
        PRIO_NORMAL,
    )
}

unsafe fn spawn_raw(
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
    cpu: usize,
    pid: u64,
    tid: u64,
    fs_base: u64,
    clear_child_tid: u64,
    pin: bool,
    prio: u8,
) -> u64 {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(prio <= PRIO_MAX, "invalid task priority");
    assert!(cpu < percpu::MAX_CPUS, "task CPU out of range");

    let mut source = frames::PageSource;
    let top = vmalloc::kernel_stack(&mut source, STACK_PAGES);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    // Kernel tasks and raw ring-3 test tasks have no process table entry;
    // give them the scheduler id as their Linux TID so priority lookup and
    // PI futex ownership are well-defined.
    let tid = if tid == 0 { id } else { tid };

    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        let mut slot = None;
        for index in 1..MAX_TASKS {
            if let Task::Normal(thread) = &*tasks.add(index) {
                if thread.state == TaskState::Unused {
                    slot = Some(index);
                    break;
                }
            }
        }
        let Some(index) = slot else {
            drop(_guard);
            vmalloc::kernel_stack_free(top, STACK_PAGES);
            panic!("task table full");
        };

        let mut sp = top - 8;
        ptr::write(sp as *mut u64, task_trampoline as usize as u64);
        for _ in 0..6 {
            sp -= 8;
            ptr::write(sp as *mut u64, 0);
        }

        let parent = current_index();
        let parent_blocked = match unsafe { &*tasks.add(parent) } {
            Task::Normal(thread) => thread.blocked,
            Task::Idle(_) => panic!("spawned from an idle context"),
        };
        *tasks.add(index) = Task::Normal(Thread {
            id,
            state: TaskState::Ready,
            base_prio: prio,
            eprio: prio,
            queued: false,
            q_prio: 0,
            q_next: TASK_NIL,
            q_prev: TASK_NIL,
            rsp: sp,
            stack_top: top,
            stack_pages: STACK_PAGES,
            start,
            root,
            owns_root,
            aspace,
            cpu,
            affinity: if pin { Some(cpu) } else { None },
            on_cpu: false,
            pid,
            tid,
            exit_status: 0,
            force_exit: false,
            term_signal: 0,
            fs_base,
            clear_child_tid,
            robust_list: 0,
            robust_list_len: 0,
            futex_requeue: 0,
            futex_requeue_pending: false,
            blocked: parent_blocked,
            pending: 0,
            wait_epoch: 0,
            wake_at: 0,
            wake_seq: 0,
            last_syscall: 0,
            pi_next: TASK_NIL,
            pi_waiting: ptr::null_mut(),
            pi_ticket: 0,
        });
        init_fpu_state(index);
        if matches!(start, TaskStart::ForkedUser(_)) && pid != 0 {
            let parent = CURRENT[cpu].load(Ordering::Acquire);
            ptr::copy_nonoverlapping(
                fpu_state(parent),
                fpu_state(index),
                core::mem::size_of::<FpuState>(),
            );
        }
        let runnable = RunnableTask::new(index).expect("spawned task is not runnable");
        queue_push(runnable);
    }

    id
}

/// Change a task's hard affinity.  A Ready task is already in the global
/// queue; a Running task leaves its current CPU at the next reschedule.
pub fn migrate(task_id: u64, cpu: usize) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(cpu < percpu::MAX_CPUS, "task CPU out of range");
    if unsafe { (*percpu::get(cpu)).online } == 0 {
        return false;
    }

    let old_cpu = {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        let mut found = None;
        for index in 0..MAX_TASKS {
            if let Task::Normal(thread) = unsafe { &*tasks.add(index) } {
                if thread.id == task_id && thread.state != TaskState::Unused {
                    found = Some(index);
                    break;
                }
            }
        }
        let Some(index) = found else {
            return false;
        };
        let t = unsafe { &mut *tasks.add(index) };
        let Task::Normal(thread) = t else {
            return false;
        };
        let old = thread.cpu;
        thread.affinity = Some(cpu);
        old
    };

    // Preempt the task if it is still running elsewhere, and wake the target
    // so a Ready task is picked up promptly.
    kick(old_cpu);
    kick(cpu);
    true
}

/// Does this CPU have to switch?  A normal running task is preempted only by
/// an equal-or-higher-priority eligible task; lower priorities wait until the
/// current task blocks, yields, or is boosted.  Equal priority still
/// round-robins on the timer.  The caller must hold `SCHED_LOCK`.
fn needs_resched(cpu: usize) -> bool {
    let index = CURRENT[cpu].load(Ordering::Relaxed);
    match unsafe { &*task(index) } {
        Task::Normal(thread) => {
            if thread.state != TaskState::Running
                || matches!(thread.affinity, Some(home) if home != cpu)
            {
                return true;
            }
            match queue_highest_for(cpu) {
                Some(prio) => prio >= thread.eprio,
                None => false,
            }
        }
        Task::Idle(_) => queue_has_work_for(cpu),
    }
}

/// Wake blocked poll waiters on `cpu` whose generation changed or whose
/// deadline expired.  The caller must hold `SCHED_LOCK`.
unsafe fn wake_waiters_locked(cpu: usize) {
    let epoch = WAIT_EPOCH.load(Ordering::Acquire);
    SEEN_EPOCH[cpu].store(epoch, Ordering::Relaxed);
    if WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0 {
        return;
    }
    let now = crate::apic::pit_ticks();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(thread) = &mut *tasks.add(index) else {
            continue;
        };
        if thread.state != TaskState::Blocked
            || thread.cpu != cpu
            || thread.wait_epoch == 0
        {
            continue;
        }
        if thread.wait_epoch == epoch && (thread.wake_at == 0 || now < thread.wake_at) {
            continue;
        }
        thread.state = TaskState::Ready;
        thread.wait_epoch = 0;
        thread.wake_at = 0;
        WAITERS_CPU[cpu].fetch_sub(1, Ordering::Relaxed);
        let runnable = RunnableTask::new(index).expect("woken task is not runnable");
        queue_push(runnable);
    }
}

/// Current wait generation.  Callers snapshot this before checking readiness,
/// then pass it to [`block_current_wait`] so an event between the check and
/// the block cannot be lost.
pub fn wait_epoch() -> u64 {
    WAIT_EPOCH.load(Ordering::Acquire)
}

/// Tell the scheduler that a polled object changed state.  This only bumps a
/// generation and pokes CPUs that have blocked waiters; it never takes a
/// scheduler or object lock, so event sources may call it freely.
pub fn notify() {
    WAIT_EPOCH.fetch_add(1, Ordering::AcqRel);
    let current = this_cpu();
    for cpu in 0..percpu::MAX_CPUS {
        if cpu == current || WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let pc = percpu::get(cpu);
        if pc.is_null() || unsafe { (*pc).online } == 0 {
            continue;
        }
        unsafe {
            apic::send_ipi_to((*pc).lapic_id as u8, apic::RESCHEDULE_VECTOR);
        }
    }
}

/// Block the running task until `epoch` changes or `wake_at` passes.  Returns
/// false when the generation already changed, so the caller should re-check
/// readiness instead of sleeping.
pub fn block_current_wait(epoch: u64, wake_at: u64) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    if let Some(status) = exit_requested() {
        exit_current(status);
    }
    let (cpu, index) = {
        let _guard = SCHED_LOCK.lock();
        let cpu = this_cpu();
        let index = CURRENT[cpu].load(Ordering::Acquire);
        let t = unsafe { normal_mut(index) };
        if t.state == TaskState::Running && WAIT_EPOCH.load(Ordering::Acquire) == epoch {
            t.state = TaskState::Blocked;
            t.wait_epoch = epoch;
            t.wake_at = wake_at;
            WAITERS_CPU[cpu].fetch_add(1, Ordering::Relaxed);
            (cpu, index)
        } else {
            return false;
        }
    };
    yield_now();
    if let Some(status) = exit_requested() {
        exit_current(status);
    }

    // A waker normally clears these fields.  Clear a leftover registration
    // defensively and make the caller re-check readiness.
    let mut leftover = false;
    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { normal_mut(index) };
        if t.wait_epoch != 0 {
            t.wait_epoch = 0;
            t.wake_at = 0;
            WAITERS_CPU[cpu].fetch_sub(1, Ordering::Relaxed);
            leftover = true;
        }
    }
    !leftover
}

/// Block the running futex waiter until `wake_task` records a wake after
/// `seq` or the PIT deadline passes.  The wake sequence is checked under the
/// scheduler lock, so a waker that runs between the futex registration and
/// this call cannot be lost.
pub fn block_current_futex(seq: u64, wake_at: u64) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    if let Some(status) = exit_requested() {
        exit_current(status);
    }
    let (cpu, index) = {
        let _guard = SCHED_LOCK.lock();
        let cpu = this_cpu();
        let index = CURRENT[cpu].load(Ordering::Acquire);
        let t = unsafe { normal_mut(index) };
        if t.state != TaskState::Running || t.wake_seq != seq {
            return false;
        }
        // A nonzero wait_epoch puts the task on the timer sweep; the epoch
        // itself only matters for poll-style wakeups, which are spurious for
        // a futex and make the caller re-check the word.
        t.state = TaskState::Blocked;
        t.wait_epoch = WAIT_EPOCH.load(Ordering::Acquire);
        t.wake_at = wake_at;
        WAITERS_CPU[cpu].fetch_add(1, Ordering::Relaxed);
        (cpu, index)
    };
    yield_now();
    if let Some(status) = exit_requested() {
        exit_current(status);
    }

    // `wake_task` and the timer sweep normally clear these fields.  Clear a
    // leftover registration defensively before the caller re-checks.
    let mut leftover = false;
    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { normal_mut(index) };
        if t.wait_epoch != 0 {
            t.wait_epoch = 0;
            t.wake_at = 0;
            WAITERS_CPU[cpu].fetch_sub(1, Ordering::Relaxed);
            leftover = true;
        }
    }
    !leftover
}

/// Process local poll wakeups after a syscall or before scheduling.
pub fn poll_wakeups() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let flags = unsafe { cpu::interrupt_save_disable() };
    let cpu = this_cpu();
    let skip = WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0
        || SEEN_EPOCH[cpu].load(Ordering::Relaxed) == WAIT_EPOCH.load(Ordering::Acquire);
    unsafe {
        cpu::interrupt_restore(flags);
    }
    if skip {
        return;
    }
    let _guard = SCHED_LOCK.lock();
    let cpu = this_cpu();
    unsafe {
        wake_waiters_locked(cpu);
    }
}

/// Let a newly handed-off, higher-priority task run before returning to
/// user mode.  Called after a PI unlock has dropped all futex locks.
pub fn preempt_if_higher() {
    let cpu = this_cpu();
    let run = {
        let _guard = SCHED_LOCK.lock();
        match queue_highest_for(cpu) {
            Some(prio) => {
                let current = CURRENT[cpu].load(Ordering::Acquire);
                prio > eprio_of(current)
            }
            None => false,
        }
    };
    if run {
        yield_now();
    }
}

/// Timer-IRQ hook: switch to another runnable task when one is queued.
pub fn on_timer() {
    if !INITIALIZED.load(Ordering::Acquire) || !PREEMPT_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            wake_waiters_locked(cpu);
        }
        needs_resched(cpu)
    } {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        PREEMPTIONS_CPU[cpu].fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

/// Timer preemptions observed on one CPU.
pub fn cpu_preemptions(cpu: usize) -> u64 {
    PREEMPTIONS_CPU[cpu].load(Ordering::Relaxed)
}

/// IPI hook: run a newly queued task, or process a pending migration.
pub fn on_ipi() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            wake_waiters_locked(cpu);
        }
        needs_resched(cpu)
    } {
        yield_now();
    }
}

fn has_id(id: u64) -> bool {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = unsafe { &*tasks.add(index) }.context();
        if t.id == id && t.state != TaskState::Unused {
            return true;
        }
    }
    false
}

pub fn task_cpu(id: u64) -> Option<usize> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = unsafe { &*tasks.add(index) }.context();
        if t.id == id && t.state != TaskState::Unused {
            return Some(t.cpu);
        }
    }
    None
}

/// Release exited tasks whose last CPU is this one.
unsafe fn reap_exited_locked(cpu: usize) {
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(t) = &mut *tasks.add(index) else {
            continue;
        };
        // Never free a stack that is still current on another CPU.  A task
        // can be marked Exited before its switch completes; freeing its
        // stack there unmaps the page the switcher is about to return on.
        if t.state == TaskState::Exited && t.cpu == cpu && !t.on_cpu {
            assert!(t.stack_top != 0, "exited task without a stack");
            if crate::mm::release_lock_owner(index) {
                crate::println!(
                    "canq-x86: reaped task {index} holding MM_LOCK syscall={}",
                    t.last_syscall
                );
            }
            vmalloc::kernel_stack_free(t.stack_top, t.stack_pages);
            if t.owns_root {
                crate::page_table::teardown_user(t.root, crate::addr::HHDM_BASE);
            }
            if t.pid != 0 {
                // The task has already switched away, so a process with no
                // remaining tasks can release its address space here.  The
                // teardown itself is deferred until after `SCHED_LOCK` is
                // dropped: it takes the address-space lock, which may wait
                // with interrupts enabled.
                if let Some(aspace) =
                    crate::proc::task_reaped(t.pid, t.exit_status, t.term_signal)
                {
                    crate::mm::defer_destroy(aspace);
                }
            }
            if t.wait_epoch != 0 {
                WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
            }
            bump_generation(index);
            *tasks.add(index) = Task::EMPTY;
            EXITED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Complete a context switch: the outgoing task may now be picked up by
/// another CPU.  This must run on the CPU that performed the switch, with
/// `SCHED_LOCK` held.
unsafe fn finish_switch(cpu: usize) {
    let outgoing = PREV_TASK[cpu].load(Ordering::Acquire);
    assert_eq!(cpu, this_cpu(), "finish_switch on the wrong CPU");
    assert!(
        outgoing < MAX_TASKS,
        "finish_switch without a pending switch"
    );
    assert_eq!(
        CURRENT[cpu].load(Ordering::Acquire),
        current_index(),
        "finish_switch ran in the wrong incoming task"
    );
    if let Task::Normal(thread) = &mut *task(outgoing) {
        assert!(thread.on_cpu, "finish_switch after on_cpu was already clear");
        thread.on_cpu = false;
    }
    // One switch has exactly one finish.  A second call or a new switch
    // before this point would see the sentinel and fail the assertions.
    PREV_TASK[cpu].store(usize::MAX, Ordering::Release);
    wake_idle_cpus();
    reap_exited_locked(cpu);
}

/// Per-CPU idle context slot.  The BSP boot context is task 0; each AP uses
/// its own boot slot.
fn idle_task(cpu: usize) -> usize {
    let index = IDLE_TASKS[cpu].load(Ordering::Acquire);
    assert!(index < MAX_TASKS, "CPU has no idle context");
    index
}

/// Switch to the next runnable task (cooperative yield or timer/IPI preemption).
pub fn yield_now() {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    let flags = unsafe { cpu::interrupt_save_disable() };
    let cpu = this_cpu();
    IDLE_CPUS.fetch_and(!(1u64 << cpu), Ordering::Relaxed);
    let prev;
    let mut next_info = None;

    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        prev = CURRENT[cpu].load(Ordering::Relaxed);
        unsafe {
            wake_waiters_locked(cpu);
        }

        unsafe {
            let prev_ctx = *(*tasks.add(prev)).context();
            // The per-CPU idle context is never queued.  A normal running
            // task goes back to the global FIFO.
            if let Task::Normal(thread) = &mut *tasks.add(prev) {
                if thread.state == TaskState::Running {
                    thread.state = TaskState::Ready;
                    thread.cpu = cpu;
                    let runnable =
                        RunnableTask::new(prev).expect("running task is not runnable");
                    queue_push(runnable);
                }
            }

            if let Some(next) = queue_pop_for(cpu) {
                let next = next.index();
                if next != prev {
                    let Task::Normal(next_thread) = &mut *tasks.add(next) else {
                        panic!("idle context queued");
                    };
                    next_thread.state = TaskState::Running;
                    next_thread.cpu = cpu;
                    next_thread.on_cpu = true;
                    set_current(cpu, next);
                    next_info = Some((
                        next,
                        next_thread.rsp,
                        next_thread.root,
                        next_thread.aspace,
                        prev_ctx.root,
                        prev_ctx.aspace,
                    ));
                } else if let Task::Normal(thread) = &mut *tasks.add(prev) {
                    thread.state = TaskState::Running;
                }
            } else {
                let idle = idle_task(cpu);
                let idle_running = matches!(&*tasks.add(idle), Task::Idle(thread) if thread.state == TaskState::Running);
                let prev_running = matches!(&*tasks.add(prev), Task::Normal(thread) if thread.state == TaskState::Running);
                if prev != idle && !prev_running && idle_running {
                    // A blocked or exited task may be the only user context
                    // on this CPU.  Fall back to the per-CPU idle context
                    // instead of returning into the blocked task.
                    let Task::Idle(idle_thread) = &*tasks.add(idle) else {
                        panic!("idle slot is not an idle context");
                    };
                    let prev_ctx = *(*tasks.add(prev)).context();
                    set_current(cpu, idle);
                    next_info = Some((
                        idle,
                        idle_thread.rsp,
                        idle_thread.root,
                        idle_thread.aspace,
                        prev_ctx.root,
                        prev_ctx.aspace,
                    ));
                }
            }
        }
    }

    if let Some((next, next_rsp, next_root, next_aspace, prev_root, prev_aspace)) = next_info {
        unsafe {
            activate_stack(next);
        }
        assert_eq!(
            PREV_TASK[cpu].load(Ordering::Acquire),
            usize::MAX,
            "CPU started a switch with an unfinished handoff"
        );
        PREV_TASK[cpu].store(prev, Ordering::Release);
        mm::switch_to(prev_aspace, next_aspace);
        if next_root != prev_root {
            unsafe {
                cpu::write_cr3(next_root);
            }
        }
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        SWITCHES_CPU[cpu].fetch_add(1, Ordering::Relaxed);
        unsafe {
            (*task(prev)).context_mut().fs_base = cpu::read_fs_base();
            cpu::write_fs_base((*task(next)).context().fs_base);
            asm!("fxsave64 [{}]", in(reg) fpu_state(prev), options(nostack));
            asm!("fxrstor64 [{}]", in(reg) fpu_state(next), options(nostack));
            task_context_switch(
                ptr::addr_of_mut!((*task(prev)).context_mut().rsp),
                next_rsp,
            );
        }
        // The task may have been resumed on another CPU.  The outgoing task
        // and the stack to reap belong to the CPU that performed this switch,
        // not to the CPU this task was on before it was preempted.
        let resumed_cpu = this_cpu();
        {
            let _guard = SCHED_LOCK.lock();
            unsafe {
                finish_switch(resumed_cpu);
            }
        }
        unsafe {
            crate::mm::run_deferred();
        }
    }

    unsafe {
        cpu::interrupt_restore(flags);
    }
}

/// Entry point for a new task after the initial context switch.
#[no_mangle]
pub extern "C" fn task_start() -> ! {
    let cpu = this_cpu();
    {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            finish_switch(cpu);
        }
    }
    unsafe {
        crate::mm::run_deferred();
    }
    let index = current_index();
    match unsafe { normal(index).start } {
        TaskStart::Kernel(entry) => entry(),
        TaskStart::User { rip, rsp, arg } => unsafe { crate::user::enter_user(rip, rsp, arg) },
        TaskStart::ForkedUser(context) => unsafe { crate::user::enter_forked(context) },
        TaskStart::None => {}
    }
    exit_current(0)
}

/// Mark the current task as exited with `status` and switch away.
/// Exit because `sig` terminated this task; wait4 reports the raw signal.
pub fn exit_current_signal(sig: u64) -> ! {
    let index = current_index();
    unsafe {
        normal_mut(index).term_signal = sig;
    }
    exit_current(128 + sig as i64)
}

pub fn exit_current(status: i64) -> ! {
    let index = current_index();
    let clear = unsafe { normal(index).clear_child_tid };
    if clear != 0 {
        unsafe {
            crate::user::clear_child_tid(clear);
        }
    }
    // Walk the robust list before the address space is current-teardown
    // material: normal robust futexes need OWNER_DIED and a wakeup, while PI
    // futexes in the same list are handled by pi_task_exit below.
    let robust = unsafe { normal(index).robust_list };
    unsafe {
        if robust != 0 {
            crate::user::robust_list_exit(current_tid() as u32, robust);
        }
    }
    // Release PI futex waiters/ownership while this task's address space is
    // still current so the owner-death handoff can update the user word.
    // A task killed while blocked never returns through the futex syscall,
    // so its normal futex waiter entry must be removed here as well.
    unsafe {
        crate::user::futex_task_exit(current_task_id());
        crate::user::pi_task_exit(current_tid() as u32);
    }
    let last_syscall = unsafe { normal(index).last_syscall };
    if crate::mm::release_lock_owner(index) {
        crate::println!(
            "canq-x86: task {index} exited holding MM_LOCK syscall={last_syscall}"
        );
    }
    {
        let _guard = SCHED_LOCK.lock();
        queue_remove(index);
        unsafe {
            let t = normal_mut(index);
            if t.wait_epoch != 0 {
                t.wait_epoch = 0;
                t.wake_at = 0;
                WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
            }
            t.exit_status = status;
            t.state = TaskState::Exited;
        }
    }
    yield_now();

    crate::println!("canq-x86: task {index} exited with no runnable task");
    cpu::halt()
}

/// Exit status requested by `exit_group` for the running thread, if any.
///
/// Callers must be at a safe point: returning to user mode after the syscall
/// or interrupt has released every kernel lock it took.
pub fn exit_requested() -> Option<i64> {
    if !INITIALIZED.load(Ordering::Acquire) {
        return None;
    }
    let _guard = SCHED_LOCK.lock();
    let index = current_index();
    if index >= MAX_TASKS {
        return None;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) if t.force_exit => Some(t.exit_status),
        _ => None,
    }
}

/// FS base of the running task.
pub fn set_current_syscall(nr: u64) {
    let index = current_index();
    unsafe {
        normal_mut(index).last_syscall = nr;
    }
}

/// Mark the syscall as returned so a task dump only shows syscalls that are
/// currently in progress.
pub fn clear_current_syscall() {
    let index = current_index();
    unsafe {
        normal_mut(index).last_syscall = 0;
    }
}

/// Print a compact task table to the serial console.
pub fn dump() {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let (kind, t) = match unsafe { &*tasks.add(index) } {
            Task::Normal(thread) => ("normal", thread),
            Task::Idle(thread) => ("idle", thread),
        };
        if t.state == TaskState::Unused {
            continue;
        }
        crate::println!(
            "canq-ps: task={index} kind={kind} id={} pid={} tid={} state={:?} cpu={} syscall={} rsp={:#x}",
            t.id,
            t.pid,
            t.tid,
            t.state,
            t.cpu,
            t.last_syscall,
            t.rsp
        );
    }
}

pub fn current_fs_base() -> u64 {
    let index = current_index();
    unsafe { normal(index).fs_base }
}

/// Address space recorded in the running task's thread slot.  This is the
/// only authoritative pointer for user-memory access.  Idle and kernel
/// threads return null: they have no user mappings and must not perform user
/// copies on behalf of another process.
pub fn current_aspace() -> *mut crate::mm::AddressSpace {
    let pc = unsafe { crate::percpu::current() };
    if pc.is_null() {
        return core::ptr::null_mut();
    }
    let index = unsafe { crate::percpu::current_task() };
    if index >= MAX_TASKS {
        return core::ptr::null_mut();
    }
    match unsafe { &*task(index) } {
        Task::Normal(thread) => thread.aspace,
        Task::Idle(_) => core::ptr::null_mut(),
    }
}

/// Update the running task's FS base after arch_prctl.
/// Set the `CLONE_CHILD_CLEARTID` address of the running task.
pub fn set_current_clear_child_tid(addr: u64) {
    let index = current_index();
    unsafe {
        normal_mut(index).clear_child_tid = addr;
    }
}

/// Store the robust-list head for the running thread.
pub fn set_current_robust_list(head: u64, len: u64) {
    let index = current_index();
    unsafe {
        let t = normal_mut(index);
        t.robust_list = head;
        t.robust_list_len = len;
    }
}

/// Robust-list head and length for a live thread id.
pub fn robust_list_for_tid(tid: u64) -> Option<(u64, u64)> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        if let Task::Normal(t) = unsafe { &*tasks.add(index) } {
            if t.tid == tid && t.state != TaskState::Unused {
                return Some((t.robust_list, t.robust_list_len));
            }
        }
    }
    None
}

/// Set the PI requeue target for `task`.  Called by CMP_REQUEUE_PI before
/// waking the waiter.
pub fn set_futex_requeue(task: u64, uaddr: u64) -> bool {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        if let Task::Normal(t) = unsafe { &mut *tasks.add(index) } {
            if t.id == task && t.state != TaskState::Unused {
                t.futex_requeue = uaddr;
                t.futex_requeue_pending = true;
                return true;
            }
        }
    }
    false
}

/// Consume the running task's PI requeue target.
pub fn take_futex_requeue() -> Option<u64> {
    let _guard = SCHED_LOCK.lock();
    let index = current_index();
    let t = unsafe { normal_mut(index) };
    if t.futex_requeue_pending {
        t.futex_requeue_pending = false;
        Some(t.futex_requeue)
    } else {
        None
    }
}

/// Blocked signal mask of the running task.
pub fn current_blocked() -> u64 {
    let index = current_index();
    unsafe { normal(index).blocked }
}

pub fn set_current_blocked(mask: u64) {
    let index = current_index();
    unsafe {
        normal_mut(index).blocked = mask & !((1u64 << 8) | (1u64 << 18));
    }
}

/// Pending thread-directed signals for `tid`.
pub fn thread_pending(tid: u64) -> u64 {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(t) = (unsafe { &*tasks.add(index) }) else {
            continue;
        };
        if t.tid == tid && t.state != TaskState::Unused && t.state != TaskState::Exited {
            return t.pending;
        }
    }
    0
}

/// Consume the lowest pending unblocked thread-directed signal for `tid`.
pub fn take_thread_pending(tid: u64, blocked: u64) -> Option<u64> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(t) = (unsafe { &mut *tasks.add(index) }) else {
            continue;
        };
        if t.tid != tid || t.state == TaskState::Unused || t.state == TaskState::Exited {
            continue;
        }
        let ready = t.pending & !blocked;
        if ready == 0 {
            return None;
        }
        let sig = ready.trailing_zeros() + 1;
        t.pending &= !(1u64 << (sig - 1));
        return Some(sig as u64);
    }
    None
}

/// Consume the lowest thread-directed signal selected by `mask`.
pub fn take_thread_pending_mask(tid: u64, mask: u64) -> Option<u64> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(t) = (unsafe { &mut *tasks.add(index) }) else {
            continue;
        };
        if t.tid != tid || t.state == TaskState::Unused || t.state == TaskState::Exited {
            continue;
        }
        let ready = t.pending & mask;
        if ready == 0 {
            return None;
        }
        let sig = ready.trailing_zeros() + 1;
        t.pending &= !(1u64 << (sig - 1));
        return Some(sig as u64);
    }
    None
}

/// Queue a thread-directed signal and wake the target if it sleeps.
pub fn queue_thread_signal(tid: u64, sig: u64) -> bool {
    if sig == 0 || sig > 64 {
        return false;
    }
    let mut found = false;
    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            let Task::Normal(t) = (unsafe { &mut *tasks.add(index) }) else {
                continue;
            };
            if t.tid != tid || t.state == TaskState::Unused || t.state == TaskState::Exited {
                continue;
            }
            t.pending |= 1u64 << (sig - 1);
            found = true;
            if t.state == TaskState::Blocked {
                // Match wake_task's sequencing so futex waiters leave their
                // wait and deliver the signal at syscall exit.
                t.wake_seq = t.wake_seq.wrapping_add(1);
                t.state = TaskState::Ready;
                if t.wait_epoch != 0 {
                    t.wait_epoch = 0;
                    t.wake_at = 0;
                    WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
                }
                let runnable = RunnableTask::new(index).expect("woken task is not runnable");
                queue_push(runnable);
            }
            break;
        }
    }
    found
}

/// Thread-group id owning `tid`.
pub fn pid_for_tid(tid: u64) -> Option<u64> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let Task::Normal(t) = (unsafe { &*tasks.add(index) }) else {
            continue;
        };
        if t.tid == tid && t.state != TaskState::Unused && t.state != TaskState::Exited {
            return Some(t.pid);
        }
    }
    None
}

/// Discard thread-directed pending signals after a successful exec.
pub fn clear_current_pending() {
    let index = current_index();
    unsafe {
        normal_mut(index).pending = 0;
    }
}

pub fn set_current_fs_base(base: u64) {
    let index = current_index();
    unsafe {
        normal_mut(index).fs_base = base;
    }
}

/// Owning process of the running task, or 0 for kernel/raw user tasks.
pub fn current_pid() -> u64 {
    let index = current_index();
    unsafe { normal(index).pid }
}

/// Scheduler id of the running task.
pub fn current_task_id() -> u64 {
    let index = current_index();
    unsafe { normal(index).id }
}

/// Thread id of the running task.
pub fn current_tid() -> u64 {
    let index = current_index();
    unsafe { normal(index).tid }
}

fn task_index_for_tid_locked(tid: u64) -> Option<usize> {
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        if let Task::Normal(t) = unsafe { &*tasks.add(index) } {
            if t.tid == tid && t.state != TaskState::Unused {
                return Some(index);
            }
        }
    }
    None
}

/// Index of the running task.
pub fn current_task_index() -> usize {
    current_index()
}

/// Look up a live normal task by Linux TID.
pub fn index_for_tid(tid: u64) -> Option<usize> {
    if tid == 0 {
        return None;
    }
    let _guard = SCHED_LOCK.lock();
    task_index_for_tid_locked(tid)
}

/// Linux TID of a live normal task slot.
pub fn tid_for_index(index: usize) -> Option<u64> {
    if index >= MAX_TASKS {
        return None;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) if t.state != TaskState::Unused => Some(t.tid),
        _ => None,
    }
}

/// Scheduler id of a live normal task slot.
pub fn id_for_index(index: usize) -> Option<u64> {
    if index >= MAX_TASKS {
        return None;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) if t.state != TaskState::Unused => Some(t.id),
        _ => None,
    }
}

/// Effective priority of a task slot, used by turnstile waiter ordering.
pub fn effective_priority_index(index: usize) -> u8 {
    if index >= MAX_TASKS {
        return 0;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) if t.state != TaskState::Unused => t.eprio,
        _ => 0,
    }
}

/// Next task in a turnstile waiter list.
pub fn pi_next(index: usize) -> u16 {
    if index >= MAX_TASKS {
        return TASK_NIL;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) => t.pi_next,
        _ => TASK_NIL,
    }
}

/// Link a task into a turnstile waiter list.
pub fn set_pi_next(index: usize, next: u16) {
    assert!(index < MAX_TASKS, "PI waiter index out of range");
    if let Task::Normal(t) = unsafe { &mut *task(index) } {
        t.pi_next = next;
    }
}

/// Turnstile this task is blocked on.
pub fn pi_waiting(index: usize) -> *mut crate::turnstile::Turnstile {
    if index >= MAX_TASKS {
        return ptr::null_mut();
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) => t.pi_waiting,
        _ => ptr::null_mut(),
    }
}

/// Record the turnstile this task is blocked on.
pub fn set_pi_waiting(index: usize, turnstile: *mut crate::turnstile::Turnstile) {
    assert!(index < MAX_TASKS, "PI waiter index out of range");
    if let Task::Normal(t) = unsafe { &mut *task(index) } {
        t.pi_waiting = turnstile;
    }
}

/// FIFO ticket assigned when this task entered a turnstile.
pub fn pi_ticket(index: usize) -> u64 {
    if index >= MAX_TASKS {
        return 0;
    }
    match unsafe { &*task(index) } {
        Task::Normal(t) => t.pi_ticket,
        _ => 0,
    }
}

/// Assign a FIFO ticket before enqueueing this task on a turnstile.
pub fn set_pi_ticket(index: usize, ticket: u64) {
    assert!(index < MAX_TASKS, "PI waiter index out of range");
    if let Task::Normal(t) = unsafe { &mut *task(index) } {
        t.pi_ticket = ticket;
    }
}

/// Static (base) priority of a live task.  Used by the PI futex code when it
/// recomputes an owner after a donation.
pub fn base_priority(tid: u64) -> Option<u8> {
    let _guard = SCHED_LOCK.lock();
    task_index_for_tid_locked(tid).map(|index| unsafe { normal(index).base_prio })
}

/// Effective priority of a live task by scheduler id, for self-tests.
pub fn effective_priority(id: u64) -> Option<u8> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        if let Task::Normal(t) = unsafe { &*tasks.add(index) } {
            if t.id == id && t.state != TaskState::Unused {
                return Some(t.eprio);
            }
        }
    }
    None
}

/// Set a task's effective priority to `prio` (clamped to its base priority).
/// PI restore uses this after recomputing the highest remaining waiter.
pub fn set_effective_priority(tid: u64, prio: u8) -> bool {
    let _guard = SCHED_LOCK.lock();
    let Some(index) = task_index_for_tid_locked(tid) else {
        return false;
    };
    let t = unsafe { normal_mut(index) };
    let new = core::cmp::max(t.base_prio, prio).min(PRIO_MAX);
    if new != t.eprio {
        t.eprio = new;
        queue_reprioritize(index);
    }
    true
}

/// Mark the running task blocked and switch away.  A waker must call
/// [`wake_task`] to queue it again.
pub fn current_wake_seq() -> u64 {
    let index = current_index();
    let _guard = SCHED_LOCK.lock();
    unsafe { normal(index).wake_seq }
}

/// Block the current futex waiter unless a wake was recorded after `seq` was
/// snapshotted.  `wake_task` bumps the sequence even while the waiter is
/// still Running, closing the registration/block window.
pub fn block_current_wake_seq(seq: u64) {
    if let Some(status) = exit_requested() {
        exit_current(status);
    }
    let index = current_index();
    {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            let t = normal_mut(index);
            if t.wake_seq != seq {
                return;
            }
            if t.state == TaskState::Running {
                t.state = TaskState::Blocked;
            } else {
                return;
            }
        }
    }
    yield_now();
    if let Some(status) = exit_requested() {
        exit_current(status);
    }
}

/// Wake a blocked task by id, queueing it on its pinned CPU.
pub fn wake_task(id: u64) -> bool {
    let mut found = false;
    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            let Task::Normal(t) = (unsafe { &mut *tasks.add(index) }) else {
                continue;
            };
            if t.id == id && t.state != TaskState::Unused {
                // Record the wake even if the waiter has not reached
                // block_current yet.  It checks this sequence under the
                // scheduler lock before sleeping.
                t.wake_seq = t.wake_seq.wrapping_add(1);
                if t.state == TaskState::Blocked {
                    t.state = TaskState::Ready;
                    if t.wait_epoch != 0 {
                        t.wait_epoch = 0;
                        t.wake_at = 0;
                        WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
                    }
                    let runnable = RunnableTask::new(index).expect("woken task is not runnable");
                    queue_push(runnable);
                }
                found = true;
                break;
            }
        }
    }
    found
}

/// Wake every blocked task belonging to `pid` (SIGCONT / SIGKILL).
pub fn wake_pid(pid: u64) -> usize {
    let mut ids = [0u64; MAX_TASKS];
    let mut count = 0;
    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            let Task::Normal(t) = (unsafe { &*tasks.add(index) }) else {
                continue;
            };
            if t.pid == pid && t.state == TaskState::Blocked {
                ids[count] = t.id;
                count += 1;
            }
        }
    }
    for id in &ids[..count] {
        wake_task(*id);
    }
    count
}

/// Ask every other task of the running process to exit.
///
/// No sibling is marked `Exited` here.  A Running or Ready thread may still
/// be inside a syscall holding `MM_LOCK` or another kernel lock, and a
/// Blocked thread may own a PI futex or be registered in the PI/normal futex
/// waiter tables.  Both need to run `exit_current` in their own context:
/// Running/Ready threads reach the return-to-user check, and Blocked threads
/// are woken so their blocking helper can exit them after the syscall frame
/// has released its locks.
pub fn exit_other_threads(status: i64) {
    let pid = current_pid();
    if pid == 0 {
        return;
    }
    let mut wake_cpus = [false; percpu::MAX_CPUS];
    let mut wake_ids = [0u64; MAX_TASKS];
    let mut wake_count = 0usize;
    {
        let _guard = SCHED_LOCK.lock();
        let cpu = this_cpu();
        let current = CURRENT[cpu].load(Ordering::Acquire);
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            if index == current {
                continue;
            }
            let Task::Normal(t) = (unsafe { &mut *tasks.add(index) }) else {
                continue;
            };
            if t.pid != pid || t.state == TaskState::Unused {
                continue;
            }
            t.exit_status = status;
            match t.state {
                TaskState::Running | TaskState::Ready => {
                    t.force_exit = true;
                    if t.state == TaskState::Running {
                        wake_cpus[t.cpu] = true;
                    }
                }
                TaskState::Blocked => {
                    t.force_exit = true;
                    if wake_count < wake_ids.len() {
                        wake_ids[wake_count] = t.id;
                        wake_count += 1;
                    }
                    wake_cpus[t.cpu] = true;
                }
                TaskState::Unused | TaskState::Exited => {}
            }
        }
    }
    // Waking bumps wake_seq and clears any poll registration, so a thread
    // blocked in futex_wait/lock_pi cannot miss the exit request.
    for &id in &wake_ids[..wake_count] {
        wake_task(id);
    }
    let cpu = this_cpu();
    for (index, needed) in wake_cpus.iter().enumerate() {
        if *needed && index != cpu {
            kick(index);
        }
    }
}

/// Update the page-table root recorded for the running task.
pub fn set_current_root(root: u64) {
    {
        let _guard = SCHED_LOCK.lock();
        let cpu = this_cpu();
        let index = CURRENT[cpu].load(Ordering::Acquire);
        unsafe {
            normal_mut(index).root = root;
        }
    }
}

/// Per-CPU idle loop: yield queued work, then wait for the next interrupt.
///
/// The boot context that enters this loop becomes the CPU's idle context.
/// It is pinned to this CPU and is never put on the global queue; `yield_now`
/// and `queue_push` enforce that.
pub fn idle() -> ! {
    let cpu = this_cpu();
    {
        let _guard = SCHED_LOCK.lock();
        let index = CURRENT[cpu].load(Ordering::Acquire);
        // The boot context may still have a queue entry from the last
        // no-next fallback in yield_now.  It must not survive the conversion
        // to an idle context.  AP contexts are already Idle here.
        if matches!(unsafe { &*task(index) }, Task::Normal(_)) {
            queue_remove(index);
        }
        let t = unsafe { &mut *task(index) };
        let mut thread = *t.context();
        thread.state = TaskState::Running;
        thread.affinity = None;
        thread.on_cpu = true;
        *t = Task::Idle(thread);
    }

    loop {
        yield_now();
        crate::vmalloc::reclaim_delayed();
        crate::slab_kernel::reclaim_if_low();
        crate::oom::poll();
        let cpu = this_cpu();
        let bit = 1u64 << cpu;
        IDLE_CPUS.fetch_or(bit, Ordering::AcqRel);
        let work = {
            let _guard = SCHED_LOCK.lock();
            queue_has_work_for(cpu)
        };
        if work {
            IDLE_CPUS.fetch_and(!bit, Ordering::AcqRel);
            continue;
        }
        unsafe {
            asm!("sti", "hlt", options(nomem, nostack, preserves_flags));
        }
        IDLE_CPUS.fetch_and(!bit, Ordering::AcqRel);
    }
}

/// Enable timer-driven preemption on this CPU.
pub fn enable_preemption() {
    PREEMPT_ENABLED.store(true, Ordering::Release);
}

pub fn preemptions() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

/// Context switches performed on one CPU.
pub fn cpu_switches(cpu: usize) -> u64 {
    SWITCHES_CPU[cpu].load(Ordering::Relaxed)
}

/// Number of tasks fully switched away and reaped.
pub fn exited() -> u64 {
    EXITED.load(Ordering::Relaxed)
}

static COUNTER_A: AtomicU64 = AtomicU64::new(0);
static COUNTER_B: AtomicU64 = AtomicU64::new(0);
static COUNTER_C: AtomicU64 = AtomicU64::new(0);
static CR3_OK: AtomicBool = AtomicBool::new(false);
static PRIVATE_ROOT: AtomicU64 = AtomicU64::new(0);

fn worker_a() {
    for _ in 0..3 {
        COUNTER_A.fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

fn worker_b() {
    for _ in 0..3 {
        COUNTER_B.fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

fn worker_cr3() {
    if unsafe { cpu::read_cr3() } == PRIVATE_ROOT.load(Ordering::Acquire) {
        CR3_OK.store(true, Ordering::Release);
    }
    COUNTER_C.fetch_add(1, Ordering::Relaxed);
    yield_now();
}

/// Spawn cooperative workers, round-robin them, and verify stack/root
/// reclamation.  Runs on the BSP before the AP task test.
pub fn self_test() {
    init();
    let before_exited = EXITED.load(Ordering::Acquire);
    let id_a = unsafe { spawn(worker_a) };
    let id_b = unsafe { spawn(worker_b) };

    let private_root = frames::alloc_frame().expect("task self-test: private root");
    unsafe {
        crate::page_table::zero_frame(crate::addr::HHDM_BASE, private_root);
        crate::page_table::copy_kernel_half(
            private_root,
            crate::page_table::kernel_root(),
            crate::addr::HHDM_BASE,
        );
    }
    PRIVATE_ROOT.store(private_root, Ordering::Release);
    let id_c = unsafe { spawn_in(worker_cr3, private_root) };

    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 3 {
        yield_now();
    }

    assert_eq!(COUNTER_A.load(Ordering::Relaxed), 3, "worker A counter");
    assert_eq!(COUNTER_B.load(Ordering::Relaxed), 3, "worker B counter");
    assert_eq!(COUNTER_C.load(Ordering::Relaxed), 1, "worker C counter");
    assert!(
        CR3_OK.load(Ordering::Acquire),
        "worker C did not run on its private root"
    );
    assert_eq!(
        frames::refs(private_root),
        0,
        "private root was not reclaimed"
    );
    assert!(!has_id(id_a), "worker A stack not reclaimed");
    assert!(!has_id(id_b), "worker B stack not reclaimed");
    assert!(!has_id(id_c), "worker C stack not reclaimed");

    crate::println!(
        "canq-x86: task self-test ok: ids={id_a},{id_b},{id_c} a=3 b=3 c=1 switches={} cr3=private stacks reclaimed",
        SWITCHES.load(Ordering::Relaxed)
    );
}

static PRIO_TEST_DONE: AtomicBool = AtomicBool::new(false);

fn priority_worker() {
    PRIO_TEST_DONE.store(true, Ordering::Release);
}

/// Spawn a low-priority task, boost it while it is still queued, and verify
/// the bucket move makes it run.  The caller keeps running, so the worker
/// cannot have started before the boost.
pub fn priority_self_test() {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    PRIO_TEST_DONE.store(false, Ordering::Release);
    let before_exited = EXITED.load(Ordering::Acquire);
    let worker = unsafe { spawn_on_prio(0, priority_worker, PRIO_LOW) };
    assert!(
        set_effective_priority(worker, PRIO_HIGH),
        "could not boost queued worker"
    );
    yield_now();
    assert!(
        PRIO_TEST_DONE.load(Ordering::Acquire),
        "boosted queued worker did not run"
    );

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 1 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("boosted worker stack was not reclaimed");
        }
        yield_now();
    }
    assert!(
        effective_priority(worker).is_none(),
        "boosted worker was not reaped"
    );
    crate::println!("canq-x86: priority bucket self-test ok: task={worker} low->high");
}

static STOP_SPINNER: AtomicBool = AtomicBool::new(false);
static SPIN_TIMEOUT: AtomicBool = AtomicBool::new(false);
static SPIN_COUNT: AtomicU64 = AtomicU64::new(0);

fn spinner() {
    cpu::interrupts_enable();
    let start = cpu::rdtsc();
    while !STOP_SPINNER.load(Ordering::Acquire) {
        SPIN_COUNT.fetch_add(1, Ordering::Relaxed);
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            SPIN_TIMEOUT.store(true, Ordering::Release);
            break;
        }
        core::hint::spin_loop();
    }
}

/// Verify that the BSP timer interrupt preempts a CPU-bound kernel thread.
/// The timer is already running when this is called.
pub fn preempt_self_test() {
    init();
    enable_preemption();

    let before_exited = EXITED.load(Ordering::Acquire);
    let before_preempt = PREEMPTIONS.load(Ordering::Acquire);
    STOP_SPINNER.store(false, Ordering::Release);
    SPIN_TIMEOUT.store(false, Ordering::Release);
    SPIN_COUNT.store(0, Ordering::Relaxed);

    let id = unsafe { spawn(spinner) };
    let start = cpu::rdtsc();
    while PREEMPTIONS
        .load(Ordering::Acquire)
        .wrapping_sub(before_preempt)
        < 2
        && !SPIN_TIMEOUT.load(Ordering::Acquire)
    {
        if cpu::rdtsc().wrapping_sub(start) > 15_000_000_000 {
            break;
        }
        yield_now();
    }

    let observed = PREEMPTIONS
        .load(Ordering::Acquire)
        .wrapping_sub(before_preempt);
    STOP_SPINNER.store(true, Ordering::Release);
    while EXITED.load(Ordering::Acquire) == before_exited {
        yield_now();
    }

    assert!(!SPIN_TIMEOUT.load(Ordering::Acquire), "spinner timed out");
    assert!(observed >= 2, "timer did not preempt the kernel thread");
    assert!(
        SPIN_COUNT.load(Ordering::Relaxed) != 0,
        "spinner did not run"
    );
    assert!(!has_id(id), "spinner stack not reclaimed");

    crate::println!(
        "canq-x86: preempt self-test ok: id={id} preemptions={observed} total={} spins={}",
        preemptions(),
        SPIN_COUNT.load(Ordering::Relaxed)
    );
}

static AP_RAN: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_LAPIC: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
static AP_TIMER_OK: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_PREEMPTED: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_DONE: AtomicU64 = AtomicU64::new(0);
static AP_TARGET: AtomicU64 = AtomicU64::new(0);

/// A peer pinned to the same AP as `ap_worker`.  A lone CPU-bound task is not
/// preempted when nothing else is runnable, so the peer keeps a second entry
/// in the run queue and makes the timer-switch test meaningful.
fn ap_peer() {
    cpu::interrupts_enable();
    while AP_DONE.load(Ordering::Acquire) < AP_TARGET.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
}

fn ap_worker() {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        return;
    }
    let cpu = unsafe { (*pc).cpu_index as usize };
    if cpu == 0 || cpu >= percpu::MAX_CPUS {
        return;
    }
    AP_LAPIC[cpu].store(unsafe { (*pc).lapic_id }, Ordering::Release);

    let preempt_before = cpu_preemptions(cpu);
    let tick_before = apic::ticks();
    cpu::interrupts_enable();
    let tsc_start = cpu::rdtsc();
    while apic::ticks().wrapping_sub(tick_before) < 2 {
        if cpu::rdtsc().wrapping_sub(tsc_start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
    let timer_ok = apic::ticks().wrapping_sub(tick_before) >= 2;
    let was_preempted = cpu_preemptions(cpu).wrapping_sub(preempt_before) != 0;

    AP_TIMER_OK[cpu].store(timer_ok, Ordering::Release);
    AP_PREEMPTED[cpu].store(was_preempted, Ordering::Release);
    AP_RAN[cpu].store(true, Ordering::Release);
    AP_DONE.fetch_add(1, Ordering::Release);
}

/// Spawn one pinned kernel thread per AP and verify each one runs on the
/// expected CPU and is reaped by that CPU's idle task.
pub fn ap_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(
        ap_count < percpu::MAX_CPUS,
        "too many APs for the task test"
    );

    let before_exited = EXITED.load(Ordering::Acquire);
    AP_DONE.store(0, Ordering::Release);
    AP_TARGET.store(ap_count as u64, Ordering::Release);
    for cpu in 1..=ap_count {
        AP_RAN[cpu].store(false, Ordering::Release);
        AP_LAPIC[cpu].store(0, Ordering::Release);
        AP_TIMER_OK[cpu].store(false, Ordering::Release);
        AP_PREEMPTED[cpu].store(false, Ordering::Release);
        unsafe {
            spawn_on(cpu, ap_peer);
            spawn_on(cpu, ap_worker);
        }
    }

    let start = cpu::rdtsc();
    while AP_DONE.load(Ordering::Acquire) < ap_count as u64 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    let start = cpu::rdtsc();
    while EXITED
        .load(Ordering::Acquire)
        .saturating_sub(before_exited)
        < (ap_count * 2) as u64
    {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    assert_eq!(
        AP_DONE.load(Ordering::Acquire),
        ap_count as u64,
        "not all AP tasks ran"
    );
    for cpu in 1..=ap_count {
        assert!(
            AP_RAN[cpu].load(Ordering::Acquire),
            "AP {cpu} did not run its task"
        );
        let expected = unsafe { (*percpu::get(cpu)).lapic_id };
        assert_eq!(
            AP_LAPIC[cpu].load(Ordering::Acquire),
            expected,
            "AP {cpu} ran on the wrong LAPIC"
        );
        assert!(
            AP_TIMER_OK[cpu].load(Ordering::Acquire),
            "AP {cpu} timer did not tick"
        );
        assert!(
            AP_PREEMPTED[cpu].load(Ordering::Acquire),
            "AP {cpu} task was not timer-preempted"
        );
    }
    assert!(
        EXITED
            .load(Ordering::Acquire)
            .saturating_sub(before_exited)
            >= (ap_count * 2) as u64,
        "AP task stacks were not reaped"
    );

    crate::println!(
        "canq-x86: ap task self-test ok: cpus={ap_count} timer=yes preempted=yes switches={}",
        SWITCHES.load(Ordering::Relaxed)
    );
}

static MIG_RUNS: AtomicU64 = AtomicU64::new(0);
static MIG_FIRST: AtomicU64 = AtomicU64::new(0);
static MIG_SECOND: AtomicU64 = AtomicU64::new(0);
static MIG_DONE: AtomicBool = AtomicBool::new(false);

fn migration_worker() {
    let cpu = this_cpu() as u64;
    if MIG_RUNS.fetch_add(1, Ordering::Relaxed) == 0 {
        MIG_FIRST.store(cpu, Ordering::Release);
        yield_now();
    }
    MIG_SECOND.store(this_cpu() as u64, Ordering::Release);
    MIG_DONE.store(true, Ordering::Release);
}

/// Run a worker on the BSP, let it yield, migrate it while Ready, and verify
/// it resumes on the AP.
pub fn migration_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    MIG_RUNS.store(0, Ordering::Relaxed);
    MIG_FIRST.store(u64::MAX, Ordering::Release);
    MIG_SECOND.store(u64::MAX, Ordering::Release);
    MIG_DONE.store(false, Ordering::Release);
    let before_exited = EXITED.load(Ordering::Acquire);

    let id = unsafe { spawn_on(0, migration_worker) };
    yield_now();
    assert!(migrate(id, 1), "could not migrate the ready worker");
    let start = cpu::rdtsc();
    while !MIG_DONE.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("migrated worker did not finish");
        }
        core::hint::spin_loop();
    }

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 1 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    let first = MIG_FIRST.load(Ordering::Acquire);
    let second = MIG_SECOND.load(Ordering::Acquire);
    assert_eq!(first, 0, "worker did not start on the BSP");
    assert_eq!(second, 1, "worker did not resume on the AP");
    assert!(
        EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) >= 1,
        "migrated worker stack was not reaped"
    );

    crate::println!("canq-x86: migration self-test ok: task={id} first=0 second=1");
}

static RUN_MIG_STARTED: AtomicBool = AtomicBool::new(false);
static RUN_MIG_GO: AtomicBool = AtomicBool::new(false);
static RUN_MIG_DONE: AtomicBool = AtomicBool::new(false);
static RUN_MIG_FIRST: AtomicU64 = AtomicU64::new(0);
static RUN_MIG_SECOND: AtomicU64 = AtomicU64::new(0);

fn running_migration_worker() {
    let first = this_cpu();
    RUN_MIG_FIRST.store(first as u64, Ordering::Release);
    RUN_MIG_STARTED.store(true, Ordering::Release);
    cpu::interrupts_enable();
    while !RUN_MIG_GO.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let second = this_cpu();
    RUN_MIG_SECOND.store(second as u64, Ordering::Release);
    RUN_MIG_DONE.store(true, Ordering::Release);
}

/// Start a worker on an AP, migrate it while it is running, and verify it
/// resumes on the BSP once its context has been saved.
pub fn running_migration_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    RUN_MIG_STARTED.store(false, Ordering::Release);
    RUN_MIG_GO.store(false, Ordering::Release);
    RUN_MIG_DONE.store(false, Ordering::Release);
    RUN_MIG_FIRST.store(u64::MAX, Ordering::Release);
    RUN_MIG_SECOND.store(u64::MAX, Ordering::Release);
    let before_exited = EXITED.load(Ordering::Acquire);

    let id = unsafe { spawn_on(1, running_migration_worker) };
    let start = cpu::rdtsc();
    while !RUN_MIG_STARTED.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not start");
        }
        core::hint::spin_loop();
    }

    assert!(migrate(id, 0), "could not request the running migration");
    let start = cpu::rdtsc();
    while task_cpu(id) != Some(0) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not move to the BSP");
        }
        // The AP saves the worker's context when it takes the affinity
        // mismatch.  Yield here so this CPU can pick the task up even when
        // the boot path left interrupts disabled.
        yield_now();
    }

    RUN_MIG_GO.store(true, Ordering::Release);
    let start = cpu::rdtsc();
    while !RUN_MIG_DONE.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not finish after migration");
        }
        yield_now();
    }

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 1 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        yield_now();
    }

    let first = RUN_MIG_FIRST.load(Ordering::Acquire);
    let second = RUN_MIG_SECOND.load(Ordering::Acquire);
    assert_eq!(first, 1, "running worker did not start on the AP");
    assert_eq!(second, 0, "running worker did not resume on the BSP");
    assert!(
        EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) >= 1,
        "running migration stack was not reaped"
    );

    crate::println!("canq-x86: running migration self-test ok: task={id} first=1 second=0");
}
