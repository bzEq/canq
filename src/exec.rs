//! Priority-aware async executor for interrupt bottom halves.
//!
//! One kernel task runs the executor for each priority band (`PRIO_HIGH`,
//! `PRIO_MED`, `PRIO_LOW`). A higher band therefore preempts a lower one
//! through the ordinary scheduler; futures inside one band are polled
//! cooperatively, FIFO. Bottom halves must be short and must yield at their
//! await points.
//!
//! Tasks are static [`AsyncTask`] nodes with inline future storage, so
//! spawning and waking never allocate and are safe from interrupt context.
//! A task future belongs to one executor for its lifetime and runs to
//! completion at most once.
//!
//! The IRQ top half latches its device state and calls
//! [`AsyncTask::wake`]. The bottom-half future awaits [`wait_for_wake`] (or
//! an async primitive built on the same waker protocol), handles the latched
//! state, and parks again.

use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use intrusive_collections::{intrusive_adapter, LinkedList, LinkedListLink, UnsafeRef};

use crate::sched::{self, PRIO_HIGH, PRIO_LOW, PRIO_MED};
use crate::sem::Semaphore;
use crate::sync::IrqSpinLock;

const STATE_IDLE: u8 = 0;
const STATE_QUEUED: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_WAITING: u8 = 3;
const STATE_COMPLETE: u8 = 4;

/// A type-erased poll function. The future pointer is stored alongside it.
type PollFn = unsafe fn(*mut (), &mut Context<'_>) -> Poll<()>;
type DropFn = unsafe fn(*mut ());

/// Inline future storage. 16-byte alignment covers every normal Rust future;
/// `spawn` rejects larger alignments.
#[repr(align(16))]
struct Storage<const N: usize>([u8; N]);

struct Header {
    link: LinkedListLink,
    state: AtomicU8,
    /// A wake arrived while the executor was polling this task.
    wake_pending: AtomicBool,
    /// Executor that owns the task; null until spawned.
    exec: AtomicPtr<Executor>,
    future: AtomicPtr<()>,
    poll: AtomicUsize,
    drop: AtomicUsize,
}

intrusive_adapter!(ReadyAdapter = UnsafeRef<Header>: Header { link => LinkedListLink });

struct ExecInner {
    ready: LinkedList<ReadyAdapter>,
}

/// One executor per priority band.
pub struct Executor {
    inner: IrqSpinLock<ExecInner>,
    waker: Semaphore,
}

impl Executor {
    const fn new() -> Self {
        Self {
            inner: IrqSpinLock::new(ExecInner {
                ready: LinkedList::new(ReadyAdapter::new()),
            }),
            waker: Semaphore::new(0),
        }
    }
}

static EXECUTORS: [Executor; 3] = [Executor::new(), Executor::new(), Executor::new()];

/// A static async task node with `N` bytes of inline future storage.
///
/// ```ignore
/// static UART_BH: AsyncTask<256> = AsyncTask::new();
/// UART_BH.spawn(uart_bottom_half(), PRIO_HIGH).unwrap();
/// ```
pub struct AsyncTask<const N: usize> {
    hdr: Header,
    storage: UnsafeCell<Storage<N>>,
}

// SAFETY: the future is only polled by the executor that owns the task.
// Everything else touches the atomics in `Header` or is serialized by the
// owning executor's `inner` lock. The node lives in a static, so the waker's
// header pointer stays valid even after the future completes.
unsafe impl<const N: usize> Sync for AsyncTask<N> {}

#[derive(Debug, PartialEq, Eq)]
pub enum SpawnError {
    BadPriority,
    AlreadySpawned,
    FutureTooLarge { size: usize, capacity: usize },
    FutureMisaligned { align: usize },
}

impl<const N: usize> AsyncTask<N> {
    pub const fn new() -> Self {
        Self {
            hdr: Header {
                link: LinkedListLink::new(),
                state: AtomicU8::new(STATE_IDLE),
                wake_pending: AtomicBool::new(false),
                exec: AtomicPtr::new(ptr::null_mut()),
                future: AtomicPtr::new(ptr::null_mut()),
                poll: AtomicUsize::new(0),
                drop: AtomicUsize::new(0),
            },
            storage: UnsafeCell::new(Storage([0; N])),
        }
    }

    /// Place `future` into this node and enqueue it on the executor for
    /// `prio`. A node can be spawned once; the future runs to completion.
    pub fn spawn<F>(&'static self, future: F, prio: u8) -> Result<(), SpawnError>
    where
        F: Future<Output = ()> + 'static,
    {
        let exec = executor_for(prio).ok_or(SpawnError::BadPriority)?;
        if core::mem::size_of::<F>() > N {
            return Err(SpawnError::FutureTooLarge {
                size: core::mem::size_of::<F>(),
                capacity: N,
            });
        }
        if core::mem::align_of::<F>() > 16 {
            return Err(SpawnError::FutureMisaligned {
                align: core::mem::align_of::<F>(),
            });
        }

        let hdr = &self.hdr;
        let mut inner = exec.inner.lock();
        if hdr.state.load(Ordering::Relaxed) != STATE_IDLE {
            return Err(SpawnError::AlreadySpawned);
        }

        // SAFETY: the storage is aligned for F (checked above) and the state
        // machine guarantees the slot is written once before it is polled.
        unsafe { ptr::write(self.storage.get() as *mut F, future) };
        hdr.future
            .store(self.storage.get() as *mut (), Ordering::Relaxed);
        hdr.poll.store(poll_task::<F> as usize, Ordering::Relaxed);
        hdr.drop.store(drop_task::<F> as usize, Ordering::Relaxed);
        hdr.exec
            .store(exec as *const Executor as *mut Executor, Ordering::Release);
        hdr.wake_pending.store(false, Ordering::Relaxed);
        hdr.state.store(STATE_QUEUED, Ordering::Relaxed);
        // SAFETY: the header lives in a static and is linked only while it is
        // in this executor's queue, which the lock protects.
        inner
            .ready
            .push_back(unsafe { UnsafeRef::from_raw(hdr as *const Header) });
        drop(inner);
        exec.waker.post();
        Ok(())
    }

    /// Wake the task from any context, including an interrupt handler.
    pub fn wake(&'static self) {
        wake_header(&self.hdr);
    }
}

fn executor_for(prio: u8) -> Option<&'static Executor> {
    match prio {
        PRIO_HIGH => Some(&EXECUTORS[0]),
        PRIO_MED => Some(&EXECUTORS[1]),
        PRIO_LOW => Some(&EXECUTORS[2]),
        _ => None,
    }
}

/// Monomorphized future poll, reached through the type-erased pointer.
unsafe fn poll_task<F: Future<Output = ()> + 'static>(
    p: *mut (),
    cx: &mut Context<'_>,
) -> Poll<()> {
    let future = &mut *(p as *mut F);
    Pin::new_unchecked(future).poll(cx)
}

unsafe fn drop_task<F>(p: *mut ()) {
    ptr::drop_in_place(p as *mut F);
}

unsafe fn waker_clone(p: *const ()) -> RawWaker {
    RawWaker::new(p, &VTABLE)
}

unsafe fn waker_wake(p: *const ()) {
    wake_header(p as *const Header);
}

unsafe fn waker_wake_by_ref(p: *const ()) {
    wake_header(p as *const Header);
}

unsafe fn waker_drop(_: *const ()) {}

static VTABLE: RawWakerVTable =
    RawWakerVTable::new(waker_clone, waker_wake, waker_wake_by_ref, waker_drop);

fn waker_for(hdr: *const Header) -> Waker {
    // SAFETY: the header lives in a static `AsyncTask`; the vtable only
    // touches its atomics and the owning executor's queue.
    unsafe { Waker::from_raw(RawWaker::new(hdr as *const (), &VTABLE)) }
}

fn wake_header(hdr: *const Header) {
    // SAFETY: called only with pointers derived from a static AsyncTask.
    let exec = unsafe { (*hdr).exec.load(Ordering::Acquire) };
    if exec.is_null() {
        return;
    }
    let exec = unsafe { &*exec };
    let mut post = false;
    {
        let mut inner = exec.inner.lock();
        match unsafe { (*hdr).state.load(Ordering::Relaxed) } {
            STATE_WAITING => {
                unsafe { (*hdr).state.store(STATE_QUEUED, Ordering::Relaxed) };
                // SAFETY: the task is in WAITING, so it is not linked.
                inner.ready.push_back(unsafe { UnsafeRef::from_raw(hdr) });
                post = true;
            }
            // A wake that arrives before the first poll (QUEUED) or during
            // a poll (RUNNING) is latched and forces one more poll.
            STATE_QUEUED | STATE_RUNNING => {
                unsafe { (*hdr).wake_pending.store(true, Ordering::Relaxed) };
            }
            _ => {}
        }
    }
    if post {
        exec.waker.post();
    }
}

const MAX_BATCH: usize = 8;

extern "C" fn executor_task(which: usize) {
    let exec = &EXECUTORS[which];
    loop {
        let mut batch = [ptr::null_mut::<Header>(); MAX_BATCH];
        let mut n = 0;
        {
            let mut inner = exec.inner.lock();
            while n < MAX_BATCH {
                let Some(task) = inner.ready.pop_front() else {
                    break;
                };
                let hdr = UnsafeRef::into_raw(task);
                // SAFETY: the header is static and was just removed from the
                // queue.
                unsafe { (*hdr).state.store(STATE_RUNNING, Ordering::Relaxed) };
                batch[n] = hdr;
                n += 1;
            }
        }
        if n == 0 {
            exec.waker.wait();
            continue;
        }
        for &hdr in &batch[..n] {
            // SAFETY: the header came from this executor's queue above.
            unsafe { poll_one(hdr, exec) };
        }
    }
}

unsafe fn poll_one(hdr: *mut Header, exec: &Executor) {
    let future = (*hdr).future.load(Ordering::Relaxed);
    let poll = (*hdr).poll.load(Ordering::Relaxed);
    let poll: PollFn = core::mem::transmute(poll);
    let waker = waker_for(hdr);
    let mut cx = Context::from_waker(&waker);
    let result = poll(future, &mut cx);

    let mut drop_future = false;
    {
        let mut inner = exec.inner.lock();
        match result {
            Poll::Ready(()) => {
                (*hdr).state.store(STATE_COMPLETE, Ordering::Relaxed);
                drop_future = true;
            }
            Poll::Pending => {
                if (*hdr).wake_pending.swap(false, Ordering::Relaxed) {
                    (*hdr).state.store(STATE_QUEUED, Ordering::Relaxed);
                    // SAFETY: the task is RUNNING and not linked; requeueing
                    // it here runs it again in the next executor batch.
                    inner.ready.push_back(UnsafeRef::from_raw(hdr));
                } else {
                    (*hdr).state.store(STATE_WAITING, Ordering::Relaxed);
                }
            }
        }
    }

    if drop_future {
        let drop = (*hdr).drop.load(Ordering::Relaxed);
        let drop: DropFn = core::mem::transmute(drop);
        // Dropping outside the executor lock lets a Drop impl call back into
        // the executor without deadlocking.
        drop(future);
        (*hdr).future.store(ptr::null_mut(), Ordering::Relaxed);
    }
}

/// Spawn the three executor kernel tasks. Call once at boot, before any
/// async task is spawned.
pub fn init() {
    sched::spawn_on(0, "exec-high", executor_task, 0, PRIO_HIGH);
    sched::spawn_on(0, "exec-med", executor_task, 1, PRIO_MED);
    sched::spawn_on(0, "exec-low", executor_task, 2, PRIO_LOW);
}

/// Cooperatively yield to the other futures in this priority band.
pub struct YieldNow {
    yielded: bool,
}

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

pub fn yield_now() -> YieldNow {
    YieldNow { yielded: false }
}

/// Park until an interrupt handler (or another task) calls
/// [`AsyncTask::wake`] on this task. The event must be latched by the waker;
/// the future is re-polled exactly once per wake.
pub struct WaitForWake {
    ready: bool,
}

impl Future for WaitForWake {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.ready {
            Poll::Ready(())
        } else {
            self.ready = true;
            Poll::Pending
        }
    }
}

pub fn wait_for_wake() -> WaitForWake {
    WaitForWake { ready: false }
}

// ---- runtime self-tests -------------------------------------------------

static BH_ARMED: AtomicU32 = AtomicU32::new(0);
static BH_DONE: AtomicU32 = AtomicU32::new(0);
static BH_ORDER: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static ORDER_SEQ: AtomicU32 = AtomicU32::new(0);

static BH_HIGH: AsyncTask<128> = AsyncTask::new();
static BH_MED: AsyncTask<128> = AsyncTask::new();
static BH_LOW: AsyncTask<128> = AsyncTask::new();

async fn bottom_half(id: usize) {
    BH_ARMED.fetch_add(1, Ordering::Release);
    loop {
        wait_for_wake().await;
        let order = ORDER_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        BH_ORDER[id].store(order, Ordering::Release);
        BH_DONE.fetch_add(1, Ordering::Release);
    }
}

pub fn tests() -> bool {
    BH_ARMED.store(0, Ordering::Relaxed);
    BH_DONE.store(0, Ordering::Relaxed);
    ORDER_SEQ.store(0, Ordering::Relaxed);
    for slot in &BH_ORDER {
        slot.store(0, Ordering::Relaxed);
    }

    BH_HIGH
        .spawn(bottom_half(0), PRIO_HIGH)
        .expect("exec: spawn high");
    BH_MED.spawn(bottom_half(1), PRIO_MED).expect("exec: spawn med");
    BH_LOW.spawn(bottom_half(2), PRIO_LOW).expect("exec: spawn low");

    // Wait until every bottom half has run its prologue. A wake that arrives
    // before the first poll is latched by the executor's wake_pending bit.
    let mut waited = 0u64;
    while BH_ARMED.load(Ordering::Acquire) < 3 && waited < 300 {
        crate::timer::sleep_ms(10);
        waited += 10;
    }
    let armed = BH_ARMED.load(Ordering::Acquire);
    if armed < 3 {
        crate::println!("[exec] bottom halves did not start: armed={armed}");
        return false;
    }

    BH_HIGH.wake();
    BH_MED.wake();
    BH_LOW.wake();

    let mut waits = 0u64;
    while BH_DONE.load(Ordering::Acquire) < 3 && waits < 300 {
        crate::timer::sleep_ms(10);
        waits += 10;
    }

    let order = [
        BH_ORDER[0].load(Ordering::Acquire),
        BH_ORDER[1].load(Ordering::Acquire),
        BH_ORDER[2].load(Ordering::Acquire),
    ];
    let order_ok = order == [1, 2, 3];
    crate::println!(
        "[exec] bands: order=high:{} med:{} low:{}: {}",
        order[0],
        order[1],
        order[2],
        if order_ok { "ok" } else { "FAILED" }
    );

    let yield_ok = yield_test();
    order_ok && yield_ok
}

static YIELD_A: AsyncTask<64> = AsyncTask::new();
static YIELD_B: AsyncTask<64> = AsyncTask::new();
static YIELD_COUNT: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static YIELD_DONE: AtomicU32 = AtomicU32::new(0);

async fn yield_worker(id: usize) {
    for _ in 0..4 {
        YIELD_COUNT[id].fetch_add(1, Ordering::Release);
        yield_now().await;
    }
    YIELD_DONE.fetch_add(1, Ordering::Release);
}

/// Two futures in one band must make progress in FIFO order when they
/// cooperatively yield.
fn yield_test() -> bool {
    YIELD_COUNT[0].store(0, Ordering::Relaxed);
    YIELD_COUNT[1].store(0, Ordering::Relaxed);
    YIELD_DONE.store(0, Ordering::Relaxed);
    YIELD_A
        .spawn(yield_worker(0), PRIO_LOW)
        .expect("exec: spawn yield a");
    YIELD_B
        .spawn(yield_worker(1), PRIO_LOW)
        .expect("exec: spawn yield b");

    let mut waits = 0u64;
    while YIELD_DONE.load(Ordering::Acquire) < 2 && waits < 300 {
        crate::timer::sleep_ms(10);
        waits += 10;
    }
    let a = YIELD_COUNT[0].load(Ordering::Acquire);
    let b = YIELD_COUNT[1].load(Ordering::Acquire);
    let ok = YIELD_DONE.load(Ordering::Acquire) == 2 && a == 4 && b == 4;
    crate::println!(
        "[exec] yield: a={a} b={b} done={}: {}",
        YIELD_DONE.load(Ordering::Acquire),
        if ok { "ok" } else { "FAILED" }
    );
    ok
}
