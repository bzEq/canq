//! x86 task-table bindings for the shared PI turnstile.
//!
//! The queue algorithm lives in `canq-common`; this file supplies the
//! architecture-specific waiter links stored in `Thread`.  Waiters are task
//! slots, so a turnstile never needs a separate waiter pool.

use canq_common::task_ref::TaskRef;
use canq_kernel_core::turnstile::{Turnstile as SharedTurnstile, WaiterOps};

use crate::task;

/// End of the intrusive waiter list / no owner.
pub const NIL: u16 = u16::MAX;

struct X86Waiters;

fn live(handle: TaskRef) -> bool {
    let index = handle.slot as usize;
    index < task::MAX_TASKS && task::generation(index) == handle.generation()
}

fn slot(handle: TaskRef) -> usize {
    handle.slot as usize
}

impl WaiterOps for X86Waiters {
    type Handle = TaskRef;

    fn next(handle: TaskRef) -> Option<TaskRef> {
        if !live(handle) {
            return None;
        }
        let next = task::pi_next(slot(handle));
        (next != NIL).then(|| task::task_ref(next as usize)).flatten()
    }

    fn set_next(handle: TaskRef, next: Option<TaskRef>) {
        if !live(handle) {
            return;
        }
        let next = next
            .filter(|next| live(*next))
            .map_or(NIL, |next| next.slot());
        task::set_pi_next(slot(handle), next);
    }

    fn set_waiting(handle: TaskRef, turnstile: *mut ()) {
        if !live(handle) {
            return;
        }
        task::set_pi_waiting(
            slot(handle),
            turnstile as *mut crate::turnstile::Turnstile,
        );
    }

    fn priority(handle: TaskRef) -> u8 {
        if !live(handle) {
            return 0;
        }
        task::effective_priority_index(slot(handle))
    }

    fn ticket(handle: TaskRef) -> u64 {
        if !live(handle) {
            return 0;
        }
        task::pi_ticket(slot(handle))
    }
}

/// PI turnstile bound to the x86 task table.
///
/// `repr(transparent)` is required: `Thread::pi_waiting` stores a pointer to
/// this wrapper, while the shared algorithm records a pointer to its inner
/// state.  Both addresses must be identical.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Turnstile(SharedTurnstile<X86Waiters>);

impl Turnstile {
    pub const fn new() -> Self {
        Self(SharedTurnstile::new())
    }

    pub fn owner(&self) -> Option<usize> {
        self.0
            .owner()
            .filter(|handle| live(*handle))
            .map(slot)
    }

    pub fn set_owner(&mut self, owner: Option<usize>) {
        match owner {
            Some(index) => {
                let handle = task::task_ref(index).expect("turnstile owner must be live");
                self.0.set_owner(Some(handle));
            }
            None => self.0.set_owner(None),
        }
    }

    pub fn count(&self) -> usize {
        self.0.count()
    }

    pub fn contains(&self, index: usize) -> bool {
        task::task_ref(index).is_some_and(|handle| self.0.contains(handle))
    }

    /// Push a task onto the turnstile.  The caller sets its ticket first.
    pub fn enqueue(&mut self, index: usize) {
        let handle = task::task_ref(index).expect("turnstile waiter must be live");
        self.0.enqueue(handle);
    }

    /// Remove one task.  Returns true when it was queued.
    pub fn remove(&mut self, index: usize) -> bool {
        task::task_ref(index).is_some_and(|handle| self.0.remove(handle))
    }

    /// Drop every waiter without touching user memory.
    pub fn reset(&mut self) {
        self.0.reset();
    }

    /// Highest effective priority waiter, FIFO on equal priority.
    pub fn best(&self) -> Option<usize> {
        self.0
            .best()
            .filter(|handle| live(*handle))
            .map(slot)
    }

    /// Highest effective priority currently queued.
    pub fn max_priority(&self) -> u8 {
        self.0.max_priority()
    }
}

impl canq_kernel_core::pi::PiQueue for Turnstile {
    type Handle = usize;
    const EMPTY: Self = Self::new();

    fn owner(&self) -> Option<usize> {
        Turnstile::owner(self)
    }

    fn set_owner(&mut self, owner: Option<usize>) {
        Turnstile::set_owner(self, owner);
    }

    fn count(&self) -> usize {
        Turnstile::count(self)
    }

    fn enqueue(&mut self, handle: usize) {
        Turnstile::enqueue(self, handle);
    }

    fn remove(&mut self, handle: usize) -> bool {
        Turnstile::remove(self, handle)
    }

    fn best(&self) -> Option<usize> {
        Turnstile::best(self)
    }

    fn max_priority(&self) -> u8 {
        Turnstile::max_priority(self)
    }

    fn reset(&mut self) {
        Turnstile::reset(self);
    }
}
