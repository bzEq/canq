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
        let (task, deadline) = {
            let mut queue = TIMERS.lock();
            match queue.front() {
                Some(timer) if unsafe { timer.as_ref().deadline } <= now => {
                    let timer = queue.pop_front().expect("timer queue front vanished");
                    unsafe {
                        (*timer.as_ptr()).queued = false;
                        ((*timer.as_ref()).task, (*timer.as_ref()).deadline)
                    }
                }
                _ => break,
            }
        };
        unsafe {
            crate::trace::record(
                crate::trace::TM_EXPIRE,
                (*task).id as u64,
                deadline,
                now,
            );
        }
        // The node is already unlinked, so the stack is free to disappear.
        // Another wakeup may have run the task to completion in the meantime;
        // wake_after_handoff() ignores anything that is not blocked.
        unsafe { sched::wake_after_handoff(task) };
    }
}
