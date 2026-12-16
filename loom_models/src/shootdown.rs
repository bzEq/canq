//! Exact `common/src/shootdown.rs` compiled with Loom atomics.
//!
//! The kernel and this model use the same slot implementation.  The tests
//! add the thread orchestration that the real IPI path supplies.

#[path = "../../common/src/shootdown.rs"]
mod kernel_shootdown;

use kernel_shootdown::ShootdownSlot;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::Arc;
use loom::thread;

const HARTS: usize = 2;

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.max_branches = 2000;
    builder.check(f);
}

fn publish(slot: &ShootdownSlot<HARTS>, mask: usize) -> u64 {
    assert!(slot.try_claim());
    slot.publish(mask, 0x1000, 2, 1)
}

#[test]
fn every_target_acknowledges_exactly_once() {
    model(|| {
        let slot = Arc::new(ShootdownSlot::<HARTS>::new());
        let gen = publish(&slot, (1 << HARTS) - 1);

        let workers: Vec<_> = (0..HARTS)
            .map(|me| {
                let slot = slot.clone();
                thread::spawn(move || {
                    let mut flushes = 0;
                    // Retry like the real IPI handler; duplicate delivery
                    // must be idempotent.
                    let mut i = 0;
                    while i < 8 {
                        if let Some(request) = slot.try_ack(me) {
                            assert_eq!(request.gen, gen);
                            assert_eq!(request.start, 0x1000);
                            assert_eq!(request.pages, 2);
                            assert_eq!(request.asid, 1);
                            slot.ack(me, request.gen);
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
        assert_eq!(slot.pending(), 0);
        let mut me = 0;
        while me < HARTS {
            assert_eq!(slot.acked(me), gen);
            me += 1;
        }
        slot.complete();
        assert!(!slot.is_busy());
    });
}

#[test]
fn acknowledge_before_publish_is_ignored() {
    model(|| {
        let slot = ShootdownSlot::<HARTS>::new();
        assert!(slot.try_ack(0).is_none());
        let gen = publish(&slot, 1);
        let request = slot.try_ack(0).expect("target did not see publish");
        assert_eq!(request.gen, gen);
        slot.ack(0, request.gen);
        slot.complete();
    });
}

#[test]
fn stale_generation_ack_is_ignored() {
    model(|| {
        let slot = ShootdownSlot::<HARTS>::new();
        let gen1 = publish(&slot, 1);
        let request = slot.try_ack(0).expect("first request missing");
        assert_eq!(request.gen, gen1);
        slot.ack(0, request.gen);
        slot.complete();

        let gen2 = publish(&slot, 1);
        assert!(gen2 > gen1);
        let request = slot.try_ack(0).expect("stale ack satisfied new request");
        assert_eq!(request.gen, gen2);
        slot.ack(0, request.gen);
        slot.complete();
    });
}

#[test]
fn target_sees_a_complete_publication() {
    model(|| {
        let slot = Arc::new(ShootdownSlot::<HARTS>::new());
        assert!(slot.try_claim());
        let (published_tx, published_rx) = loom::sync::mpsc::channel();

        let target = {
            let slot = slot.clone();
            thread::spawn(move || {
                published_rx.recv().unwrap();
                let request = slot.try_ack(0).expect("target missed publication");
                slot.ack(0, request.gen);
                request.gen
            })
        };
        let gen = slot.publish(1, 0x2000, 1, 2);
        published_tx.send(()).unwrap();
        assert_eq!(target.join().unwrap(), gen);
        assert_eq!(slot.pending(), 0);
        slot.complete();
    });
}

#[test]
fn duplicate_ack_is_not_counted_twice() {
    model(|| {
        let slot = ShootdownSlot::<HARTS>::new();
        let gen = publish(&slot, 3);
        let request = slot.try_ack(0).expect("target did not see request");
        slot.ack(0, request.gen);
        assert!(slot.try_ack(0).is_none(), "duplicate ack was accepted");
        let request = slot.try_ack(1).expect("second target missing");
        assert_eq!(request.gen, gen);
        slot.ack(1, request.gen);
        assert_eq!(slot.pending(), 0);
        slot.complete();
    });
}
