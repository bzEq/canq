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
//! * The item state and its generation share one tagged word. A stale
//!   [`WorkId`] therefore cannot cancel a slot that was freed and reused
//!   between a separate generation check and state update.
//!
//! The static pool removes reclamation: items are never freed, and a slot is
//! only reused after its state returns to `FREE`. Each queue has exactly one
//! consumer, so pops never race with each other; producers only link their
//! own item to the current head.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::signal::Signal;

use crate::exec::AsyncTask;
use crate::sched::{PRIO_HIGH, PRIO_LOW, PRIO_MED};
use crate::sync::IrqSpinLock;

/// Maximum number of queued or running work items.
pub const MAX_ITEMS: usize = 32;

pub type WorkFn = fn(usize);

const STATE_BITS: usize = 3;
const STATE_MASK: usize = (1 << STATE_BITS) - 1;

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
    /// Tagged state: `(generation << STATE_BITS) | state`.
    ///
    /// Keeping the generation in the same word as the state makes
    /// cancellation one CAS: a stale `WorkId` cannot cancel a slot that was
    /// freed and reused between its generation check and state update.
    state: AtomicUsize,
    priority: AtomicU8,
    func: AtomicUsize,
    arg: AtomicUsize,
    next: AtomicPtr<WorkItem>,
}

impl WorkItem {
    const fn new() -> Self {
        Self {
            state: AtomicUsize::new(FREE as usize),
            priority: AtomicU8::new(0),
            func: AtomicUsize::new(0),
            arg: AtomicUsize::new(0),
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

/// Cross-hart lock for the queue signals.
///
/// `CriticalSectionRawMutex` only disables interrupts on the current hart in
/// canq, so it is not enough once a producer runs on the other core. The
/// signal state is tiny and held for a few instructions, so one global
/// IRQ-safe spinlock is sufficient.
struct WorkRawMutex;

static WORK_SIGNAL_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

unsafe impl RawMutex for WorkRawMutex {
    const INIT: Self = Self;

    fn lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = WORK_SIGNAL_LOCK.lock();
        f()
    }
}

struct Queue {
    head: AtomicPtr<WorkItem>,
    signal: Signal<WorkRawMutex, ()>,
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
    generation: usize,
    priority: u8,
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
        let tag = item.state.load(Ordering::Acquire);
        if tag & STATE_MASK != FREE as usize {
            continue;
        }

        let generation = (tag >> STATE_BITS).wrapping_add(1);
        let reserved = (generation << STATE_BITS) | RESERVED as usize;
        if item
            .state
            .compare_exchange(tag, reserved, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }

        item.priority.store(prio as u8, Ordering::Relaxed);
        item.func.store(func as usize, Ordering::Relaxed);
        item.arg.store(arg, Ordering::Relaxed);
        item.next.store(ptr::null_mut(), Ordering::Relaxed);
        // Publish func/arg before the item becomes visible on the stack.
        item.state.store(
            (generation << STATE_BITS) | QUEUED as usize,
            Ordering::Release,
        );

        push(prio, item);
        QUEUES[prio].posted.fetch_add(1, Ordering::Relaxed);
        QUEUES[prio].signal.signal(());

        return Ok(WorkId {
            index: index as u16,
            generation,
            priority: prio as u8,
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
    let tag = item.state.load(Ordering::Acquire);
    if (tag >> STATE_BITS) != id.generation || tag & STATE_MASK != QUEUED as usize {
        return false;
    }
    let cancelled = (id.generation << STATE_BITS) | CANCELLED as usize;
    if item
        .state
        .compare_exchange(tag, cancelled, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        QUEUES[id.priority as usize]
            .cancelled
            .fetch_add(1, Ordering::Relaxed);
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
            let tag = item.state.load(Ordering::Acquire);
            let generation = tag & !STATE_MASK;
            if tag & STATE_MASK == QUEUED as usize
                && item
                    .state
                    .compare_exchange(
                        tag,
                        generation | RUNNING as usize,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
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
            item.state
                .store(generation | FREE as usize, Ordering::Release);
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

// ---- seeded stress campaign ---------------------------------------------

use portable_atomic::AtomicU64;

const STRESS_PRODUCERS: usize = 4;
const STRESS_PENDING: usize = 8;
const STRESS_MAX_ITERS: usize = 200_000;

static STRESS_SEED: AtomicU64 = AtomicU64::new(0);
static STRESS_ITERS: AtomicUsize = AtomicUsize::new(0);
static STRESS_DONE: AtomicUsize = AtomicUsize::new(0);
static STRESS_POSTED: AtomicUsize = AtomicUsize::new(0);
static STRESS_RAN: AtomicUsize = AtomicUsize::new(0);
static STRESS_CANCELLED: AtomicUsize = AtomicUsize::new(0);
static STRESS_FULL: AtomicUsize = AtomicUsize::new(0);
static STRESS_ERRORS: AtomicUsize = AtomicUsize::new(0);
static STRESS_POSTED_PRIO: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static STRESS_RAN_PRIO: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static STRESS_CANCELLED_PRIO: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

struct StressRng(u64);

impl StressRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

fn stress_work(prio: usize) {
    if prio >= 3 {
        STRESS_ERRORS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Publish the per-priority count before the global sum so a reader that
    // observes the sum also observes the matching bucket.
    STRESS_RAN_PRIO[prio].fetch_add(1, Ordering::Relaxed);
    STRESS_RAN.fetch_add(1, Ordering::Release);
}

extern "C" fn stress_producer(arg: usize) {
    let id = arg as u64;
    let seed = STRESS_SEED.load(Ordering::Acquire);
    let mut rng = StressRng::new(seed ^ id.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let iters = STRESS_ITERS.load(Ordering::Acquire);
    let mut pending: [Option<(WorkId, usize)>; STRESS_PENDING] = [None; STRESS_PENDING];

    for _ in 0..iters {
        // Sometimes cancel an item this producer still holds. If the
        // consumer already claimed it, cancel() returns false and the
        // callback accounts for it instead.
        if rng.below(4) == 0 {
            let slot = rng.below(STRESS_PENDING);
            if let Some((work, prio)) = pending[slot].take() {
                if cancel(work) {
                    STRESS_CANCELLED_PRIO[prio].fetch_add(1, Ordering::Relaxed);
                    STRESS_CANCELLED.fetch_add(1, Ordering::Release);
                }
                continue;
            }
        }

        let prio = rng.below(3);
        let priority = match prio {
            0 => Priority::High,
            1 => Priority::Med,
            _ => Priority::Low,
        };
        match post(priority, stress_work, prio) {
            Ok(work) => {
                STRESS_POSTED_PRIO[prio].fetch_add(1, Ordering::Relaxed);
                STRESS_POSTED.fetch_add(1, Ordering::Release);
                let slot = rng.below(STRESS_PENDING);
                pending[slot] = Some((work, prio));
            }
            Err(PostError::Full) => {
                STRESS_FULL.fetch_add(1, Ordering::Relaxed);
                // Back off so the consumer can drain a slot. A yield is
                // enough: a 10 ms sleep per retry dominates large campaigns.
                crate::sched::yield_now();
            }
        }
    }

    STRESS_DONE.fetch_add(1, Ordering::Release);
    crate::sched::task_exit();
}

fn reset_stress_counters() {
    STRESS_DONE.store(0, Ordering::Relaxed);
    STRESS_POSTED.store(0, Ordering::Relaxed);
    STRESS_RAN.store(0, Ordering::Relaxed);
    STRESS_CANCELLED.store(0, Ordering::Relaxed);
    STRESS_FULL.store(0, Ordering::Relaxed);
    STRESS_ERRORS.store(0, Ordering::Relaxed);
    for counter in &STRESS_POSTED_PRIO {
        counter.store(0, Ordering::Relaxed);
    }
    for counter in &STRESS_RAN_PRIO {
        counter.store(0, Ordering::Relaxed);
    }
    for counter in &STRESS_CANCELLED_PRIO {
        counter.store(0, Ordering::Relaxed);
    }
}

/// Reset the diagnostic queue counters after a stress run. The stress test
/// prints its own counters, so this keeps the `work` shell command focused
/// on the deterministic boot self-test.
pub(crate) fn reset_stats() {
    for queue in &QUEUES {
        queue.posted.store(0, Ordering::Relaxed);
        queue.completed.store(0, Ordering::Relaxed);
        queue.cancelled.store(0, Ordering::Relaxed);
        queue.rejected.store(0, Ordering::Relaxed);
    }
}

fn stress_accounted() -> bool {
    let posted = STRESS_POSTED.load(Ordering::Acquire);
    let ran = STRESS_RAN.load(Ordering::Acquire);
    let cancelled = STRESS_CANCELLED.load(Ordering::Acquire);
    if posted != ran + cancelled {
        return false;
    }
    for prio in 0..3 {
        let posted = STRESS_POSTED_PRIO[prio].load(Ordering::Relaxed);
        let ran = STRESS_RAN_PRIO[prio].load(Ordering::Relaxed);
        let cancelled = STRESS_CANCELLED_PRIO[prio].load(Ordering::Relaxed);
        if posted != ran + cancelled {
            return false;
        }
    }
    true
}

/// Run a seeded multi-hart producer campaign against all three queues.
///
/// Returns true when every producer finished, every successful post is
/// accounted for as either a completed callback or a successful
/// cancellation, and no callback observed a corrupt priority argument.
pub fn stress(seed: u64, iters: usize) -> bool {
    let iters = iters.min(STRESS_MAX_ITERS);
    reset_stress_counters();
    STRESS_SEED.store(seed, Ordering::Release);
    STRESS_ITERS.store(iters, Ordering::Release);

    for id in 0..STRESS_PRODUCERS {
        let cpu = id % 2;
        crate::sched::spawn_on(
            cpu,
            "wq-stress",
            stress_producer,
            id,
            crate::sched::PRIO_LOW,
        );
    }

    // 500 ticks covers setup; large campaigns get extra time in proportion
    // to the requested operation count.
    let timeout_ticks = 500u32.saturating_add((iters / 50).min(4500) as u32);
    let mut done = false;
    let mut accounted = false;

    for _ in 0..timeout_ticks {
        if STRESS_DONE.load(Ordering::Acquire) == STRESS_PRODUCERS {
            done = true;
            if stress_accounted() {
                accounted = true;
                break;
            }
        }
        crate::timers::task_sleep(1);
    }

    let posted = STRESS_POSTED.load(Ordering::Acquire);
    let ran = STRESS_RAN.load(Ordering::Acquire);
    let cancelled = STRESS_CANCELLED.load(Ordering::Acquire);
    let full = STRESS_FULL.load(Ordering::Relaxed);
    let errors = STRESS_ERRORS.load(Ordering::Acquire);

    let mut ok = done && accounted && errors == 0;
    for prio in 0..3 {
        let posted = STRESS_POSTED_PRIO[prio].load(Ordering::Acquire);
        let ran = STRESS_RAN_PRIO[prio].load(Ordering::Acquire);
        let cancelled = STRESS_CANCELLED_PRIO[prio].load(Ordering::Acquire);
        if posted != ran + cancelled {
            ok = false;
        }
    }

    crate::println!(
        "[stress] seed={seed} iters={iters} producers={STRESS_PRODUCERS} posted={posted} ran={ran} cancelled={cancelled} full={full} errors={errors} {}",
        if ok { "ok" } else { "FAIL" }
    );
    if !ok {
        crate::println!(
            "[stress] detail: done={done} accounted={accounted} high={}/{}/{}, med={}/{}/{}, low={}/{}/{}",
            STRESS_POSTED_PRIO[0].load(Ordering::Acquire),
            STRESS_RAN_PRIO[0].load(Ordering::Acquire),
            STRESS_CANCELLED_PRIO[0].load(Ordering::Acquire),
            STRESS_POSTED_PRIO[1].load(Ordering::Acquire),
            STRESS_RAN_PRIO[1].load(Ordering::Acquire),
            STRESS_CANCELLED_PRIO[1].load(Ordering::Acquire),
            STRESS_POSTED_PRIO[2].load(Ordering::Acquire),
            STRESS_RAN_PRIO[2].load(Ordering::Acquire),
            STRESS_CANCELLED_PRIO[2].load(Ordering::Acquire),
        );
    }
    ok
}
