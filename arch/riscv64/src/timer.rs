//! Kernel timer queue, blocking sleep and cancellable callback timers.
//!
//! The queue is the standalone `intrusive_heap` min-heap, protected by an
//! `IrqSpinLock`.  A sleeping task keeps its `Timer` node on its own kernel
//! stack, while callback timers use a fixed pool of static slots; both kinds
//! share the same deadline heap.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

use intrusive_heap::{HeapLink, HeapNode, IntrusiveHeap};

use crate::cpu::{irq_restore, irq_save};
use crate::sched::{self, current_task, Task, TASK_BLOCKED};
use crate::sync::IrqSpinLock;
use crate::trap::{rdtime, TICK_INTERVAL};

/// A callback timer runs in the timer interrupt after the heap lock is
/// released.  It must not sleep or block.
pub type TimerFn = fn(usize);

/// Number of reusable callback timer slots.
pub const MAX_TIMERS: usize = 32;

/// A cancellable callback timer.  The generation prevents a stale id from
/// cancelling a slot that has since been reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerId {
    index: u16,
    generation: u32,
}

struct Timer {
    deadline: u64,
    /// Sleeping task for stack timers; null for callback timers.
    task: *mut Task,
    callback: Option<TimerFn>,
    arg: usize,
    /// Slot index for callback timers; `usize::MAX` for stack timers.
    slot_index: usize,
    generation: u32,
    /// True while a callback slot is allocated.
    in_use: bool,
    /// True while the node is linked in `TIMERS`; only touched under that lock.
    queued: bool,
    link: HeapLink<Timer>,
}

// SAFETY: static slots are pinned, and every mutation of their fields or
// heap links happens under `TIMERS`.
unsafe impl Sync for Timer {}

impl Timer {
    const fn new() -> Self {
        Self {
            deadline: 0,
            task: core::ptr::null_mut(),
            callback: None,
            arg: 0,
            slot_index: usize::MAX,
            generation: 0,
            in_use: false,
            queued: false,
            link: HeapLink::new(),
        }
    }
}

static TIMER_SLOTS: [Timer; MAX_TIMERS] = [const { Timer::new() }; MAX_TIMERS];

fn slot_ptr(index: usize) -> *mut Timer {
    debug_assert!(index < MAX_TIMERS);
    unsafe { TIMER_SLOTS.as_ptr().cast_mut().add(index) }
}

fn slot_trace_id(index: usize) -> u64 {
    (1u64 << 32) | index as u64
}

// SAFETY: the link is embedded; stack timers are pinned by a blocked task
// and callback slots are pinned statics.  Only the timer queue lock mutates
// the heap links.
unsafe impl HeapNode for Timer {
    type Key = u64;

    fn key(&self) -> &u64 {
        &self.deadline
    }

    fn heap_link(&self) -> &HeapLink<Self> {
        &self.link
    }
}

static TIMERS: IrqSpinLock<IntrusiveHeap<Timer>> = IrqSpinLock::new(IntrusiveHeap::new());

/// Block the current task for at least `ticks` 10 ms timer ticks.
pub fn sleep_ticks(ticks: u64) {
    if ticks == 0 {
        return;
    }
    let cur = current_task();
    assert!(!cur.is_null(), "sleep from an idle context");
    let deadline = rdtime().saturating_add(ticks.saturating_mul(TICK_INTERVAL));

    let flags = irq_save();
    let mut timer = Timer {
        deadline,
        task: cur,
        callback: None,
        arg: 0,
        slot_index: usize::MAX,
        generation: 0,
        in_use: false,
        queued: true,
        link: HeapLink::new(),
    };
    {
        let mut queue = TIMERS.lock_raw();
        // Mark the task blocked while the timer lock is held, so a timer
        // expiring on another hart either sees BLOCKED or runs after the
        // wakeup has already queued us.
        unsafe {
            (*cur).state.store(TASK_BLOCKED, Ordering::Release);
            queue.insert(NonNull::from(&mut timer));
            // Record before releasing the queue lock so a timer tick on
            // another hart cannot emit EXPIRE before this ARM.
            crate::trace::record(crate::trace::TM_ARM, (*cur).id as u64, deadline, 0);
        }
    }
    sched::schedule();
    // An early wakeup (exit_group, SIGCONT, a turnstile handoff) can beat the
    // deadline.  The timer node lives on this task's kernel stack, so it must
    // leave the heap before the stack becomes reusable.
    {
        let mut queue = TIMERS.lock_raw();
        if timer.queued {
            unsafe { queue.erase(NonNull::from(&mut timer)) };
        }
    }
    if timer.queued {
        unsafe {
            crate::trace::record(crate::trace::TM_CANCEL, (*cur).id as u64, deadline, 0);
        }
    }
    irq_restore(flags);
    assert!(
        unsafe { (*cur).state.load(Ordering::Acquire) } != TASK_BLOCKED,
        "sleep returned while still blocked"
    );
}

/// Block the current task for at least `ms` milliseconds.
pub fn sleep_ms(ms: u64) {
    if ms == 0 {
        return;
    }
    // TICK_INTERVAL is 10 ms on QEMU virt.
    sleep_ticks(ms.div_ceil(10));
}

/// Absolute-deadline wakeup for a primitive that has its own wait queue.
///
/// The node lives on the waiter's stack.  The waiter links it only while
/// blocked and must call [`disarm`](Self::disarm) before the frame is reused.
pub struct DeadlineWake {
    timer: Timer,
}

impl DeadlineWake {
    pub fn new(deadline: u64) -> Self {
        let cur = current_task();
        assert!(!cur.is_null(), "deadline timer from an idle context");
        Self {
            timer: Timer {
                deadline,
                task: cur,
                callback: None,
                arg: 0,
                slot_index: usize::MAX,
                generation: 0,
                in_use: false,
                queued: false,
                link: HeapLink::new(),
            },
        }
    }

    /// Mark the current task blocked and insert it into the timer queue.
    /// Callers must hold their wait-queue lock and have IRQs disabled.
    pub fn arm(&mut self) {
        let mut queue = TIMERS.lock_raw();
        assert!(!self.timer.queued, "deadline timer armed twice");
        unsafe {
            (*self.timer.task)
                .state
                .store(TASK_BLOCKED, Ordering::Release);
            queue.insert(NonNull::from(&mut self.timer));
        }
        self.timer.queued = true;
        unsafe {
            crate::trace::record(
                crate::trace::TM_ARM,
                (*self.timer.task).id as u64,
                self.timer.deadline,
                0,
            );
        }
    }

    /// Unlink the timer if it has not fired yet.  Returns false when the
    /// deadline already expired.
    pub fn disarm(&mut self) -> bool {
        let mut queue = TIMERS.lock_raw();
        if !self.timer.queued {
            return false;
        }
        unsafe { queue.erase(NonNull::from(&mut self.timer)) };
        self.timer.queued = false;
        unsafe {
            crate::trace::record(
                crate::trace::TM_CANCEL,
                (*self.timer.task).id as u64,
                self.timer.deadline,
                0,
            );
        }
        true
    }
}

/// Arm a callback timer.  Returns `None` when all static slots are in use.
///
/// The callback runs from the timer interrupt after the timer lock is
/// released, so it must be short and must not block.  Cancellation is safe
/// from task or interrupt context; `arg` must remain valid until the timer
/// fires or is cancelled.
pub fn start(deadline: u64, callback: TimerFn, arg: usize) -> Option<TimerId> {
    let mut queue = TIMERS.lock();
    let mut index = 0;
    while index < MAX_TIMERS && TIMER_SLOTS[index].in_use {
        index += 1;
    }
    if index == MAX_TIMERS {
        return None;
    }

    let p = slot_ptr(index);
    let generation = unsafe { (*p).generation.wrapping_add(1) };
    let generation = if generation == 0 { 1 } else { generation };
    unsafe {
        (*p).deadline = deadline;
        (*p).task = core::ptr::null_mut();
        (*p).callback = Some(callback);
        (*p).arg = arg;
        (*p).slot_index = index;
        (*p).generation = generation;
        (*p).in_use = true;
        (*p).queued = true;
        (*p).link = HeapLink::new();
        queue.insert(NonNull::new_unchecked(p));
    }
    crate::trace::record(
        crate::trace::TM_ARM,
        slot_trace_id(index),
        deadline,
        0,
    );
    Some(TimerId {
        index: index as u16,
        generation,
    })
}

/// Cancel a callback timer.  Returns false for an unknown, stale, expired or
/// already-cancelled id.
pub fn cancel(id: TimerId) -> bool {
    let index = id.index as usize;
    if index >= MAX_TIMERS {
        return false;
    }
    let p = slot_ptr(index);
    let mut queue = TIMERS.lock();
    unsafe {
        if !(*p).in_use || (*p).generation != id.generation {
            return false;
        }
        (*p).in_use = false;
        queue.erase(NonNull::new_unchecked(p));
        (*p).queued = false;
        crate::trace::record(
            crate::trace::TM_CANCEL,
            slot_trace_id(index),
            (*p).deadline,
            0,
        );
    }
    true
}

/// Number of timers currently queued (test/debug).
pub fn pending() -> usize {
    TIMERS.lock().len()
}

static TIMER_TEST_HITS: AtomicU32 = AtomicU32::new(0);
static TIMER_TEST_ARG: AtomicU32 = AtomicU32::new(0);

fn test_callback(arg: usize) {
    TIMER_TEST_ARG.store(arg as u32, Ordering::Relaxed);
    TIMER_TEST_HITS.fetch_add(1, Ordering::Release);
}

/// Exercise callback timer ids, cancellation and generation reuse.
pub fn tests() -> bool {
    TIMER_TEST_HITS.store(0, Ordering::Relaxed);
    TIMER_TEST_ARG.store(0, Ordering::Relaxed);

    let cancelled = start(
        rdtime().saturating_add(100 * TICK_INTERVAL),
        test_callback,
        11,
    )
    .expect("timer id test: pool exhausted");
    let cancelled_ok = cancel(cancelled);

    let short = start(rdtime().saturating_add(TICK_INTERVAL), test_callback, 22)
        .expect("timer id test: pool exhausted");
    sleep_ticks(5);

    let hits = TIMER_TEST_HITS.load(Ordering::Acquire);
    let arg = TIMER_TEST_ARG.load(Ordering::Acquire);
    let stale_short = cancel(short);

    let first = start(
        rdtime().saturating_add(100 * TICK_INTERVAL),
        test_callback,
        33,
    )
    .expect("timer id test: pool exhausted");
    let second = start(
        rdtime().saturating_add(100 * TICK_INTERVAL),
        test_callback,
        44,
    )
    .expect("timer id test: pool exhausted");
    let second_ok = cancel(second);
    let reused = start(
        rdtime().saturating_add(100 * TICK_INTERVAL),
        test_callback,
        55,
    )
    .expect("timer id test: pool exhausted");
    let stale_second = cancel(second);
    let first_ok = cancel(first);
    let reused_ok = cancel(reused);

    let ok = cancelled_ok
        && hits == 1
        && arg == 22
        && !stale_short
        && second_ok
        && !stale_second
        && first_ok
        && reused_ok
        && pending() == 0;
    crate::println!(
        "[test] timer ids: cancelled={cancelled_ok} hits={hits} arg={arg} stale_short={stale_short} stale_second={stale_second} {}",
        if ok { "ok" } else { "FAILED" }
    );
    ok
}

/// Pop and dispatch every timer whose deadline is at or before `now`.
///
/// Called from the supervisor timer interrupt with IRQs disabled.  The queue
/// lock is released before waking a task or invoking a callback, so the
/// runqueue lock and callback code never nest inside the timer lock.
pub fn handle_expired(now: u64) {
    enum Expiry {
        Task(*mut Task, u64, u64),
        Callback(TimerFn, usize, u64, u64),
    }

    loop {
        let expiry = {
            let mut queue = TIMERS.lock();
            let Some(front) = queue.front() else {
                break;
            };
            if unsafe { front.as_ref().deadline } > now {
                break;
            }
            let timer = queue.pop_front().expect("timer queue front vanished");
            let timer = unsafe { &mut *timer.as_ptr() };
            timer.queued = false;
            if let Some(callback) = timer.callback {
                // The slot is free before the callback runs; a callback may
                // start a new timer without observing this one as live.
                timer.in_use = false;
                Expiry::Callback(
                    callback,
                    timer.arg,
                    slot_trace_id(timer.slot_index),
                    timer.deadline,
                )
            } else {
                Expiry::Task(
                    timer.task,
                    unsafe { (*timer.task).id as u64 },
                    timer.deadline,
                )
            }
        };

        match expiry {
            Expiry::Task(task, key, deadline) => {
                crate::trace::record(crate::trace::TM_EXPIRE, key, deadline, now);
                // The node is already unlinked, so the stack is free to
                // disappear.  Another wakeup may have run the task to
                // completion; wake_after_handoff() ignores non-blocked tasks.
                unsafe { sched::wake_after_handoff(task) };
            }
            Expiry::Callback(callback, arg, key, deadline) => {
                crate::trace::record(crate::trace::TM_EXPIRE, key, deadline, now);
                callback(arg);
            }
        }
    }
}
