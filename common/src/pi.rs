//! Architecture-independent PI futex table.
//!
//! Both kernels keep a bounded table of PI futex states keyed by
//! [`crate::futex::Key`].  The user-word protocol (LOCK_PI/UNLOCK_PI,
//! OWNER_DIED, requeue and timeouts) is architecture-specific, but the table
//! lifecycle is not: lookup, allocation with eviction, owner handoff,
//! waiter access and address-space teardown all follow the same rules.
//!
//! [`PiQueue`] supplies the kernel's turnstile binding.  The RISC-V binding
//! stores raw task pointers and retains the owner; the x86 binding stores
//! task-slot indices and relies on the scheduler's exit sweep.  Those
//! lifetime rules stay in the binding, so the common table never needs to
//! know what a handle is.

use core::ops::{Deref, DerefMut};

use crate::futex::Key;

/// A turnstile bound to one kernel's task table.
///
/// All methods run under the kernel's PI table lock.  `set_owner` and `reset`
/// are also responsible for releasing the previous owner's lifetime reference
/// (if the binding uses one).
pub trait PiQueue {
    /// Opaque waiter/owner handle.
    type Handle: Copy + Eq;

    /// Const empty value used to build a static table.
    const EMPTY: Self;

    fn owner(&self) -> Option<Self::Handle>;
    fn set_owner(&mut self, owner: Option<Self::Handle>);
    fn count(&self) -> usize;
    fn enqueue(&mut self, handle: Self::Handle);
    fn remove(&mut self, handle: Self::Handle) -> bool;
    fn best(&self) -> Option<Self::Handle>;
    fn max_priority(&self) -> u8;
    /// Drop every waiter and release the owner (used by eviction and
    /// address-space teardown).
    fn reset(&mut self);
}

/// One PI futex entry.
pub struct PiEntry<Q: PiQueue> {
    pub used: bool,
    pub key: Key,
    /// Last virtual address used to access the word.
    pub va: u64,
    /// User-visible owner TID, which can outlive a dead owner handle.
    pub owner_tid: u32,
    /// Waiter reserved by UNLOCK_PI before the user word is written.
    pub handoff_tid: u32,
    pub turnstile: Q,
}

impl<Q: PiQueue> PiEntry<Q> {
    pub const EMPTY: Self = Self {
        used: false,
        key: Key::private(0, 0),
        va: 0,
        owner_tid: 0,
        handoff_tid: 0,
        turnstile: Q::EMPTY,
    };
}

impl<Q: PiQueue> Deref for PiEntry<Q> {
    type Target = Q;

    fn deref(&self) -> &Q {
        &self.turnstile
    }
}

impl<Q: PiQueue> DerefMut for PiEntry<Q> {
    fn deref_mut(&mut self) -> &mut Q {
        &mut self.turnstile
    }
}

/// Bounded PI futex table shared by the two kernels.
pub struct PiTable<Q: PiQueue, const N: usize> {
    entries: [PiEntry<Q>; N],
}

impl<Q: PiQueue, const N: usize> PiTable<Q, N> {
    pub const fn new() -> Self {
        Self {
            entries: [const { PiEntry::EMPTY }; N],
        }
    }

    pub fn entries(&self) -> &[PiEntry<Q>; N] {
        &self.entries
    }

    pub fn entries_mut(&mut self) -> &mut [PiEntry<Q>; N] {
        &mut self.entries
    }

    pub fn find(&self, key: Key) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.used && entry.key == key)
    }

    /// Find an entry for `key`, creating one (evicting an entry with no
    /// waiters when the table is full) if needed.
    ///
    /// `update_va` replaces the cached address on an existing entry; the
    /// owner is always refreshed so a stale handle cannot survive a user-word
    /// repair.  Returns `None` when every entry still has waiters.
    pub fn get_or_create(
        &mut self,
        key: Key,
        va: u64,
        owner: Option<Q::Handle>,
        owner_tid: u32,
        update_va: bool,
    ) -> Option<usize> {
        if let Some(index) = self.find(key) {
            if update_va {
                self.entries[index].va = va;
            }
            self.entries[index].owner_tid = owner_tid;
            self.entries[index].turnstile.set_owner(owner);
            return Some(index);
        }

        let index = self
            .entries
            .iter()
            .position(|entry| !entry.used)
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.turnstile.count() == 0)
            })?;
        self.clear(index);
        let entry = &mut self.entries[index];
        entry.used = true;
        entry.key = key;
        entry.va = va;
        entry.owner_tid = owner_tid;
        entry.handoff_tid = 0;
        entry.turnstile.set_owner(owner);
        Some(index)
    }

    /// Replace an entry's owner handle, transferring the lifetime reference.
    pub fn set_owner(&mut self, index: usize, owner: Option<Q::Handle>) {
        self.entries[index].turnstile.set_owner(owner);
    }

    /// Release every entry whose key is private to `root`.
    pub fn forget_private_root(&mut self, root: u64) {
        for index in 0..N {
            if self.entries[index].used
                && !self.entries[index].key.const_shared()
                && self.entries[index].key.root() == root
            {
                self.clear(index);
            }
        }
    }

    /// Release the entry's owner and waiters, then mark it unused.
    pub fn clear(&mut self, index: usize) {
        self.entries[index].turnstile.reset();
        self.entries[index] = PiEntry::EMPTY;
    }

    pub fn waiter_count(&self, index: usize) -> usize {
        self.entries[index].turnstile.count()
    }

    pub fn best_waiter(&self, index: usize) -> Option<Q::Handle> {
        self.entries[index].turnstile.best()
    }

    pub fn enqueue(&mut self, index: usize, handle: Q::Handle) {
        self.entries[index].turnstile.enqueue(handle);
    }

    pub fn remove_waiter(&mut self, index: usize, handle: Q::Handle) -> bool {
        self.entries[index].turnstile.remove(handle)
    }

    /// Pop the highest-priority waiter.
    pub fn take_best(&mut self, index: usize) -> Option<Q::Handle> {
        let handle = self.entries[index].turnstile.best()?;
        if self.entries[index].turnstile.remove(handle) {
            Some(handle)
        } else {
            None
        }
    }
}

impl<Q: PiQueue, const N: usize> Deref for PiTable<Q, N> {
    type Target = [PiEntry<Q>; N];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl<Q: PiQueue, const N: usize> DerefMut for PiTable<Q, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static REFS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    fn take_refs() -> (usize, usize) {
        REFS.with(|refs| refs.replace((0, 0)))
    }

    #[derive(Clone, Copy)]
    struct MockQueue {
        owner: Option<u8>,
        waiters: [u8; 4],
        count: usize,
    }

    impl MockQueue {
        const EMPTY_Q: Self = Self {
            owner: None,
            waiters: [0; 4],
            count: 0,
        };
    }

    impl PiQueue for MockQueue {
        type Handle = u8;
        const EMPTY: Self = Self::EMPTY_Q;

        fn owner(&self) -> Option<u8> {
            self.owner
        }

        fn set_owner(&mut self, owner: Option<u8>) {
            if self.owner == owner {
                return;
            }
            if owner.is_some() {
                REFS.with(|refs| {
                    let (retains, releases) = refs.get();
                    refs.set((retains + 1, releases));
                });
            }
            if self.owner.is_some() {
                REFS.with(|refs| {
                    let (retains, releases) = refs.get();
                    refs.set((retains, releases + 1));
                });
            }
            self.owner = owner;
        }

        fn count(&self) -> usize {
            self.count
        }

        fn enqueue(&mut self, handle: u8) {
            self.waiters[self.count] = handle;
            self.count += 1;
        }

        fn remove(&mut self, handle: u8) -> bool {
            for i in 0..self.count {
                if self.waiters[i] == handle {
                    for j in i..self.count - 1 {
                        self.waiters[j] = self.waiters[j + 1];
                    }
                    self.count -= 1;
                    return true;
                }
            }
            false
        }

        fn best(&self) -> Option<u8> {
            (self.count != 0).then_some(self.waiters[0])
        }

        fn max_priority(&self) -> u8 {
            0
        }

        fn reset(&mut self) {
            if self.owner.take().is_some() {
                REFS.with(|refs| {
                    let (retains, releases) = refs.get();
                    refs.set((retains, releases + 1));
                });
            }
            self.count = 0;
        }
    }

    #[test]
    fn insert_find_and_owner_handoff() {
        take_refs();
        let mut table: PiTable<MockQueue, 4> = PiTable::new();
        let key = Key::private(7, 0x1000);
        let index = table
            .get_or_create(key, 0x1000, Some(1), 11, true)
            .expect("entry");
        assert_eq!(table.find(key), Some(index));
        assert_eq!(table[index].owner_tid, 11);
        assert_eq!(take_refs(), (1, 0));

        // Refreshing the same owner must not retain or release again.
        table.get_or_create(key, 0x2000, Some(1), 11, true);
        assert_eq!(table[index].va, 0x2000);
        assert_eq!(take_refs(), (0, 0));

        table.set_owner(index, Some(2));
        assert_eq!(take_refs(), (1, 1));
        table.clear(index);
        assert_eq!(take_refs(), (0, 1));
        assert!(!table[index].used);
    }

    #[test]
    fn evicts_only_entries_without_waiters() {
        let mut table: PiTable<MockQueue, 1> = PiTable::new();
        let a = table
            .get_or_create(Key::private(1, 1), 1, None, 0, false)
            .unwrap();
        table.enqueue(a, 9);
        // The only slot is in use and has a waiter: allocation fails.
        assert!(table
            .get_or_create(Key::private(1, 2), 2, None, 0, false)
            .is_none());
        table.remove_waiter(a, 9);
        // The waiter-free slot is reused for the new key.
        let b = table
            .get_or_create(Key::private(1, 2), 2, None, 0, false)
            .unwrap();
        assert_eq!(b, a);
        assert_eq!(table.find(Key::private(1, 2)), Some(b));
        assert_eq!(table.find(Key::private(1, 1)), None);
    }

    #[test]
    fn teardown_drops_only_private_root_entries() {
        let mut table: PiTable<MockQueue, 4> = PiTable::new();
        let private = table
            .get_or_create(Key::private(7, 0x10), 0x10, Some(1), 1, false)
            .unwrap();
        let shared = table
            .get_or_create(Key::shared(7, 0x20, 0x9000, 0x20), 0x20, Some(2), 2, false)
            .unwrap();
        table.forget_private_root(7);
        assert!(!table[private].used);
        assert!(table[shared].used);
        assert_eq!(table[shared].owner_tid, 2);
    }

    #[test]
    fn take_best_pops_the_queue_head() {
        let mut table: PiTable<MockQueue, 2> = PiTable::new();
        let index = table
            .get_or_create(Key::private(1, 1), 1, None, 0, false)
            .unwrap();
        table.enqueue(index, 5);
        table.enqueue(index, 6);
        assert_eq!(table.take_best(index), Some(5));
        assert_eq!(table.waiter_count(index), 1);
        assert_eq!(table.best_waiter(index), Some(6));
    }
}
