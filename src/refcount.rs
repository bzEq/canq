//! Reference-counted address-space ownership.
//!
//! Kept deliberately small and architecture independent so the same source is
//! checked by Kani and used by the kernel.

#[cfg(not(loom))]
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicUsize, Ordering};

pub struct RefCount(AtomicUsize);

impl RefCount {
    pub fn new(n: usize) -> Self {
        assert!(n > 0);
        Self(AtomicUsize::new(n))
    }

    pub fn get(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    /// Add a reference.  Panics on a zero or overflowed count.
    pub fn retain(&self) {
        let old = self.0.fetch_add(1, Ordering::AcqRel);
        assert!(old != 0 && old != usize::MAX, "refcount overflow");
    }

    /// Drop a reference.  Returns true when this was the last one.
    pub fn release(&self) -> bool {
        let old = self.0.fetch_sub(1, Ordering::AcqRel);
        assert!(old > 0, "refcount underflow");
        old == 1
    }

    /// Clear the count after the owning object has been destroyed.
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}
