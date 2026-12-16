//! Model of the timer insert/expire handshake in `arch/riscv64/src/timer.rs`.
//!
//! A sleeper marks itself BLOCKED and inserts its timer while holding the
//! queue lock.  A timer tick pops due entries under the same lock and wakes
//! the task only after the lock is released.  Loom checks the two dangerous
//! interleavings: an expiry that runs before the insertion (must be retried
//! on the next tick) and duplicate expiry (only one wake).  The callback-id
//! section models cancel/expire exclusivity and generation reuse.

use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

const RUNNING: usize = 0;
const BLOCKED: usize = 1;
const RUNNABLE: usize = 2;

type Queue = Arc<Mutex<Vec<u64>>>;

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.max_branches = 1500;
    builder.check(f);
}

/// Mark the current task blocked and arm a timer, under the queue lock.
fn sleep_until(queue: &Queue, state: &AtomicUsize, deadline: u64) {
    let mut timers = queue.lock().unwrap();
    state.store(BLOCKED, Ordering::Release);
    timers.push(deadline);
}

/// Pop every due timer under the lock, then wake the sleeper outside it.
fn expire(queue: &Queue, state: &AtomicUsize, now: u64, wakes: &AtomicUsize) {
    let popped = {
        let mut timers = queue.lock().unwrap();
        match timers.iter().position(|&deadline| deadline <= now) {
            Some(pos) => {
                timers.remove(pos);
                true
            }
            None => false,
        }
    };
    if popped {
        // The timer was inserted while BLOCKED was already visible, so this
        // transition must succeed; a failed CAS would be a lost/duplicate
        // wakeup.
        state
            .compare_exchange(BLOCKED, RUNNABLE, Ordering::AcqRel, Ordering::Acquire)
            .expect("timer woke a task that was not blocked");
        wakes.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn expiry_before_insert_is_retried_by_next_tick() {
    model(|| {
        let queue = Queue::new(Mutex::new(Vec::new()));
        let state = Arc::new(AtomicUsize::new(RUNNING));
        let wakes = Arc::new(AtomicUsize::new(0));

        let sleeper = {
            let queue = queue.clone();
            let state = state.clone();
            thread::spawn(move || sleep_until(&queue, &state, 10))
        };
        let tick = {
            let queue = queue.clone();
            let state = state.clone();
            let wakes = wakes.clone();
            thread::spawn(move || expire(&queue, &state, 10, &wakes))
        };

        sleeper.join().unwrap();
        tick.join().unwrap();

        // A periodic timer would fire again; model the next tick explicitly.
        if !queue.lock().unwrap().is_empty() {
            expire(&queue, &state, 10, &wakes);
        }

        assert!(queue.lock().unwrap().is_empty());
        assert_eq!(state.load(Ordering::Acquire), RUNNABLE);
        assert_eq!(wakes.load(Ordering::Acquire), 1);
    });
}

#[test]
fn duplicate_expiry_wakes_once() {
    model(|| {
        let queue = Queue::new(Mutex::new(Vec::new()));
        let state = Arc::new(AtomicUsize::new(BLOCKED));
        let wakes = Arc::new(AtomicUsize::new(0));
        queue.lock().unwrap().push(10);

        let ticks: Vec<_> = (0..2)
            .map(|_| {
                let queue = queue.clone();
                let state = state.clone();
                let wakes = wakes.clone();
                thread::spawn(move || expire(&queue, &state, 10, &wakes))
            })
            .collect();

        for tick in ticks {
            tick.join().unwrap();
        }
        assert_eq!(wakes.load(Ordering::Acquire), 1);
        assert_eq!(state.load(Ordering::Acquire), RUNNABLE);
        assert!(queue.lock().unwrap().is_empty());
    });
}

#[test]
fn early_expiry_leaves_the_timer_armed() {
    model(|| {
        let queue = Queue::new(Mutex::new(Vec::new()));
        let state = AtomicUsize::new(RUNNING);
        let wakes = AtomicUsize::new(0);

        sleep_until(&queue, &state, 20);
        expire(&queue, &state, 10, &wakes);
        assert_eq!(wakes.load(Ordering::Acquire), 0);
        assert_eq!(state.load(Ordering::Acquire), BLOCKED);
        assert_eq!(queue.lock().unwrap().len(), 1);

        expire(&queue, &state, 20, &wakes);
        assert_eq!(wakes.load(Ordering::Acquire), 1);
        assert_eq!(state.load(Ordering::Acquire), RUNNABLE);
    });
}

/// State for the callback-timer id model.  The real timer queue and slot
/// fields share one lock, so one mutex is enough to model start/cancel/expire.
#[derive(Default)]
struct IdState {
    slot: Option<(u32, u64)>,
    generation: u32,
}

fn id_start(state: &Mutex<IdState>, deadline: u64) -> u32 {
    let mut state = state.lock().unwrap();
    state.generation = state.generation.wrapping_add(1);
    if state.generation == 0 {
        state.generation = 1;
    }
    state.slot = Some((state.generation, deadline));
    state.generation
}

fn id_cancel(state: &Mutex<IdState>, generation: u32) -> bool {
    let mut state = state.lock().unwrap();
    if state.slot.map(|(g, _)| g) == Some(generation) {
        state.slot = None;
        true
    } else {
        false
    }
}

fn id_expire(state: &Mutex<IdState>, now: u64) -> bool {
    let mut state = state.lock().unwrap();
    if state.slot.is_some_and(|(_, deadline)| deadline <= now) {
        state.slot = None;
        true
    } else {
        false
    }
}

#[test]
fn cancel_and_expire_are_exclusive() {
    model(|| {
        let state = Arc::new(Mutex::new(IdState::default()));
        let generation = id_start(&state, 10);

        let cancel_state = state.clone();
        let cancel = thread::spawn(move || id_cancel(&cancel_state, generation));
        let expire_state = state.clone();
        let expire = thread::spawn(move || id_expire(&expire_state, 10));

        let cancelled = cancel.join().unwrap();
        let expired = expire.join().unwrap();
        assert!(cancelled ^ expired, "cancel and expiry both won");
        assert!(state.lock().unwrap().slot.is_none());
    });
}

#[test]
fn stale_generation_cannot_cancel_reused_slot() {
    model(|| {
        let state = Mutex::new(IdState::default());
        let first = id_start(&state, 10);
        assert!(id_cancel(&state, first));
        let second = id_start(&state, 20);
        assert_ne!(first, second);
        assert!(!id_cancel(&state, first));
        assert!(id_cancel(&state, second));
    });
}

#[test]
fn early_expiry_keeps_the_slot_live() {
    model(|| {
        let state = Mutex::new(IdState::default());
        let generation = id_start(&state, 20);
        assert!(!id_expire(&state, 10));
        assert!(state.lock().unwrap().slot.is_some());
        assert!(id_cancel(&state, generation));
        assert!(state.lock().unwrap().slot.is_none());
    });
}
