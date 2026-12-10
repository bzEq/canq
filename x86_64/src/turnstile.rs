//! PI turnstiles for the x86_64 scheduler.
//!
//! A turnstile owns the current owner and an intrusive FIFO/priority queue of
//! waiting task slots.  Waiters are the task entries themselves; there is no
//! separate waiter pool.  The PI futex table only maps a futex key to a
//! turnstile.  Ordering uses the task's current effective priority and a
//! per-enqueue ticket for FIFO among equals.
//!
//! All methods must be called with the PI table lock held.

use core::ptr;

use crate::task;

/// End of the intrusive waiter list / no owner.
pub const NIL: u16 = u16::MAX;

#[derive(Clone, Copy)]
pub struct Turnstile {
    owner: u16,
    head: u16,
    count: u16,
}

impl Turnstile {
    pub const fn new() -> Self {
        Self {
            owner: NIL,
            head: NIL,
            count: 0,
        }
    }

    pub fn owner(&self) -> Option<usize> {
        (self.owner != NIL).then_some(self.owner as usize)
    }

    pub fn set_owner(&mut self, owner: Option<usize>) {
        self.owner = match owner {
            Some(index) => {
                assert!(index < task::MAX_TASKS, "turnstile owner out of range");
                index as u16
            }
            None => NIL,
        };
    }

    pub fn count(&self) -> usize {
        self.count as usize
    }

    pub fn contains(&self, index: usize) -> bool {
        let mut cursor = self.head;
        let mut steps = 0usize;
        while cursor != NIL && steps < task::MAX_TASKS {
            if cursor as usize == index {
                return true;
            }
            cursor = task::pi_next(cursor as usize);
            steps += 1;
        }
        false
    }

    /// Push a task onto the turnstile.  The caller sets its ticket first.
    /// The task records this turnstile so the PI chain walk can follow the
    /// blocked owner without scanning the table.
    pub fn enqueue(&mut self, index: usize) {
        assert!(index < task::MAX_TASKS, "turnstile waiter out of range");
        assert!(self.count < task::MAX_TASKS as u16, "turnstile overflow");
        task::set_pi_next(index, self.head);
        task::set_pi_waiting(index, self as *mut Self);
        self.head = index as u16;
        self.count += 1;
    }

    /// Remove one task.  Returns true when it was queued.
    pub fn remove(&mut self, index: usize) -> bool {
        let mut previous = NIL;
        let mut cursor = self.head;
        let mut steps = 0usize;
        while cursor != NIL && steps < task::MAX_TASKS {
            if cursor as usize == index {
                let next = task::pi_next(index);
                if previous == NIL {
                    self.head = next;
                } else {
                    task::set_pi_next(previous as usize, next);
                }
                task::set_pi_next(index, NIL);
                task::set_pi_waiting(index, ptr::null_mut());
                self.count = self.count.saturating_sub(1);
                return true;
            }
            previous = cursor;
            cursor = task::pi_next(cursor as usize);
            steps += 1;
        }
        false
    }

    /// Drop every waiter without touching user memory.
    pub fn reset(&mut self) {
        let mut cursor = self.head;
        let mut steps = 0usize;
        while cursor != NIL && steps < task::MAX_TASKS {
            let next = task::pi_next(cursor as usize);
            task::set_pi_next(cursor as usize, NIL);
            task::set_pi_waiting(cursor as usize, ptr::null_mut());
            cursor = next;
            steps += 1;
        }
        self.owner = NIL;
        self.head = NIL;
        self.count = 0;
    }

    /// Highest effective priority waiter, FIFO on equal priority.
    pub fn best(&self) -> Option<usize> {
        let mut cursor = self.head;
        let mut best = None;
        let mut best_prio = 0u8;
        let mut best_ticket = u64::MAX;
        let mut steps = 0usize;
        while cursor != NIL && steps < task::MAX_TASKS {
            let index = cursor as usize;
            let prio = task::effective_priority_index(index);
            let ticket = task::pi_ticket(index);
            if best.is_none()
                || prio > best_prio
                || (prio == best_prio && ticket < best_ticket)
            {
                best = Some(index);
                best_prio = prio;
                best_ticket = ticket;
            }
            cursor = task::pi_next(index);
            steps += 1;
        }
        best
    }

    /// Highest effective priority currently queued.
    pub fn max_priority(&self) -> u8 {
        let mut cursor = self.head;
        let mut best = 0u8;
        let mut steps = 0usize;
        while cursor != NIL && steps < task::MAX_TASKS {
            let index = cursor as usize;
            let prio = task::effective_priority_index(index);
            if prio > best {
                best = prio;
            }
            cursor = task::pi_next(index);
            steps += 1;
        }
        best
    }
}
