//! Lock-free deferred work queues.
//!
//! This is a simplified, DeliQueue-inspired design for canq's interrupt
//! bottom halves:
//!
//! * Producers reserve a static [`WorkItem`] with a CAS and push it onto a
//!   per-priority Treiber stack. No locks and no allocation.
//! * One consumer task per priority pops its stack and runs the callback.
//! * Cancellation is lazy: [`cancel`] marks a queued item and the consumer
//!   skips it. Items are never unlinked by producers, so there are no
//!   backlinks, tombstones or freelist races.
//!
//! The static pool removes reclamation: items are never freed, and a slot is
//! only reused after its state returns to `FREE`. Each queue has exactly one
//! consumer, so pops never race with each other; producers only link their
//! own item to the current head.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;

use crate::exec::AsyncTask;
use crate::sched::{PRIO_HIGH, PRIO_LOW, PRIO_MED};

/// Maximum number of queued or running work items.
pub const MAX_ITEMS: usize = 32;

pub type WorkFn = fn(usize);

const FREE: u8 = 0;
const RESERVED: u8 = 1;
const QUEUED: u8 = 2;
const RUNNING: u8 = 3;
const CANCELLED: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    High = 0,
    Med = 1,
    Low = 2,
}

impl Priority {
    const fn index(self) -> usize {
        self as usize
    }
}

struct WorkItem {
    state: AtomicU8,
    generation: AtomicU32,
    priority: AtomicU8,
    func: AtomicUsize,
    arg: AtomicUsize,
    next: AtomicPtr<WorkItem>,
}

impl WorkItem {
    const fn new() -> Self {
        Self {
            state: AtomicU8::new(FREE),
            generation: AtomicU32::new(0),
            priority: AtomicU8::new(0),
            func: AtomicUsize::new(0),
            arg: AtomicUsize::new(0),
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

struct Queue {
    head: AtomicPtr<WorkItem>,
    signal: Signal<CriticalSectionRawMutex, ()>,
    posted: AtomicU32,
    completed: AtomicU32,
    cancelled: AtomicU32,
    rejected: AtomicU32,
}

impl Queue {
    const fn new() -> Self {
        Self {
            head: AtomicPtr::new(ptr::null_mut()),
            signal: Signal::new(),
            posted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            cancelled: AtomicU32::new(0),
            rejected: AtomicU32::new(0),
        }
    }
}

static ITEMS: [WorkItem; MAX_ITEMS] = [const { WorkItem::new() }; MAX_ITEMS];
static QUEUES: [Queue; 3] = [const { Queue::new() }; 3];

static HIGH_TASK: AsyncTask<256> = AsyncTask::new();
static MED_TASK: AsyncTask<256> = AsyncTask::new();
static LOW_TASK: AsyncTask<256> = AsyncTask::new();
static STARTED: AtomicBool = AtomicBool::new(false);

/// Handle returned by [`post`]; cancelling it is best-effort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkId {
    index: u16,
    generation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostError {
    Full,
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub posted: u32,
    pub completed: u32,
    pub cancelled: u32,
    pub rejected: u32,
}

pub fn stats(priority: Priority) -> Stats {
    let queue = &QUEUES[priority.index()];
    Stats {
        posted: queue.posted.load(Ordering::Relaxed),
        completed: queue.completed.load(Ordering::Relaxed),
        cancelled: queue.cancelled.load(Ordering::Relaxed),
        rejected: queue.rejected.load(Ordering::Relaxed),
    }
}

/// Queue `func(arg)` on the selected priority band.
///
/// Safe to call from task or interrupt context. Returns `Err(Full)` when all
/// static slots are reserved; callers should treat that as a dropped event.
/// The callback runs on the consumer task for `priority` and must not block.
pub fn post(priority: Priority, func: WorkFn, arg: usize) -> Result<WorkId, PostError> {
    let prio = priority.index();

    for (index, item) in ITEMS.iter().enumerate() {
        if item
            .state
            .compare_exchange(FREE, RESERVED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }

        let generation = item
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        item.priority.store(prio as u8, Ordering::Relaxed);
        item.func.store(func as usize, Ordering::Relaxed);
        item.arg.store(arg, Ordering::Relaxed);
        item.next.store(ptr::null_mut(), Ordering::Relaxed);
        // Publish func/arg before the item becomes visible on the stack.
        item.state.store(QUEUED, Ordering::Release);

        push(prio, item);
        QUEUES[prio].posted.fetch_add(1, Ordering::Relaxed);
        QUEUES[prio].signal.signal(());

        return Ok(WorkId {
            index: index as u16,
            generation,
        });
    }

    QUEUES[prio].rejected.fetch_add(1, Ordering::Relaxed);
    Err(PostError::Full)
}

/// Best-effort cancellation of a queued item.
///
/// If the consumer already claimed the item this returns false and the work
/// still runs. A cancelled item stays on the Treiber stack until the consumer
/// pops and skips it; producers never unlink queued items.
pub fn cancel(id: WorkId) -> bool {
    let Some(item) = ITEMS.get(id.index as usize) else {
        return false;
    };
    if item.generation.load(Ordering::Acquire) != id.generation {
        return false;
    }
    if item
        .state
        .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let prio = item.priority.load(Ordering::Relaxed) as usize;
        QUEUES[prio].cancelled.fetch_add(1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

fn push(prio: usize, item: &'static WorkItem) {
    let head = &QUEUES[prio].head;
    let mut current = head.load(Ordering::Relaxed);
    loop {
        item.next.store(current, Ordering::Relaxed);
        match head.compare_exchange_weak(
            current,
            item as *const WorkItem as *mut WorkItem,
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

fn pop(prio: usize) -> Option<&'static WorkItem> {
    let head = &QUEUES[prio].head;
    loop {
        let current = head.load(Ordering::Acquire);
        if current.is_null() {
            return None;
        }
        let next = unsafe { (*current).next.load(Ordering::Acquire) };
        match head.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                unsafe { (*current).next.store(ptr::null_mut(), Ordering::Relaxed) };
                return Some(unsafe { &*current });
            }
            Err(_) => {}
        }
    }
}

async fn consumer(prio: usize) {
    loop {
        while let Some(item) = pop(prio) {
            if item
                .state
                .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let func = item.func.load(Ordering::Relaxed);
                let arg = item.arg.load(Ordering::Relaxed);
                if func != 0 {
                    // SAFETY: `post` stores a `fn(usize)` as usize; the
                    // state machine guarantees it is still valid here.
                    let func: WorkFn = unsafe { core::mem::transmute(func) };
                    func(arg);
                }
                QUEUES[prio].completed.fetch_add(1, Ordering::Relaxed);
            }
            item.state.store(FREE, Ordering::Release);
        }
        QUEUES[prio].signal.wait().await;
    }
}

/// Spawn one bottom-half consumer per priority band. Call once after
/// `exec::init()`.
pub fn init() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    HIGH_TASK
        .spawn(consumer(Priority::High.index()), PRIO_HIGH)
        .expect("workqueue: spawn high consumer");
    MED_TASK
        .spawn(consumer(Priority::Med.index()), PRIO_MED)
        .expect("workqueue: spawn med consumer");
    LOW_TASK
        .spawn(consumer(Priority::Low.index()), PRIO_LOW)
        .expect("workqueue: spawn low consumer");
}

// ---- boot self-test -----------------------------------------------------

static TEST_DONE: AtomicU32 = AtomicU32::new(0);
static TEST_SUM: AtomicU32 = AtomicU32::new(0);
static CANCEL_RAN: AtomicU32 = AtomicU32::new(0);

fn test_work(arg: usize) {
    TEST_SUM.fetch_add(arg as u32, Ordering::Relaxed);
    TEST_DONE.fetch_add(1, Ordering::Release);
}

fn cancel_work(_arg: usize) {
    CANCEL_RAN.fetch_add(1, Ordering::Relaxed);
}

/// Exercise all three queues and report as part of the kernel self-test.
pub fn tests() -> bool {
    TEST_DONE.store(0, Ordering::Release);
    TEST_SUM.store(0, Ordering::Release);
    CANCEL_RAN.store(0, Ordering::Release);

    let mut posted = 0;
    if post(Priority::High, test_work, 1).is_ok() {
        posted += 1;
    }
    if post(Priority::Med, test_work, 2).is_ok() {
        posted += 1;
    }
    if post(Priority::Low, test_work, 4).is_ok() {
        posted += 1;
    }

    for _ in 0..200 {
        if TEST_DONE.load(Ordering::Acquire) == posted {
            break;
        }
        crate::timers::task_sleep(1);
    }

    // Post and cancel with IRQs off so the LOW consumer cannot claim the
    // item before the cancellation CAS.
    let flags = crate::cpu::irq_save();
    let cancelled = post(Priority::Low, cancel_work, 0)
        .map(cancel)
        .unwrap_or(false);
    crate::cpu::irq_restore(flags);

    for _ in 0..3 {
        crate::timers::task_sleep(1);
    }

    let done = TEST_DONE.load(Ordering::Acquire);
    let sum = TEST_SUM.load(Ordering::Acquire);
    let cancel_ran = CANCEL_RAN.load(Ordering::Acquire);
    let ok = posted == 3 && done == 3 && sum == 7 && cancelled && cancel_ran == 0;
    crate::println!(
        "[work] posted={posted} done={done} sum={sum} cancelled={cancelled} cancel_ran={cancel_ran} {}",
        if ok { "ok" } else { "FAIL" }
    );
    ok
}
