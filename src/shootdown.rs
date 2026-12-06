//! Shootdown request publication and acknowledgement.
//!
//! The same source is compiled into the kernel and into the Loom model.  A
//! slot is published under an odd/even seqlock; each targeted hart reads a
//! consistent snapshot, flushes, records its generation and decrements
//! `pending`.  The initiator returns only after `pending` reaches zero.

#[cfg(not(loom))]
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// A single shootdown request flushes at most this many pages.
pub const MAX_SHOOTDOWN_PAGES: usize = 64;

#[derive(Clone, Copy)]
pub struct Request {
    pub gen: u64,
    pub start: usize,
    pub pages: usize,
    pub asid: usize,
}

pub struct ShootdownSlot<const HARTS: usize> {
    busy: AtomicBool,
    seq: AtomicU64,
    gen: AtomicU64,
    start: AtomicUsize,
    pages: AtomicUsize,
    asid: AtomicUsize,
    mask: AtomicUsize,
    pending: AtomicUsize,
    acked: [AtomicU64; HARTS],
}

impl<const HARTS: usize> ShootdownSlot<HARTS> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            gen: AtomicU64::new(0),
            start: AtomicUsize::new(0),
            pages: AtomicUsize::new(0),
            asid: AtomicUsize::new(0),
            mask: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            acked: [const { AtomicU64::new(0) }; HARTS],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            gen: AtomicU64::new(0),
            start: AtomicUsize::new(0),
            pages: AtomicUsize::new(0),
            asid: AtomicUsize::new(0),
            mask: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            acked: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// Reserve the slot for one initiator.
    pub fn try_claim(&self) -> bool {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Publish a request while the slot is claimed and IRQs are disabled.
    /// Returns the new generation.
    pub fn publish(&self, mask: usize, start: usize, pages: usize, asid: usize) -> u64 {
        assert!(self.busy.load(Ordering::Acquire), "publish on idle slot");
        assert!(pages > 0 && pages <= MAX_SHOOTDOWN_PAGES);
        assert!(mask != 0);
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        self.start.store(start, Ordering::Relaxed);
        self.pages.store(pages, Ordering::Relaxed);
        self.asid.store(asid, Ordering::Relaxed);
        self.mask.store(mask, Ordering::Relaxed);
        self.pending
            .store(mask.count_ones() as usize, Ordering::Relaxed);
        let gen = self.gen.load(Ordering::Relaxed).wrapping_add(1);
        self.gen.store(gen, Ordering::Release);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
        gen
    }

    /// Read a consistent request snapshot for `me`, or `None` when the slot
    /// is idle, already acknowledged, or this hart is not a target.
    pub fn try_ack(&self, me: usize) -> Option<Request> {
        if me >= HARTS {
            return None;
        }
        loop {
            if !self.busy.load(Ordering::Acquire) {
                return None;
            }
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let gen = self.gen.load(Ordering::Acquire);
            if gen == 0 || self.acked[me].load(Ordering::Relaxed) == gen {
                return None;
            }
            let mask = self.mask.load(Ordering::Relaxed);
            if (mask >> me) & 1 == 0 {
                return None;
            }
            let request = Request {
                gen,
                start: self.start.load(Ordering::Relaxed),
                pages: self.pages.load(Ordering::Relaxed),
                asid: self.asid.load(Ordering::Relaxed),
            };
            if self.seq.load(Ordering::Acquire) != s1 {
                continue;
            }
            return Some(request);
        }
    }

    /// Record `me`'s acknowledgement.  Callers must have flushed the range
    /// returned by `try_ack` first.
    pub fn ack(&self, me: usize, gen: u64) {
        assert!(me < HARTS);
        self.acked[me].store(gen, Ordering::Relaxed);
        let old = self.pending.fetch_sub(1, Ordering::Release);
        assert!(old > 0, "shootdown pending underflow");
    }

    /// Retire the request after every target acknowledged it.
    pub fn complete(&self) {
        assert_eq!(self.pending.load(Ordering::Acquire), 0);
        assert!(self.busy.swap(false, Ordering::Release));
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    pub fn sequence(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }

    pub fn acked(&self, me: usize) -> u64 {
        self.acked[me].load(Ordering::Acquire)
    }
}
