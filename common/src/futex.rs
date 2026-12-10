//! Linux futex ABI shared by the RISC-V and x86_64 kernels.
//!
//! Only the ABI and the pure PI word/key rules live here.  The wait queues,
//! page-table lookups and scheduler interactions stay in the architecture
//! crates until the shared PI table lands.

use core::fmt;

/// Command field of the futex operation.
pub const CMD_MASK: u32 = 0x7f;
/// `FUTEX_PRIVATE_FLAG`: the futex is private to one address space.
pub const PRIVATE_FLAG: u32 = 0x80;
/// `FUTEX_CLOCK_REALTIME`: the timeout is an absolute `CLOCK_REALTIME` value.
pub const CLOCK_REALTIME: u32 = 0x100;

pub const WAIT: u32 = 0;
pub const WAKE: u32 = 1;
pub const FD: u32 = 2;
pub const REQUEUE: u32 = 3;
pub const CMP_REQUEUE: u32 = 4;
pub const WAKE_OP: u32 = 5;
pub const LOCK_PI: u32 = 6;
pub const UNLOCK_PI: u32 = 7;
pub const TRYLOCK_PI: u32 = 8;
pub const WAIT_BITSET: u32 = 9;
pub const WAKE_BITSET: u32 = 10;
pub const WAIT_REQUEUE_PI: u32 = 11;
pub const CMP_REQUEUE_PI: u32 = 12;
pub const LOCK_PI2: u32 = 13;

/// Every bit in a `FUTEX_WAKE_BITSET` word.
pub const BITSET_MATCH_ANY: u32 = 0xffff_ffff;

/// A thread id is stored in the low 30 bits of a futex word.
pub const TID_MASK: u32 = 0x3fff_ffff;
/// At least one waiter is queued in the kernel.
pub const WAITERS: u32 = 0x8000_0000;
/// The previous owner died while holding the futex.
pub const OWNER_DIED: u32 = 0x4000_0000;

/// Decode the command from a raw `SYS_FUTEX` operation.
#[inline]
pub const fn cmd(op: u32) -> u32 {
    op & CMD_MASK
}

/// Whether the operation asked for a private futex.
#[inline]
pub const fn private(op: u32) -> bool {
    op & PRIVATE_FLAG != 0
}

/// Whether the operation asked for an absolute realtime timeout.
#[inline]
pub const fn realtime(op: u32) -> bool {
    op & CLOCK_REALTIME != 0
}

/// TID stored in a futex word.
#[inline]
pub const fn tid(word: u32) -> u32 {
    word & TID_MASK
}

/// `FUTEX_WAITERS` is set.
#[inline]
pub const fn has_waiters(word: u32) -> bool {
    word & WAITERS != 0
}

/// `FUTEX_OWNER_DIED` is set.
#[inline]
pub const fn owner_died(word: u32) -> bool {
    word & OWNER_DIED != 0
}

/// Build the word written when an owner hands the futex to `next_tid`.
#[inline]
pub const fn handoff(next_tid: u32, owner_died: bool, waiters: bool) -> u32 {
    (next_tid & TID_MASK)
        | if owner_died { OWNER_DIED } else { 0 }
        | if waiters { WAITERS } else { 0 }
}

/// Add the waiters bit to a word without changing its tid/owner-death bits.
#[inline]
pub const fn with_waiters(word: u32) -> u32 {
    word | WAITERS
}

/// Identity of one PI futex.
///
/// Private futexes are keyed by page-table root plus virtual address.
/// Shared futexes are keyed by physical page plus offset, so two address
/// spaces mapping the same page find the same kernel entry.
#[derive(Clone, Copy)]
pub struct Key {
    shared: bool,
    root: u64,
    va: u64,
    page: u64,
    off: u64,
}

impl Key {
    /// Key for a private futex.
    #[inline]
    pub const fn private(root: u64, va: u64) -> Self {
        Self {
            shared: false,
            root,
            va,
            page: 0,
            off: 0,
        }
    }

    /// Key for a shared futex backed by `page` at `off`.
    #[inline]
    pub const fn shared(root: u64, va: u64, page: u64, off: u64) -> Self {
        Self {
            shared: true,
            root,
            va,
            page,
            off,
        }
    }

    #[inline]
    pub const fn const_shared(&self) -> bool {
        self.shared
    }

    #[inline]
    pub const fn root(&self) -> u64 {
        self.root
    }

    #[inline]
    pub const fn va(&self) -> u64 {
        self.va
    }

    /// A shared and a private key never match, even if the page numbers
    /// happen to coincide.  Shared keys ignore the page-table root; private
    /// keys ignore the physical page.
    #[inline]
    pub fn matches(&self, other: &Self) -> bool {
        if self.shared || other.shared {
            self.shared == other.shared && self.page == other.page && self.off == other.off
        } else {
            self.root == other.root && self.va == other.va
        }
    }
}

impl PartialEq for Key {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.matches(other)
    }
}

impl Eq for Key {}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.shared {
            f.debug_struct("Key")
                .field("shared", &true)
                .field("page", &self.page)
                .field("off", &self.off)
                .finish()
        } else {
            f.debug_struct("Key")
                .field("shared", &false)
                .field("root", &self.root)
                .field("va", &self.va)
                .finish()
        }
    }
}

/// Ordering key for a PI waiter: higher effective priority first, FIFO on
/// equal priority.  `ticket` is a monotonically increasing sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaiterOrder {
    pub prio: u8,
    pub ticket: u64,
}

impl WaiterOrder {
    #[inline]
    pub const fn new(prio: u8, ticket: u64) -> Self {
        Self { prio, ticket }
    }

    /// True when `self` should be handed the futex before `other`.
    #[inline]
    pub fn before(&self, other: &Self) -> bool {
        self.prio > other.prio || (self.prio == other.prio && self.ticket < other.ticket)
    }
}

/// Bounded visited set used by iterative PI chain walks.
///
/// The caller supplies the live-task bound.  A duplicate or full set stops
/// the walk, so an ownership cycle cannot loop forever.
pub struct Visited<T: Copy + Eq, const N: usize> {
    entries: [Option<T>; N],
    len: usize,
}

impl<T: Copy + Eq, const N: usize> Visited<T, N> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            len: 0,
        }
    }

    /// Insert `value`, returning false when it was already present or the
    /// set is full.
    pub fn insert(&mut self, value: T) -> bool {
        if self.contains(&value) || self.len == N {
            return false;
        }
        self.entries[self.len] = Some(value);
        self.len += 1;
        true
    }

    pub fn contains(&self, value: &T) -> bool {
        self.entries[..self.len]
            .iter()
            .any(|entry| entry.as_ref() == Some(value))
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T: Copy + Eq, const N: usize> Default for Visited<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_decode() {
        assert_eq!(cmd(LOCK_PI), LOCK_PI);
        assert_eq!(cmd(LOCK_PI2 | PRIVATE_FLAG), LOCK_PI2);
        assert!(private(WAIT | PRIVATE_FLAG));
        assert!(!private(WAIT));
        assert!(realtime(WAIT_BITSET | CLOCK_REALTIME));
        assert_eq!(cmd(0xffff_ffff), 0x7f);
    }

    #[test]
    fn word_layout() {
        let word = handoff(0x1234, true, true);
        assert_eq!(tid(word), 0x1234);
        assert!(owner_died(word));
        assert!(has_waiters(word));
        assert_eq!(handoff(0x1234, false, false), 0x1234);
        assert_eq!(
            handoff(0xffff_ffff, false, false),
            TID_MASK,
            "tid must be masked"
        );
        assert_eq!(with_waiters(0x42), 0x8000_0042);
    }

    #[test]
    fn private_key_ignores_physical_page() {
        let a = Key::private(0x1000, 0x4000);
        let b = Key::private(0x1000, 0x4000);
        let c = Key::private(0x2000, 0x4000);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, Key::shared(0x1000, 0x4000, 0x9000, 0));
    }

    #[test]
    fn shared_key_ignores_root() {
        let a = Key::shared(0x1000, 0x4000, 0x9000, 0);
        let b = Key::shared(0x2000, 0x8000, 0x9000, 0);
        let c = Key::shared(0x1000, 0x4000, 0x9000, 4);
        assert_eq!(a, b, "same physical page+offset must match");
        assert_ne!(a, c);
        assert_ne!(a, Key::private(0x1000, 0x4000));
    }

    #[test]
    fn waiter_order_is_priority_then_fifo() {
        let low = WaiterOrder::new(8, 1);
        let high_early = WaiterOrder::new(24, 9);
        let high_late = WaiterOrder::new(24, 10);
        assert!(high_early.before(&low));
        assert!(high_late.before(&low));
        assert!(high_early.before(&high_late));
        assert!(!high_late.before(&high_early));
        assert!(!low.before(&low));
    }

    #[test]
    fn visited_stops_cycles_and_overflow() {
        let mut seen = Visited::<u32, 4>::new();
        assert!(seen.insert(1));
        assert!(seen.insert(2));
        assert!(!seen.insert(1));
        assert!(seen.insert(3));
        assert!(seen.insert(4));
        assert!(!seen.insert(5), "full set must reject");
        assert_eq!(seen.len(), 4);
        assert!(seen.contains(&3));
        assert!(!seen.contains(&5));
    }
}
