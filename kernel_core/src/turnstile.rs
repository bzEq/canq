//! Architecture-independent PI turnstile queue.
//!
//! A turnstile owns the current owner and an intrusive priority/FIFO waiter
//! list.  The actual task table and links live in the architecture crate;
//! this module only implements the ordering and list algorithm through the
//! [`WaiterOps`] trait.
//!
//! All methods must be called with the kernel's turnstile/PI lock held.

use crate::futex::WaiterOrder;

/// Task-table operations needed by a turnstile.
pub trait WaiterOps {
    /// Opaque waiter handle (a task slot, generation-tagged reference, or
    /// architecture pointer).
    type Handle: Copy + Eq;

    fn next(handle: Self::Handle) -> Option<Self::Handle>;
    fn set_next(handle: Self::Handle, next: Option<Self::Handle>);
    /// Record which turnstile the waiter is blocked on.  The identity is
    /// erased to a plain integer — the turnstile's address as `usize` — so
    /// the common code stays independent of the architecture's turnstile
    /// type.  `0` is the "not blocked" sentinel; no Canq turnstile is ever
    /// mapped at address 0.
    fn set_waiting(handle: Self::Handle, waiting: usize);
    fn priority(handle: Self::Handle) -> u8;
    fn ticket(handle: Self::Handle) -> u64;
}

/// Turnstile state.  `Orders` supplies the task-table accessors.
pub struct Turnstile<Orders: WaiterOps> {
    owner: Option<Orders::Handle>,
    head: Option<Orders::Handle>,
    count: usize,
}

impl<Orders: WaiterOps> Turnstile<Orders> {
    pub const fn new() -> Self {
        Self {
            owner: None,
            head: None,
            count: 0,
        }
    }

    pub fn owner(&self) -> Option<Orders::Handle> {
        self.owner
    }

    pub fn set_owner(&mut self, owner: Option<Orders::Handle>) {
        self.owner = owner;
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn contains(&self, handle: Orders::Handle) -> bool {
        let mut cursor = self.head;
        let mut steps = 0usize;
        while let Some(current) = cursor {
            if current == handle {
                return true;
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        false
    }

    /// Push a waiter and record `waiting` in the task's blocked-on field.
    /// The caller assigns its FIFO ticket first.
    pub fn enqueue_at(&mut self, handle: Orders::Handle, waiting: usize) {
        Orders::set_next(handle, self.head);
        Orders::set_waiting(handle, waiting);
        self.head = Some(handle);
        self.count += 1;
    }

    /// Push a waiter whose blocked-on pointer is this turnstile.
    pub fn enqueue(&mut self, handle: Orders::Handle) {
        let waiting = self as *const Self as usize;
        self.enqueue_at(handle, waiting);
    }

    /// Remove one waiter.  Returns true when it was queued.
    pub fn remove(&mut self, handle: Orders::Handle) -> bool {
        let mut previous = None;
        let mut cursor = self.head;
        let mut steps = 0usize;
        while let Some(current) = cursor {
            if current == handle {
                let next = Orders::next(current);
                if let Some(previous) = previous {
                    Orders::set_next(previous, next);
                } else {
                    self.head = next;
                }
                Orders::set_next(handle, None);
                Orders::set_waiting(handle, 0);
                self.count = self.count.saturating_sub(1);
                return true;
            }
            if steps >= self.count {
                break;
            }
            previous = cursor;
            cursor = Orders::next(current);
            steps += 1;
        }
        false
    }

    /// Drop every waiter without touching user memory.
    pub fn reset(&mut self) {
        let mut cursor = self.head;
        let mut steps = 0usize;
        while let Some(current) = cursor {
            let next = Orders::next(current);
            Orders::set_next(current, None);
            Orders::set_waiting(current, 0);
            if steps >= self.count {
                break;
            }
            cursor = next;
            steps += 1;
        }
        self.owner = None;
        self.head = None;
        self.count = 0;
    }

    /// Highest effective priority waiter, FIFO on equal priority.
    pub fn best(&self) -> Option<Orders::Handle> {
        let mut cursor = self.head;
        let mut best: Option<(Orders::Handle, WaiterOrder)> = None;
        let mut steps = 0usize;
        while let Some(current) = cursor {
            let order = WaiterOrder::new(Orders::priority(current), Orders::ticket(current));
            if best
                .as_ref()
                .map_or(true, |(_, best_order)| order.before(best_order))
            {
                best = Some((current, order));
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        best.map(|(handle, _)| handle)
    }

    /// Highest effective priority currently queued.
    pub fn max_priority(&self) -> u8 {
        let mut cursor = self.head;
        let mut best = 0u8;
        let mut steps = 0usize;
        while let Some(current) = cursor {
            let prio = Orders::priority(current);
            if prio > best {
                best = prio;
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        best
    }
}

impl<Orders: WaiterOps> Clone for Turnstile<Orders> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner,
            head: self.head,
            count: self.count,
        }
    }
}

impl<Orders: WaiterOps> Copy for Turnstile<Orders> {}

impl<Orders: WaiterOps> Default for Turnstile<Orders> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

    // The mock task table is process-global; serialize tests that mutate it.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const N: usize = 8;
    static NEXT: [AtomicU8; N] = [
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
        AtomicU8::new(0xff),
    ];
    static PRIO: [AtomicU8; N] = [
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
    ];
    static TICKET: [AtomicU64; N] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    static WAITING: [AtomicU8; N] = [
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
    ];

    struct TestOps;

    impl WaiterOps for TestOps {
        type Handle = u8;

        fn next(handle: u8) -> Option<u8> {
            let next = NEXT[handle as usize].load(Ordering::Relaxed);
            (next != 0xff).then_some(next)
        }

        fn set_next(handle: u8, next: Option<u8>) {
            NEXT[handle as usize].store(next.unwrap_or(0xff), Ordering::Relaxed);
        }

        fn set_waiting(handle: u8, waiting: usize) {
            WAITING[handle as usize].store((waiting != 0) as u8, Ordering::Relaxed);
        }

        fn priority(handle: u8) -> u8 {
            PRIO[handle as usize].load(Ordering::Relaxed)
        }

        fn ticket(handle: u8) -> u64 {
            TICKET[handle as usize].load(Ordering::Relaxed)
        }
    }

    fn reset_slots() {
        for i in 0..N {
            NEXT[i].store(0xff, Ordering::Relaxed);
            PRIO[i].store(0, Ordering::Relaxed);
            TICKET[i].store(0, Ordering::Relaxed);
            WAITING[i].store(0, Ordering::Relaxed);
        }
    }

    #[test]
    fn orders_by_priority_then_ticket() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_slots();
        let mut t = Turnstile::<TestOps>::new();
        for (handle, prio, ticket) in [(1, 8, 1), (2, 24, 9), (3, 24, 8), (4, 16, 2)] {
            PRIO[handle].store(prio, Ordering::Relaxed);
            TICKET[handle].store(ticket, Ordering::Relaxed);
            t.enqueue(handle as u8);
        }
        assert_eq!(t.count(), 4);
        assert_eq!(t.best(), Some(3));
        assert_eq!(t.max_priority(), 24);
        assert!(t.contains(1));
        assert!(!t.contains(7));
    }

    #[test]
    fn remove_and_reset_clear_links() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_slots();
        let mut t = Turnstile::<TestOps>::new();
        for handle in 1..=3 {
            t.enqueue(handle);
        }
        assert!(t.remove(2));
        assert!(!t.remove(2));
        assert_eq!(t.count(), 2);
        assert!(!t.contains(2));
        assert!(WAITING[2].load(Ordering::Relaxed) == 0);
        t.reset();
        assert_eq!(t.count(), 0);
        assert_eq!(t.owner(), None);
        assert!(!t.contains(1));
        assert!(WAITING[1].load(Ordering::Relaxed) == 0);
    }

    #[test]
    fn owner_round_trip() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mut t = Turnstile::<TestOps>::new();
        t.set_owner(Some(3));
        assert_eq!(t.owner(), Some(3));
        t.set_owner(None);
        assert_eq!(t.owner(), None);
    }
}
