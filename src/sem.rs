//! Counting semaphore with turnstile-style blocking waiters.
//!
//! `wait()` blocks the calling task (no spinning) while the count is 0;
//! `post()` adds a token and wakes the highest-priority waiter if any.
//! The wake protocol mirrors `sync::Mutex`: the token count makes the
//! handoff race-free even when several tasks post or wait concurrently,
//! and a woken task that finds its token consumed simply re-blocks.
//!
//! Unlike `Mutex`, semaphores do **not** do priority inheritance: a
//! waiter owns nothing, so there is no owner to donate to (documented
//! limitation). Waiters therefore leave `Task::waiting_on` null and are
//! invisible to the PI chain walk.
//!
//! Both operations are safe from task context and from interrupt
//! context (a timer callback may `post()`).

use core::sync::atomic::Ordering;

use intrusive_collections::{LinkedList, UnsafeRef};

use crate::cpu::{irq_restore, irq_save};
use crate::sched::{self, current_task, TASK_BLOCKED, WaitAdapter};
use crate::sync::{take_highest_waiter, IrqSpinLock};

struct SemInner {
    waiters: LinkedList<WaitAdapter>,
    count: usize,
}

pub struct Semaphore {
    inner: IrqSpinLock<SemInner>,
}

impl Semaphore {
    pub const fn new(count: usize) -> Self {
        Self {
            inner: IrqSpinLock::new(SemInner {
                waiters: LinkedList::new(WaitAdapter::new()),
                count,
            }),
        }
    }

    /// Consume one token, blocking until one is available.
    pub fn wait(&self) {
        let flags = irq_save();
        let cur = current_task();
        loop {
            let acquired = {
                let mut s = self.inner.lock_raw();
                if s.count > 0 {
                    s.count -= 1;
                    true
                } else {
                    unsafe {
                        (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
                        (*cur).blocks.fetch_add(1, Ordering::Relaxed);
                        s.waiters.push_back(UnsafeRef::from_raw(cur));
                    }
                    false
                }
            };

            if acquired {
                irq_restore(flags);
                return;
            }

            // IRQs stay disabled across schedule(); the waker already
            // queued us on our CPU's runqueue before this point.
            sched::schedule();
        }
    }

    /// Add one token, waking the highest-priority waiter if any.
    ///
    /// The token is added unconditionally; the woken task consumes it in
    /// its `wait()` loop. A task that is woken but finds the token
    /// consumed (another waiter stole it) simply re-blocks: tokens are
    /// fungible, so no wakeup is ever lost as long as posts keep coming.
    pub fn post(&self) {
        let flags = irq_save();
        let wake = {
            let mut s = self.inner.lock_raw();
            s.count += 1;
            take_highest_waiter(&mut s.waiters)
        };
        if let Some(w) = wake {
            // SAFETY: `w` was just popped from our waiter list by us;
            // wake_after_handoff requires IRQs disabled (held here) and
            // the task to stay alive (task structs are never freed).
            unsafe { sched::wake_after_handoff(w) };
        }
        irq_restore(flags);
    }

    /// Current token count (test/debug).
    pub fn count(&self) -> usize {
        let flags = irq_save();
        let s = self.inner.lock_raw();
        let n = s.count;
        drop(s);
        irq_restore(flags);
        n
    }
}
