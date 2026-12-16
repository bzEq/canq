//! Model of the turnstile mutex handoff in `arch/riscv64/src/sync.rs`.
//!
//! The model keeps the owner, the priority-ordered waiter list and the
//! owner's effective priority under one mutex.  A release selects the
//! highest-priority waiter (FIFO within a priority), transfers ownership
//! directly, and notifies all waiters; only the selected task observes
//! `owner == self`.  A ceiling raises the owner even with no waiters.  Loom
//! checks mutual exclusion, direct handoff, priority restoration and ceiling
//! elevation.

use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

const THREADS: usize = 3;
const BASE: [u8; THREADS] = [8, 16, 24];

struct State {
    owner: Option<usize>,
    owner_eprio: u8,
    waiters: Vec<(usize, u8)>,
    ceiling: u8,
}

impl State {
    fn new() -> Self {
        Self::with_ceiling(0)
    }

    fn with_ceiling(ceiling: u8) -> Self {
        Self {
            owner: None,
            owner_eprio: 0,
            waiters: Vec::new(),
            ceiling,
        }
    }

    fn max_waiter(&self) -> u8 {
        self.waiters
            .iter()
            .map(|&(_, prio)| prio)
            .max()
            .unwrap_or(0)
    }

    fn refresh_owner_eprio(&mut self) {
        self.owner_eprio = match self.owner {
            Some(owner) => BASE[owner].max(self.max_waiter()).max(self.ceiling),
            None => 0,
        };
    }
}

/// Pop the highest-priority waiter, FIFO among equals.
fn take_highest(waiters: &mut Vec<(usize, u8)>) -> Option<(usize, u8)> {
    let mut best = None;
    for (i, &(_, prio)) in waiters.iter().enumerate() {
        if best.map_or(true, |(_, best_prio)| prio > best_prio) {
            best = Some((i, prio));
        }
    }
    best.map(|(i, _)| waiters.remove(i))
}

/// Block until ownership is handed to `id`, then drop the state lock and
/// enter the logical critical section.
fn acquire(state: &Arc<Mutex<State>>, cv: &Arc<Condvar>, id: usize) {
    let mut s = state.lock().unwrap();
    loop {
        match s.owner {
            Some(owner) if owner == id => {
                assert!(
                    !s.waiters.iter().any(|&(waiter, _)| waiter == id),
                    "handed ownership while still queued"
                );
                drop(s);
                return;
            }
            None => {
                s.owner = Some(id);
                s.refresh_owner_eprio();
                assert_eq!(s.owner_eprio, BASE[id].max(s.ceiling));
                drop(s);
                return;
            }
            _ => {}
        }

        if !s.waiters.iter().any(|&(waiter, _)| waiter == id) {
            s.waiters.push((id, BASE[id]));
            s.refresh_owner_eprio();
            assert_eq!(
                s.owner_eprio,
                BASE[s.owner.unwrap()].max(s.max_waiter()).max(s.ceiling)
            );
        }
        s = cv.wait(s).unwrap();
    }
}

/// Direct handoff to the highest-priority waiter, or release the mutex.
fn release(state: &Arc<Mutex<State>>, cv: &Arc<Condvar>, id: usize) {
    let mut s = state.lock().unwrap();
    assert_eq!(s.owner, Some(id), "release by a non-owner");
    s.owner = None;
    if let Some((next, _)) = take_highest(&mut s.waiters) {
        s.owner = Some(next);
    }
    s.refresh_owner_eprio();
    cv.notify_all();
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.max_branches = 3000;
    builder.check(f);
}

#[test]
fn direct_handoff_preserves_mutual_exclusion() {
    model(|| {
        let state = Arc::new(Mutex::new(State::new()));
        let cv = Arc::new(Condvar::new());
        let in_cs = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let workers: Vec<_> = (0..THREADS)
            .map(|id| {
                let state = state.clone();
                let cv = cv.clone();
                let in_cs = in_cs.clone();
                let completed = completed.clone();
                thread::spawn(move || {
                    acquire(&state, &cv, id);
                    let previous = in_cs.fetch_add(1, Ordering::AcqRel);
                    assert_eq!(previous, 0, "two tasks entered the critical section");
                    in_cs.fetch_sub(1, Ordering::AcqRel);
                    completed.fetch_add(1, Ordering::AcqRel);
                    release(&state, &cv, id);
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::Acquire), THREADS);
        let s = state.lock().unwrap();
        assert_eq!(s.owner, None);
        assert!(s.waiters.is_empty());
        assert_eq!(s.owner_eprio, 0);
    });
}

#[test]
fn priority_selection_is_fifo_within_priority() {
    let mut waiters = vec![(0, 8), (1, 24), (2, 16), (3, 24)];
    assert_eq!(take_highest(&mut waiters), Some((1, 24)));
    assert_eq!(take_highest(&mut waiters), Some((3, 24)));
    assert_eq!(take_highest(&mut waiters), Some((2, 16)));
    assert_eq!(take_highest(&mut waiters), Some((0, 8)));
    assert_eq!(take_highest(&mut waiters), None);
}


#[test]
fn priority_ceiling_raises_the_holder() {
    model(|| {
        let state = Arc::new(Mutex::new(State::with_ceiling(24)));
        let cv = Arc::new(Condvar::new());

        let low = {
            let state = state.clone();
            let cv = cv.clone();
            thread::spawn(move || {
                acquire(&state, &cv, 0);
                assert_eq!(state.lock().unwrap().owner_eprio, 24);
                release(&state, &cv, 0);
            })
        };
        let high = {
            let state = state.clone();
            let cv = cv.clone();
            thread::spawn(move || {
                acquire(&state, &cv, 1);
                assert_eq!(state.lock().unwrap().owner_eprio, 24);
                release(&state, &cv, 1);
            })
        };

        low.join().unwrap();
        high.join().unwrap();
        let s = state.lock().unwrap();
        assert_eq!(s.owner, None);
        assert_eq!(s.owner_eprio, 0);
    });
}
