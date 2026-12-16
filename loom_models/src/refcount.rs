//! Exact `arch/riscv64/src/refcount.rs`, compiled with Loom atomics.

#[path = "../../arch/riscv64/src/refcount.rs"]
mod kernel_refcount;

use kernel_refcount::RefCount;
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
        let count = Arc::new(RefCount::new(2));
        let last = Arc::new(AtomicUsize::new(0));

        let workers: Vec<_> = (0..2)
            .map(|_| {
                let count = count.clone();
                let last = last.clone();
                thread::spawn(move || {
                    if count.release() {
                        last.fetch_add(1, Ordering::AcqRel);
                    }
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(count.get(), 0);
        assert_eq!(last.load(Ordering::Acquire), 1);
    });
}

#[test]
fn retain_and_release_balance() {
    model(|| {
        let count = Arc::new(RefCount::new(1));
        let retained = {
            let count = count.clone();
            thread::spawn(move || {
                count.retain();
            })
        };
        retained.join().unwrap();
        assert_eq!(count.get(), 2);
        assert!(!count.release());
        assert!(count.release());
        assert_eq!(count.get(), 0);
    });
}
