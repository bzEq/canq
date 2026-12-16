//! Architecture-independent per-priority FIFO runqueue buckets.
//!
//! The kernels keep task slots in different storage, so this module operates
//! on generation-tagged [`TaskRef`] handles and reaches the intrusive links
//! through [`BucketTask`].  One bucket exists per priority; `nonempty` makes
//! selecting the highest occupied bucket O(1).  Enqueue, unlink and removal
//! are O(1); kernels that need affinity-aware selection walk one bucket and
//! use the exposed head/link accessors.

use canq_common::task_ref::TaskRef;

/// Highest representable priority, matching `common::priority::PRIO_MAX`.
pub const QUEUE_LEVELS: usize = 32;

/// Task-table accessors needed by a ready queue.
pub trait BucketTask {
    fn next(handle: TaskRef) -> Option<TaskRef>;
    fn set_next(handle: TaskRef, next: Option<TaskRef>);
    fn prev(handle: TaskRef) -> Option<TaskRef>;
    fn set_prev(handle: TaskRef, prev: Option<TaskRef>);
    /// Priority bucket that currently links `handle`.  Callers update this
    /// before a push or reprioritize.
    fn priority(handle: TaskRef) -> u8;
}

#[derive(Clone, Copy)]
pub struct PriorityQueue<const N: usize> {
    heads: [TaskRef; N],
    tails: [TaskRef; N],
    nonempty: u32,
}

impl<const N: usize> PriorityQueue<N> {
    pub const fn new() -> Self {
        assert!(N <= QUEUE_LEVELS);
        Self {
            heads: [TaskRef::NONE; N],
            tails: [TaskRef::NONE; N],
            nonempty: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nonempty == 0
    }

    /// Highest occupied priority bucket, if any.
    pub fn highest(&self) -> Option<u8> {
        if self.nonempty == 0 {
            None
        } else {
            Some((31 - self.nonempty.leading_zeros()) as u8)
        }
    }

    pub fn bucket_empty(&self, priority: u8) -> bool {
        self.nonempty & (1u32 << priority) == 0
    }

    pub fn head(&self, priority: u8) -> Option<TaskRef> {
        let head = self.heads[priority as usize];
        (!head.is_none()).then_some(head)
    }

    pub fn tail(&self, priority: u8) -> Option<TaskRef> {
        let tail = self.tails[priority as usize];
        (!tail.is_none()).then_some(tail)
    }

    /// Append `handle` to `priority`'s FIFO bucket.
    pub fn push<O: BucketTask>(&mut self, handle: TaskRef, priority: u8) {
        assert!(!handle.is_none(), "queued a null task handle");
        let p = priority as usize;
        assert!(p < N, "task priority out of range");
        assert_eq!(O::priority(handle), priority, "bucket/task priority mismatch");
        let head = self.heads[p];
        let tail = self.tails[p];
        O::set_next(handle, None);
        O::set_prev(handle, (!tail.is_none()).then_some(tail));
        if head.is_none() {
            self.heads[p] = handle;
        } else {
            O::set_next(tail, Some(handle));
        }
        self.tails[p] = handle;
        self.nonempty |= 1u32 << p;
    }

    /// Unlink `handle` from its recorded bucket.
    pub fn remove<O: BucketTask>(&mut self, handle: TaskRef) -> bool {
        if handle.is_none() {
            return false;
        }
        let priority = O::priority(handle) as usize;
        assert!(priority < N, "task priority out of range");
        let prev = O::prev(handle);
        let next = O::next(handle);
        if prev.is_none() && self.heads[priority] != handle {
            return false;
        }
        if let Some(prev) = prev {
            O::set_next(prev, next);
        } else {
            self.heads[priority] = next.unwrap_or(TaskRef::NONE);
        }
        if let Some(next) = next {
            O::set_prev(next, prev);
        } else {
            self.tails[priority] = prev.unwrap_or(TaskRef::NONE);
        }
        O::set_next(handle, None);
        O::set_prev(handle, None);
        if self.heads[priority].is_none() {
            self.nonempty &= !(1u32 << priority);
        }
        true
    }

    /// Pop the head of the highest occupied bucket.
    pub fn pop<O: BucketTask>(&mut self) -> Option<(u8, TaskRef)> {
        let priority = self.highest()?;
        let handle = self.head(priority)?;
        if !self.remove::<O>(handle) {
            return None;
        }
        Some((priority, handle))
    }
}

impl<const N: usize> Default for PriorityQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU8, AtomicU16, Ordering};

    const N: usize = 4;
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static NEXT: [AtomicU16; N] = [
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
    ];
    static PREV: [AtomicU16; N] = [
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
        AtomicU16::new(u16::MAX),
    ];
    static PRIO: [AtomicU8; N] = [
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
    ];

    struct TestOps;

    impl BucketTask for TestOps {
        fn next(handle: TaskRef) -> Option<TaskRef> {
            let next = NEXT[handle.slot as usize].load(Ordering::Relaxed);
            (next != u16::MAX).then(|| TaskRef::new(next, 1))
        }

        fn set_next(handle: TaskRef, next: Option<TaskRef>) {
            NEXT[handle.slot as usize]
                .store(next.map_or(u16::MAX, |next| next.slot), Ordering::Relaxed);
        }

        fn prev(handle: TaskRef) -> Option<TaskRef> {
            let prev = PREV[handle.slot as usize].load(Ordering::Relaxed);
            (prev != u16::MAX).then(|| TaskRef::new(prev, 1))
        }

        fn set_prev(handle: TaskRef, prev: Option<TaskRef>) {
            PREV[handle.slot as usize]
                .store(prev.map_or(u16::MAX, |prev| prev.slot), Ordering::Relaxed);
        }

        fn priority(handle: TaskRef) -> u8 {
            PRIO[handle.slot as usize].load(Ordering::Relaxed)
        }
    }

    fn task(slot: u16, priority: u8) -> TaskRef {
        PRIO[slot as usize].store(priority, Ordering::Relaxed);
        NEXT[slot as usize].store(u16::MAX, Ordering::Relaxed);
        PREV[slot as usize].store(u16::MAX, Ordering::Relaxed);
        TaskRef::new(slot, 1)
    }

    #[test]
    fn fifo_within_bucket_and_highest_first() {
        let _guard = TEST_LOCK.lock();
        let mut queue = PriorityQueue::<N>::new();
        let low = task(0, 1);
        let high1 = task(1, 3);
        let high2 = task(2, 3);
        queue.push::<TestOps>(low, 1);
        queue.push::<TestOps>(high1, 3);
        queue.push::<TestOps>(high2, 3);
        assert_eq!(queue.highest(), Some(3));
        assert_eq!(queue.pop::<TestOps>(), Some((3, high1)));
        assert_eq!(queue.pop::<TestOps>(), Some((3, high2)));
        assert_eq!(queue.pop::<TestOps>(), Some((1, low)));
        assert!(queue.is_empty());
    }

    #[test]
    fn remove_updates_links_and_bitmap() {
        let _guard = TEST_LOCK.lock();
        let mut queue = PriorityQueue::<N>::new();
        let a = task(0, 3);
        let b = task(1, 3);
        let c = task(2, 3);
        queue.push::<TestOps>(a, 3);
        queue.push::<TestOps>(b, 3);
        queue.push::<TestOps>(c, 3);
        assert!(queue.remove::<TestOps>(b));
        assert_eq!(queue.head(3), Some(a));
        assert_eq!(NEXT[0].load(Ordering::Relaxed), 2);
        assert_eq!(PREV[2].load(Ordering::Relaxed), 0);
        assert!(queue.remove::<TestOps>(a));
        assert_eq!(queue.head(3), Some(c));
        assert!(queue.remove::<TestOps>(c));
        assert!(queue.bucket_empty(3));
    }

    #[test]
    fn move_between_buckets() {
        let _guard = TEST_LOCK.lock();
        let mut queue = PriorityQueue::<N>::new();
        let a = task(0, 3);
        queue.push::<TestOps>(a, 3);
        assert!(queue.remove::<TestOps>(a));
        PRIO[0].store(3, Ordering::Relaxed);
        queue.push::<TestOps>(a, 3);
        assert_eq!(queue.highest(), Some(3));
        assert_eq!(queue.pop::<TestOps>(), Some((3, a)));
    }
}
