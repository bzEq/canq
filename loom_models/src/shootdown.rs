//! Model of the shootdown slot handshake in `src/paging.rs`.
//!
//! A slot is published under an odd/even seqlock; each targeted hart reads a
//! consistent snapshot, flushes, records its generation and decrements
//! `pending`.  The initiator returns only after `pending` reaches zero.
//! Loom checks that every target acknowledges exactly once, that duplicate
//! acknowledgements are ignored, and that `pending` never underflows.

use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::sync::Arc;
use loom::thread;

const HARTS: usize = 2;

struct Slot {
    busy: AtomicBool,
    seq: AtomicUsize,
    gen: AtomicUsize,
    mask: AtomicUsize,
    pending: AtomicUsize,
    acked: [AtomicUsize; HARTS],
}

impl Slot {
    fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            seq: AtomicUsize::new(0),
            gen: AtomicUsize::new(0),
            mask: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            acked: core::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    /// Publish a new request while holding the slot.  Mirrors the kernel's
    /// seqlock write and pending initialisation.
    fn publish(&self, gen: usize, mask: usize) {
        assert!(!self.busy.swap(true, Ordering::Acquire));
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq + 1, Ordering::Relaxed);
        self.mask.store(mask, Ordering::Relaxed);
        self.gen.store(gen, Ordering::Release);
        self.pending
            .store(mask.count_ones() as usize, Ordering::Relaxed);
        self.seq.store(seq + 2, Ordering::Release);
    }

    /// Try to acknowledge the current request for hart `me`.
    fn try_ack(&self, me: usize) -> bool {
        if !self.busy.load(Ordering::Acquire) {
            return false;
        }
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            return false;
        }
        let gen = self.gen.load(Ordering::Acquire);
        if gen == 0 || self.acked[me].load(Ordering::Relaxed) == gen {
            return false;
        }
        let mask = self.mask.load(Ordering::Relaxed);
        if (mask >> me) & 1 == 0 {
            return false;
        }
        if self.seq.load(Ordering::Acquire) != s1 {
            return false;
        }
        self.acked[me].store(gen, Ordering::Relaxed);
        let old = self.pending.fetch_sub(1, Ordering::Release);
        assert!(old > 0, "pending underflow");
        true
    }

    fn complete(&self) {
        assert_eq!(self.pending.load(Ordering::Acquire), 0);
        assert!(self.busy.swap(false, Ordering::Release));
    }
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.max_branches = 2000;
    builder.check(f);
}

#[test]
fn every_target_acknowledges_exactly_once() {
    model(|| {
        let slot = Arc::new(Slot::new());
        slot.publish(1, (1 << HARTS) - 1);

        let workers: Vec<_> = (0..HARTS)
            .map(|me| {
                let slot = slot.clone();
                thread::spawn(move || {
                    let mut flushes = 0;
                    // Retry like the real IPI handler does when it observes
                    // the seqlock busy; duplicates must be idempotent.
                    let mut i = 0;
                    while i < 4 {
                        if slot.try_ack(me) {
                            flushes += 1;
                        }
                        i += 1;
                    }
                    assert_eq!(flushes, 1, "hart {me} flushed {flushes} times");
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(slot.pending.load(Ordering::Acquire), 0);
        let mut me = 0;
        while me < HARTS {
            assert_eq!(slot.acked[me].load(Ordering::Acquire), 1);
            me += 1;
        }
        slot.complete();
    });
}

#[test]
fn acknowledge_before_publish_is_ignored() {
    model(|| {
        let slot = Arc::new(Slot::new());
        let (attempted_tx, attempted_rx) = loom::sync::mpsc::channel();
        let target = {
            let slot = slot.clone();
            thread::spawn(move || {
                let acked = slot.try_ack(0);
                attempted_tx.send(acked).unwrap();
            })
        };
        assert!(
            !attempted_rx.recv().unwrap(),
            "ack before publish succeeded"
        );
        slot.publish(1, 1);
        target.join().unwrap();
        assert_eq!(slot.acked[0].load(Ordering::Acquire), 0);
        assert_eq!(slot.pending.load(Ordering::Acquire), 1);
        assert!(slot.try_ack(0));
        assert_eq!(slot.pending.load(Ordering::Acquire), 0);
        slot.complete();
    });
}

#[test]
fn stale_generation_ack_is_ignored() {
    model(|| {
        let slot = Arc::new(Slot::new());
        slot.gen.store(1, Ordering::Release);
        slot.acked[0].store(1, Ordering::Relaxed);
        slot.publish(2, 1);
        // The stale generation-1 record must not satisfy generation 2.
        assert!(slot.try_ack(0));
        assert_eq!(slot.pending.load(Ordering::Acquire), 0);
        slot.complete();
    });
}
