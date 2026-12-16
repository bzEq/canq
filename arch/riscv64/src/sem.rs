//! Counting semaphore with turnstile-style blocking waiters.
//!
//! `wait()` blocks the calling task (no spinning) while the count is 0;
//! `wait_until()` is the bounded variant and arms a timer so a missing post
//! cannot block forever.  `post()` adds a token and wakes the
//! highest-priority waiter if any.
//! The wake protocol mirrors `sync::Mutex`: the token count makes the
//! handoff race-free even when several tasks post or wait concurrently,
//! and a woken task that finds its token consumed simply re-blocks.
//!
//! Unlike `Mutex`, semaphores do **not** do priority inheritance: a
//! waiter owns nothing, so there is no owner to donate to (documented
//! limitation). Waiters therefore leave `Task::waiting_on` null and are
//! invisible to the PI chain walk.
//!
//! `post()` is safe from interrupt context (a timer callback or top half
//! may wake a waiter); `wait()` may only block a task.

use core::sync::atomic::Ordering;

use canq_kernel_core::turnstile::Turnstile as WaitQueue;

use crate::cpu::{irq_restore, irq_save};
use crate::sched::{self, current_task, Task, TASK_BLOCKED};
use crate::sync::{new_wait_ticket, IrqSpinLock, TaskWaiters};
use crate::timer::DeadlineWake;

struct SemInner {
    waiters: WaitQueue<TaskWaiters>,
    count: usize,
}

pub struct Semaphore {
    inner: IrqSpinLock<SemInner>,
}

impl Semaphore {
    pub const fn new(count: usize) -> Self {
        Self {
            inner: IrqSpinLock::new(SemInner {
                waiters: WaitQueue::new(),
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
                        (*cur).wait_ticket = new_wait_ticket();
                        let handle = sched::task_ref_of(cur)
                            .expect("semaphore waiter must be live");
                        s.waiters.enqueue_at(handle, core::ptr::null_mut());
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

    /// Consume one token, blocking until one is available or `deadline`
    /// (an absolute `rdtime` value) passes.
    ///
    /// A `true` result only promises a token was consumed, not that the
    /// caller's condition is satisfied: another waiter may have taken it, so
    /// callers must re-check their condition in a loop.  A `false` result
    /// means the deadline passed without consuming a token.
    pub fn wait_until(&self, deadline: u64) -> bool {
        let flags = irq_save();
        let cur = current_task();
        loop {
            {
                let mut s = self.inner.lock_raw();
                if s.count > 0 {
                    s.count -= 1;
                    irq_restore(flags);
                    return true;
                }
            }
            if crate::trap::rdtime() >= deadline {
                irq_restore(flags);
                return false;
            }

            let mut timer = DeadlineWake::new(deadline);
            {
                let mut s = self.inner.lock_raw();
                // A post may have won the race since the fast-path check.
                if s.count > 0 {
                    s.count -= 1;
                    irq_restore(flags);
                    return true;
                }
                unsafe {
                    (*cur).blocks.fetch_add(1, Ordering::Relaxed);
                    (*cur).wait_ticket = new_wait_ticket();
                    let handle = sched::task_ref_of(cur)
                        .expect("semaphore waiter must be live");
                    s.waiters.enqueue_at(handle, core::ptr::null_mut());
                }
                // arm() marks us blocked and inserts the timer while the
                // wait-queue lock is held, so a post or expiry cannot slip
                // between queueing and parking.
                timer.arm();
            }
            // IRQs stay disabled across schedule(); the waker queues us on
            // our CPU's runqueue before this point.
            sched::schedule();
            let on_time = timer.disarm();
            let queued = {
                let mut s = self.inner.lock_raw();
                remove_waiter(&mut s.waiters, cur)
            };
            if !queued {
                // post() popped us; loop to consume its token.
                continue;
            }
            if !on_time || crate::trap::rdtime() >= deadline {
                irq_restore(flags);
                return false;
            }
            // A signal or another wakeup made us runnable early; re-block
            // with the same deadline.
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
            let next = s.waiters.best();
            if let Some(handle) = next {
                let _ = s.waiters.remove(handle);
            }
            next.and_then(sched::resolve_task_ref)
        };
        if let Some(w) = wake {
            // SAFETY: `w` was just popped from our waiter list by us and is
            // a blocked (live) task.  IRQs stay disabled across the wake, so
            // deferred Task reclamation cannot free it before this CPU
            // reaches its next scheduling point.
            unsafe { sched::wake_after_handoff(w) };
        }
        irq_restore(flags);
    }
}

/// Remove `task` from a semaphore waiter list.  Returns true when it was
/// still queued and has now been removed.
fn remove_waiter(list: &mut WaitQueue<TaskWaiters>, task: *mut Task) -> bool {
    let Some(handle) = sched::task_ref_of(task) else {
        return false;
    };
    list.remove(handle)
}
