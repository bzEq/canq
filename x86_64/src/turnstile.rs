//! x86 task-table bindings for the shared PI turnstile.
//!
//! The queue algorithm lives in `canq-common`; this file supplies the
//! architecture-specific waiter links stored in `Thread`.  Waiters are task
//! slots, so a turnstile never needs a separate waiter pool.

use canq_common::turnstile::{Turnstile as SharedTurnstile, WaiterOps};

use crate::task;

/// End of the intrusive waiter list / no owner.
pub const NIL: u16 = u16::MAX;

struct X86Waiters;

impl WaiterOps for X86Waiters {
    type Handle = u16;

    fn next(handle: u16) -> Option<u16> {
        let next = task::pi_next(handle as usize);
        (next != NIL).then_some(next)
    }

    fn set_next(handle: u16, next: Option<u16>) {
        task::set_pi_next(handle as usize, next.unwrap_or(NIL));
    }

    fn set_waiting(handle: u16, turnstile: *mut ()) {
        task::set_pi_waiting(
            handle as usize,
            turnstile as *mut crate::turnstile::Turnstile,
        );
    }

    fn priority(handle: u16) -> u8 {
        task::effective_priority_index(handle as usize)
    }

    fn ticket(handle: u16) -> u64 {
        task::pi_ticket(handle as usize)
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
        self.0.owner().map(|handle| handle as usize)
    }

    pub fn set_owner(&mut self, owner: Option<usize>) {
        match owner {
            Some(index) => {
                assert!(index < task::MAX_TASKS, "turnstile owner out of range");
                self.0.set_owner(Some(index as u16));
            }
            None => self.0.set_owner(None),
        }
    }

    pub fn count(&self) -> usize {
        self.0.count()
    }

    pub fn contains(&self, index: usize) -> bool {
        index < task::MAX_TASKS && self.0.contains(index as u16)
    }

    /// Push a task onto the turnstile.  The caller sets its ticket first.
    pub fn enqueue(&mut self, index: usize) {
        assert!(index < task::MAX_TASKS, "turnstile waiter out of range");
        self.0.enqueue(index as u16);
    }

    /// Remove one task.  Returns true when it was queued.
    pub fn remove(&mut self, index: usize) -> bool {
        index < task::MAX_TASKS && self.0.remove(index as u16)
    }

    /// Drop every waiter without touching user memory.
    pub fn reset(&mut self) {
        self.0.reset();
    }

    /// Highest effective priority waiter, FIFO on equal priority.
    pub fn best(&self) -> Option<usize> {
        self.0.best().map(|handle| handle as usize)
    }

    /// Highest effective priority currently queued.
    pub fn max_priority(&self) -> u8 {
        self.0.max_priority()
    }
}

impl canq_common::pi::PiQueue for Turnstile {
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
