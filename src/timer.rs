//! Kernel timer queue and blocking sleep.
//!
//! The queue is the standalone `intrusive_heap` min-heap, protected by an
//! `IrqSpinLock`.  A sleeping task keeps its `Timer` node on its own kernel
//! stack: the node is only removed by the timer interrupt, and the stack
//! cannot be reused while the task is blocked.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use intrusive_heap::{HeapLink, HeapNode, IntrusiveHeap};

use crate::cpu::{irq_restore, irq_save};
use crate::sched::{self, current_task, Task, TASK_BLOCKED};
use crate::sync::IrqSpinLock;
use crate::trap::{rdtime, TICK_INTERVAL};

struct Timer {
    deadline: u64,
    task: *mut Task,
    /// True while the node is linked in `TIMERS`; only touched under that lock.
    queued: bool,
    link: HeapLink<Timer>,
}

// SAFETY: the link is embedded, the Timer lives on a blocked task's pinned
// kernel stack, and only the timer queue lock mutates the heap links.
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

/// Number of timers currently queued (test/debug).
pub fn pending() -> usize {
    TIMERS.lock().len()
}

/// Pop and wake every timer whose deadline is at or before `now`.
///
/// Called from the supervisor timer interrupt with IRQs disabled.  The queue
/// lock is released before waking so the runqueue lock is never nested
/// inside the timer lock.
pub fn handle_expired(now: u64) {
    loop {
        let task = {
            let mut queue = TIMERS.lock();
            match queue.front() {
                Some(timer) if unsafe { timer.as_ref().deadline } <= now => {
                    let timer = queue.pop_front().expect("timer queue front vanished");
                    unsafe {
                        (*timer.as_ptr()).queued = false;
                        (*timer.as_ref()).task
                    }
                }
                _ => break,
            }
        };
        // The node is already unlinked, so the stack is free to disappear.
        // Another wakeup may have run the task to completion in the meantime;
        // wake_after_handoff() ignores anything that is not blocked.
        unsafe { sched::wake_after_handoff(task) };
    }
}
