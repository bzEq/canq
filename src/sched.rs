//! Task and scheduler, modelled on Linux's `__schedule()` / `switch_to()`:
//!
//! * one runqueue per CPU, protected by a spinlock; the runqueue picks the
//!   highest *effective* priority task (FIFO within the same priority)
//! * `switch_to()` saves only callee-saved state and switches stacks
//! * `need_resched` is set by the timer/IPI and consumed by `schedule()`
//! * a `TASK_DEAD` task is never enqueued; its stack is reaped later by
//!   the task that switched away from it (`finish_task_switch`)
//!
//! Tasks are pinned to a CPU in this minimal version (no load balancing).
//!
//! Priority inheritance: `base_prio` is the static priority, `eprio` is the
//! effective one.  A waiter donates its `eprio` to the turnstile owner; if
//! the owner is itself blocked, `propagate_priority()` walks the turnstile
//! chain through `waiting_on` (bounded, with cycle detection).

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};

use intrusive_collections::{intrusive_adapter, LinkedList, LinkedListLink, UnsafeRef};

use crate::asm::{first_switch, __switch_to};
use crate::cpu::{irq_save, irq_restore, irqs_enabled, this_cpu, CPUS, MAX_CPUS};
use crate::sbi;
use crate::sem::Semaphore;
use crate::sync::Turnstile;
use crate::task_slab;

pub const TASK_RUNNING: u8 = 0;
pub const TASK_RUNNABLE: u8 = 1;
pub const TASK_BLOCKED: u8 = 2;
pub const TASK_DEAD: u8 = 3;

/// Static priorities. Higher wins; idle is always runnable last.
pub const PRIO_IDLE: u8 = 0;
pub const PRIO_LOW: u8 = 8;
pub const PRIO_MED: u8 = 16;
/// Kernel timer bottom half: above MED workers, below HIGH I/O.
pub const PRIO_TIMER: u8 = 20;
pub const PRIO_HIGH: u8 = 24;
pub const PRIO_MAX: u8 = 31;

/// ra + sp + s0..s11 (14 slots of XLEN bytes), see asm/switch.S and
/// asm/switch32.S.
#[cfg(target_arch = "riscv64")]
const CTX_FRAME_SIZE: usize = 112;
#[cfg(target_arch = "riscv32")]
const CTX_FRAME_SIZE: usize = 56;
/// Bound for turnstile-chain walks (also breaks deadlock cycles).
const MAX_PI_CHAIN: usize = 8;

#[repr(C)]
pub struct Task {
    /// Saved kernel stack pointer. MUST stay at offset 0 (asm/switch.S).
    pub sp: usize,
    pub state: AtomicU8,
    /// Task is currently linked in a runqueue (Linux: on_rq).
    pub on_rq: AtomicBool,
    pub cpu: u32,
    pub id: u32,
    pub name: &'static str,
    pub kstack: *const u8,
    pub rq_link: LinkedListLink,
    pub wait_link: LinkedListLink,
    /// Number of times this task blocked on a turnstile.
    pub blocks: AtomicU32,
    pub reaped: AtomicBool,
    /// Set by the single joiner; prevents a second join from racing the
    /// slab free.
    pub join_claimed: AtomicBool,
    /// Static priority, fixed at spawn time.
    pub base_prio: u8,
    /// Effective priority (base + inherited donations).
    pub eprio: AtomicU8,
    /// Turnstile this task is blocked on; null when not blocked.
    /// Read lock-free by the PI chain walk.
    pub waiting_on: AtomicPtr<Turnstile>,
    /// Posted by `task_exit`; the single joiner wakes in `task_join`
    /// and then releases this task's slab slot.
    pub joined: Semaphore,
}

const _: () = assert!(core::mem::offset_of!(Task, sp) == 0);

intrusive_adapter!(pub RqAdapter = UnsafeRef<Task>: Task { rq_link => LinkedListLink });
intrusive_adapter!(pub WaitAdapter = UnsafeRef<Task>: Task { wait_link => LinkedListLink });

pub struct RunQueue {
    pub tasks: LinkedList<RqAdapter>,
    pub nr: usize,
    /// Cached description of `Cpu::current`, updated under this lock when
    /// the scheduler switches. `snapshot()` reads it instead of
    /// dereferencing a task that may have been recycled.
    pub current_name: &'static str,
    pub current_prio: u8,
}

impl RunQueue {
    pub const fn new() -> Self {
        Self {
            tasks: LinkedList::new(RqAdapter::new()),
            nr: 0,
            current_name: "none",
            current_prio: 0,
        }
    }
}

// The list is only touched under the runqueue lock.
unsafe impl Send for RunQueue {}

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

pub fn current_task() -> *mut Task {
    this_cpu().current.load(Ordering::Relaxed)
}

/// Read-only per-CPU view for the `tasks` shell command.
#[derive(Clone, Copy)]
pub struct CpuSnapshot {
    pub id: u32,
    pub online: bool,
    pub current: &'static str,
    pub prio: u8,
    pub queued: usize,
    pub ticks: u32,
}

pub fn snapshot(cpu: usize) -> CpuSnapshot {
    let c = &CPUS[cpu];
    let rq = c.rq.lock();
    let (current, prio, queued) = (rq.current_name, rq.current_prio, rq.nr);
    drop(rq);
    CpuSnapshot {
        id: c.id,
        online: c.online.load(Ordering::Acquire),
        current,
        prio,
        queued,
        ticks: c.ticks.load(Ordering::Relaxed),
    }
}

unsafe fn alloc_task_struct(cpu: usize, name: &'static str, prio: u8) -> *mut Task {
    let p = task_slab::alloc();
    core::ptr::write(
        p,
        Task {
            sp: 0,
            state: AtomicU8::new(TASK_RUNNABLE),
            on_rq: AtomicBool::new(false),
            cpu: cpu as u32,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name,
            kstack: core::ptr::null(),
            rq_link: LinkedListLink::new(),
            wait_link: LinkedListLink::new(),
            blocks: AtomicU32::new(0),
            reaped: AtomicBool::new(false),
            join_claimed: AtomicBool::new(false),
            base_prio: prio,
            eprio: AtomicU8::new(prio),
            waiting_on: AtomicPtr::new(core::ptr::null_mut()),
            joined: Semaphore::new(0),
        },
    );
    p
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
    let t = unsafe { alloc_task_struct(cpu, "idle", PRIO_IDLE) };
    unsafe {
        (*t).state.store(TASK_RUNNING, Ordering::Relaxed);
        let c = &CPUS[cpu];
        c.idle.store(t, Ordering::Relaxed);
        c.current.store(t, Ordering::Relaxed);
        let mut rq = c.rq.lock();
        rq.current_name = (*t).name;
        rq.current_prio = PRIO_IDLE;
    }
    t
}

pub fn spawn_on(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
) -> *mut Task {
    assert!(prio > PRIO_IDLE && prio <= PRIO_MAX, "invalid task priority");
    let t = unsafe { alloc_task_struct(cpu, name, prio) };
    let stack = crate::frames::alloc_stack();
    unsafe {
        (*t).kstack = stack;
        (*t).sp = init_context(stack as usize + crate::frames::STACK_SIZE, entry, arg);
    }

    let flags = irq_save();
    {
        let mut rq = CPUS[cpu].rq.lock_raw();
        unsafe { enqueue_locked(&mut rq, t) };
    }
    if cpu == this_cpu().id as usize {
        // A higher-priority local task should preempt the spawner at the
        // next scheduling point.
        let cur = current_task();
        if !cur.is_null() && prio > unsafe { (*cur).eprio.load(Ordering::Relaxed) } {
            this_cpu().need_resched.store(true, Ordering::Relaxed);
        }
    } else {
        sbi::send_ipi(1usize << cpu);
    }
    irq_restore(flags);
    t
}

static NEXT_SPAWN_CPU: AtomicU32 = AtomicU32::new(0);

/// Spawn a task on the next CPU in round-robin order; prefer
/// `spawn_on()` when CPU affinity matters.
pub fn task_spawn(
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
    prio: u8,
) -> *mut Task {
    let cpu = (NEXT_SPAWN_CPU.fetch_add(1, Ordering::Relaxed) % MAX_CPUS as u32) as usize;
    spawn_on(cpu, name, entry, arg, prio)
}

/// Block until `t` has exited, then release its task slot.
///
/// Limitation: a task supports a single joiner; joining the same task
/// twice, or joining a task that never exits, blocks forever. The pointer
/// is invalid after this returns.
pub fn task_join(t: *mut Task) {
    // SAFETY: `t` comes from task_spawn()/spawn_on(). The joiner keeps the
    // task struct alive until it returns it to the slab below.
    unsafe {
        if (*t).join_claimed.swap(true, Ordering::AcqRel) {
            panic!("task_join: task already joined");
        }
        (*t).joined.wait();
        // The dying task posts `joined` before scheduling out. Its stack
        // and the final scheduler references are released by the task that
        // switches away from it.
        while !(*t).reaped.load(Ordering::Acquire) {
            yield_now();
        }
        crate::task_slab::free(t);
    }
}

/// Must be called with IRQs disabled and the target rq lock held.
pub unsafe fn enqueue_locked(rq: &mut RunQueue, t: *mut Task) {
    if (*t).on_rq.load(Ordering::Relaxed) {
        return;
    }
    (*t).on_rq.store(true, Ordering::Relaxed);
    (*t).state.store(TASK_RUNNABLE, Ordering::Relaxed);
    rq.tasks.push_back(UnsafeRef::from_raw(t));
    rq.nr += 1;
}

/// Take the highest-eprio task from the runqueue, FIFO among equals.
/// The queue is scanned twice (find + rebuild) because the effective
/// priority can change while a task is queued (PI donation/restore).
unsafe fn dequeue_locked(rq: &mut RunQueue) -> Option<*mut Task> {
    if rq.tasks.is_empty() {
        return None;
    }

    let mut best: *mut Task = core::ptr::null_mut();
    let mut best_prio = 0u8;
    for t in rq.tasks.iter() {
        let p = t as *const Task as *mut Task;
        let prio = (*p).eprio.load(Ordering::Relaxed);
        if best.is_null() || prio > best_prio {
            best = p;
            best_prio = prio;
        }
    }
    if best.is_null() {
        return None;
    }

    // Rebuild the queue without the chosen task, preserving FIFO order.
    let mut rest: LinkedList<RqAdapter> = LinkedList::new(RqAdapter::new());
    let mut removed = false;
    while let Some(t) = rq.tasks.pop_front() {
        let p = UnsafeRef::into_raw(t);
        if !removed && p == best {
            removed = true;
        } else {
            rest.push_back(UnsafeRef::from_raw(p));
        }
    }
    while let Some(t) = rest.pop_front() {
        rq.tasks.push_back(t);
    }

    (*best).on_rq.store(false, Ordering::Relaxed);
    rq.nr -= 1;
    Some(best)
}

/// Linux-style scheduler core. Must be called with IRQs disabled.
pub fn schedule() {
    let cpu = this_cpu();
    let prev = cpu.current.load(Ordering::Relaxed);
    debug_assert!(!prev.is_null());
    debug_assert!(!irqs_enabled(), "schedule() with IRQs enabled");

    let next;
    {
        let mut rq = cpu.rq.lock_raw();
        unsafe {
            let idle = cpu.idle.load(Ordering::Relaxed);
            let state = (*prev).state.load(Ordering::Relaxed);

            if prev == idle {
                // Idle is never linked in a runqueue.
                if state == TASK_RUNNING {
                    (*prev).state.store(TASK_RUNNABLE, Ordering::Relaxed);
                }
            } else if state == TASK_RUNNING || state == TASK_RUNNABLE {
                // A waker may have queued us already while we were still
                // running; enqueue_locked() is idempotent via on_rq.
                enqueue_locked(&mut rq, prev);
            }

            let n = dequeue_locked(&mut rq).unwrap_or(idle);
            (*n).state.store(TASK_RUNNING, Ordering::Relaxed);
            cpu.need_resched.store(false, Ordering::Relaxed);

            if n == prev {
                return;
            }
            rq.current_name = (*n).name;
            rq.current_prio = (*n).eprio.load(Ordering::Relaxed);
            cpu.current.store(n, Ordering::Relaxed);
            next = n;
        }
    }

    // Here we switch the register state and the stack. On resume, the
    // return value is the task that switched us in (Linux's `last`).
    let last = unsafe { __switch_to(prev, next) };
    unsafe { finish_task_switch(last) };
}

/// Runs in the context of the newly switched-in task.
pub(crate) unsafe fn finish_task_switch(last: *mut Task) {
    if last.is_null() {
        return;
    }
    if (*last).state.load(Ordering::Relaxed) == TASK_DEAD {
        // The task is off-CPU and will never run again: release its stack
        // before publishing `reaped`, which lets a joiner free this struct.
        let kstack = (*last).kstack;
        if !kstack.is_null() {
            crate::frames::free_stack(kstack);
            (*last).kstack = core::ptr::null();
        }
        (*last).reaped.store(true, Ordering::Release);
    }
}

/// First activation of a task, entered from asm/switch.S::first_switch.
#[no_mangle]
pub extern "C" fn first_switch_rust(
    prev: *mut Task,
    entry: extern "C" fn(usize),
    arg: usize,
) -> ! {
    unsafe { finish_task_switch(prev) };
    crate::cpu::enable_irqs();
    entry(arg);
    task_exit()
}

pub fn yield_now() {
    let flags = irq_save();
    schedule();
    irq_restore(flags);
}

pub fn task_exit() -> ! {
    let _flags = irq_save();
    unsafe {
        let cur = current_task();
        debug_assert!((*cur).waiting_on.load(Ordering::Relaxed).is_null());
        (*cur).state.store(TASK_DEAD, Ordering::Relaxed);
        // Wake a single joiner blocked in task_join(), if any. The joiner
        // frees this struct after the dead task has been switched out.
        (*cur).joined.post();
    }
    schedule();
    unreachable!("a TASK_DEAD task was scheduled again")
}

pub fn idle_loop() -> ! {
    crate::cpu::enable_irqs();
    loop {
        yield_now();
        crate::cpu::wfi();
    }
}

/// Wake a task that was already granted ownership of a turnstile mutex.
/// Called with IRQs disabled, after the turnstile lock has been dropped.
pub unsafe fn wake_after_handoff(t: *mut Task) {
    debug_assert!(!irqs_enabled());
    let cpu = (*t).cpu as usize;
    // Read the priority before publishing the task: once it is queued it
    // may run, exit and be recycled on the other CPU, so `t` must not be
    // dereferenced after the runqueue lock is dropped.
    let prio = (*t).eprio.load(Ordering::Relaxed);
    {
        let mut rq = CPUS[cpu].rq.lock_raw();
        (*t).state.store(TASK_RUNNABLE, Ordering::Relaxed);
        if !(*t).on_rq.load(Ordering::Relaxed) {
            enqueue_locked(&mut rq, t);
        }
    }
    if cpu == this_cpu().id as usize {
        // The woken task may outrank whatever is running right now.
        let cur = current_task();
        if !cur.is_null() && prio > (*cur).eprio.load(Ordering::Relaxed) {
            this_cpu().need_resched.store(true, Ordering::Release);
        }
    } else {
        sbi::send_ipi(1usize << cpu);
    }
}

/// Ask the CPU running `t` to reschedule. Harmless if `t` is blocked or
/// already running; the IPI is only a latency optimisation.
unsafe fn kick_task(t: *mut Task) {
    let cpu = (*t).cpu as usize;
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
pub unsafe fn propagate_priority(mut task: *mut Task, prio: u8) {
    let mut seen = [core::ptr::null_mut::<Task>(); MAX_PI_CHAIN];
    let mut depth = 0;

    while !task.is_null() && depth < MAX_PI_CHAIN {
        if seen[..depth].contains(&task) {
            // Turnstile chain cycle: the locks are already deadlocked.
            break;
        }
        seen[depth] = task;
        depth += 1;

        let old = (*task).eprio.load(Ordering::Relaxed);
        if prio <= old {
            // Already at least this high; the chain got this donation
            // (or a stronger one) when it was raised.
            break;
        }
        (*task).eprio.store(prio, Ordering::Relaxed);
        kick_task(task);

        let ts = (*task).waiting_on.load(Ordering::Relaxed);
        if ts.is_null() {
            break;
        }
        task = (*ts).owner.load(Ordering::Relaxed);
    }
}
