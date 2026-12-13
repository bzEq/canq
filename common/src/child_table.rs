//! Fixed-capacity child-slot table shared by the scheduler and `wait`.
//!
//! Only the parent mutates its table; the child never writes its parent's
//! table.  Atomics keep the table readable from diagnostics without locks.
//! The pure allocator is Kani-checked in `verify/`.

use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

/// Maximum children a process can have outstanding at once.  A desktop
/// session keeps long-lived clients and also spawns short-lived glycin
/// loaders and helpers, so the old 32-slot table ran out during startup
/// retries.
pub const MAX_CHILDREN: usize = 64;

/// Return the first free slot in `occupied`, or `None` when all bits are set.
pub const fn first_free_slot(occupied: u64) -> Option<usize> {
    let mut i = 0;
    while i < MAX_CHILDREN {
        if occupied & (1u64 << i) == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub struct ChildTable<T> {
    slots: [AtomicPtr<T>; MAX_CHILDREN],
}

impl<T> ChildTable<T> {
    pub const fn new() -> Self {
        Self {
            slots: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CHILDREN],
        }
    }

    fn occupied(&self) -> u64 {
        let mut mask = 0u64;
        let mut i = 0;
        while i < MAX_CHILDREN {
            if !self.slots[i].load(Ordering::Acquire).is_null() {
                mask |= 1u64 << i;
            }
            i += 1;
        }
        mask
    }

    /// Find a free slot without installing a child.
    pub fn find_free(&self) -> Option<usize> {
        first_free_slot(self.occupied())
    }

    /// Install `child` in the first free slot.
    pub fn add(&self, child: *mut T) -> Option<usize> {
        let slot = self.find_free()?;
        self.slots[slot].store(child, Ordering::Release);
        Some(slot)
    }

    pub fn get(&self, slot: usize) -> *mut T {
        assert!(slot < MAX_CHILDREN);
        self.slots[slot].load(Ordering::Acquire)
    }

    /// Remove and return the child in `slot`.
    pub fn take(&self, slot: usize) -> *mut T {
        assert!(slot < MAX_CHILDREN);
        self.slots[slot].swap(ptr::null_mut(), Ordering::AcqRel)
    }

    pub fn count(&self) -> usize {
        self.occupied().count_ones() as usize
    }
}
