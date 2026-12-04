//! Model of `src/refcount.rs`: the last release is unique.

use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::Arc;
use loom::thread;

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.max_branches = 1000;
    builder.check(f);
}

#[test]
fn last_release_is_unique() {
    model(|| {
        let count = Arc::new(AtomicUsize::new(2));
        let last = Arc::new(AtomicUsize::new(0));

        let workers: Vec<_> = (0..2)
            .map(|_| {
                let count = count.clone();
                let last = last.clone();
                thread::spawn(move || {
                    let old = count.fetch_sub(1, Ordering::AcqRel);
                    assert!(old > 0, "refcount underflow");
                    if old == 1 {
                        last.fetch_add(1, Ordering::AcqRel);
                    }
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(count.load(Ordering::Acquire), 0);
        assert_eq!(last.load(Ordering::Acquire), 1);
    });
}

#[test]
fn retain_and_release_balance() {
    model(|| {
        let count = Arc::new(AtomicUsize::new(1));
        let retained = {
            let count = count.clone();
            thread::spawn(move || {
                count.fetch_add(1, Ordering::AcqRel);
            })
        };
        retained.join().unwrap();
        assert_eq!(count.load(Ordering::Acquire), 2);
        assert!(count.fetch_sub(1, Ordering::AcqRel) != 1);
        assert!(count.fetch_sub(1, Ordering::AcqRel) == 1);
        assert_eq!(count.load(Ordering::Acquire), 0);
    });
}
