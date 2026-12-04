//! Task and scheduler, modelled on Linux's `__schedule()` / `switch_to()`:
//!
//! * one runqueue per CPU, protected by a spinlock
//! * `switch_to()` saves only callee-saved state and switches stacks
//! * `need_resched` is set by the timer/IPI and consumed by `schedule()`
//! * a `TASK_DEAD` task is never enqueued; its stack is reaped later by
//!   the task that switched away from it (`finish_task_switch`)
//!
//! Tasks are pinned to a CPU in this minimal version (no load balancing).

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use intrusive_collections::{intrusive_adapter, LinkedList, LinkedListLink, UnsafeRef};

use crate::alloc;
use crate::asm::{first_switch, __switch_to};
use crate::cpu::{irq_save, irq_restore, irqs_enabled, this_cpu, CPUS};
use crate::sbi;

pub const TASK_RUNNING: u8 = 0;
pub const TASK_RUNNABLE: u8 = 1;
pub const TASK_BLOCKED: u8 = 2;
pub const TASK_DEAD: u8 = 3;

pub const STACK_SIZE: usize = 32 * 1024;
/// ra + sp + s0..s11, see asm/switch.S.
const CTX_FRAME_SIZE: usize = 112;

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
}

const _: () = assert!(core::mem::offset_of!(Task, sp) == 0);

intrusive_adapter!(pub RqAdapter = UnsafeRef<Task>: Task { rq_link => LinkedListLink });
intrusive_adapter!(pub WaitAdapter = UnsafeRef<Task>: Task { wait_link => LinkedListLink });

pub struct RunQueue {
    pub tasks: LinkedList<RqAdapter>,
    pub nr: usize,
}

impl RunQueue {
    pub const fn new() -> Self {
        Self {
            tasks: LinkedList::new(RqAdapter::new()),
            nr: 0,
        }
    }
}

// The list is only touched under the runqueue lock.
unsafe impl Send for RunQueue {}

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

pub fn current_task() -> *mut Task {
    this_cpu().current.load(Ordering::Relaxed)
}

unsafe fn alloc_task_struct(cpu: usize, name: &'static str) -> *mut Task {
    let p = alloc::alloc_bytes(
        core::mem::size_of::<Task>(),
        core::mem::align_of::<Task>(),
    ) as *mut Task;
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
    let t = unsafe { alloc_task_struct(cpu, "idle") };
    unsafe {
        (*t).state.store(TASK_RUNNING, Ordering::Relaxed);
        let c = &CPUS[cpu];
        c.idle.store(t, Ordering::Relaxed);
        c.current.store(t, Ordering::Relaxed);
    }
    t
}

pub fn spawn_on(
    cpu: usize,
    name: &'static str,
    entry: extern "C" fn(usize),
    arg: usize,
) -> *mut Task {
    let t = unsafe { alloc_task_struct(cpu, name) };
    let stack = alloc::alloc_bytes(STACK_SIZE, 16);
    unsafe {
        (*t).kstack = stack;
        (*t).sp = init_context(stack as usize + STACK_SIZE, entry, arg);
    }

    let flags = irq_save();
    {
        let mut rq = CPUS[cpu].rq.lock_raw();
        unsafe { enqueue_locked(&mut rq, t) };
    }
    if cpu != this_cpu().id as usize {
        sbi::send_ipi(1usize << cpu);
    }
    irq_restore(flags);
    t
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

unsafe fn dequeue_locked(rq: &mut RunQueue) -> Option<*mut Task> {
    let t = rq.tasks.pop_front().map(UnsafeRef::into_raw)?;
    (*t).on_rq.store(false, Ordering::Relaxed);
    rq.nr -= 1;
    Some(t)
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
        // The task is off-CPU and will never run again. Its stack is
        // leaked for now; this is where a future allocator would free it.
        (*last).reaped.store(true, Ordering::Relaxed);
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
        (*cur).state.store(TASK_DEAD, Ordering::Relaxed);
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
    {
        let mut rq = CPUS[cpu].rq.lock_raw();
        (*t).state.store(TASK_RUNNABLE, Ordering::Relaxed);
        if !(*t).on_rq.load(Ordering::Relaxed) {
            enqueue_locked(&mut rq, t);
        }
    }
    if cpu != this_cpu().id as usize {
        sbi::send_ipi(1usize << cpu);
    }
}

