//! Compatibility layer for upstream Embassy crates.
//!
//! canq keeps its own priority executor; drivers only need the pieces below:
//!
//! * a `critical-section` implementation backed by the local IRQ mask,
//! * an `embassy-time` driver fed by the kernel tick,
//! * `portable-atomic` fallbacks for the 64-bit atomics RV32 lacks.
//!
//! The time driver uses a fixed table of wakers and is serviced from the
//! normal 10 ms kernel tick. It therefore needs no hardware compare register
//! of its own and cannot conflict with the scheduler timer. Resolution is
//! one tick, not the microsecond resolution reported by the driver's `now`.

use core::sync::atomic::Ordering;
use core::task::Waker;

use embassy_time_driver::{time_driver_impl, Driver};

use crate::cpu::{irq_restore, irq_save};
use crate::sync::IrqSpinLock;
use crate::trap::{rdtime, TIMEBASE_HZ};

struct CriticalSection;

critical_section::set_impl!(CriticalSection);

// SAFETY: disabling the local interrupt mask prevents an interrupt handler
// from entering a critical section on this hart. It does not serialize
// against other harts; `critical-section` only promises current-thread
// exclusion. Data shared between harts must use an inter-processor lock.
unsafe impl critical_section::Impl for CriticalSection {
    unsafe fn acquire() -> critical_section::RawRestoreState {
        let state = irq_save();
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        state
    }

    unsafe fn release(restore_state: critical_section::RawRestoreState) {
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        irq_restore(restore_state);
    }
}

/// Convert the platform timebase into the 1 MHz tick used by embassy-time.
fn now_us() -> u64 {
    let ticks = rdtime();
    (ticks / TIMEBASE_HZ) * 1_000_000 + ((ticks % TIMEBASE_HZ) * 1_000_000) / TIMEBASE_HZ
}

const MAX_TIME_WAKERS: usize = 64;

struct TimeSlot {
    deadline: u64,
    waker: Option<Waker>,
}

impl TimeSlot {
    const fn empty() -> Self {
        Self {
            deadline: 0,
            waker: None,
        }
    }
}

struct TimeState {
    slots: [TimeSlot; MAX_TIME_WAKERS],
}

static TIME_STATE: IrqSpinLock<TimeState> = IrqSpinLock::new(TimeState {
    slots: [const { TimeSlot::empty() }; MAX_TIME_WAKERS],
});

struct TimeDriver;

time_driver_impl!(static TIME_DRIVER: TimeDriver = TimeDriver);

impl Driver for TimeDriver {
    fn now(&self) -> u64 {
        now_us()
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        // `Timer` polls call this again on every poll. Updating the existing
        // slot with `will_wake` keeps one task from filling the table with
        // duplicate registrations.
        let now = now_us();
        if at <= now {
            waker.wake_by_ref();
            return;
        }

        let mut state = TIME_STATE.lock();
        if let Some(slot) = state
            .slots
            .iter_mut()
            .find(|slot| slot.waker.as_ref().is_some_and(|w| w.will_wake(waker)))
        {
            slot.deadline = at;
            return;
        }
        if let Some(slot) = state.slots.iter_mut().find(|slot| slot.waker.is_none()) {
            slot.deadline = at;
            slot.waker = Some(waker.clone());
            return;
        }
        drop(state);
        panic!("embassy time: waker table full");
    }
}

/// Wake every embassy-time timer whose deadline has passed. Called from the
/// kernel tick on each hart; the table lock makes concurrent ticks safe.
pub fn on_tick() {
    let now = now_us();
    let mut state = TIME_STATE.lock();
    for slot in &mut state.slots {
        if slot.deadline <= now && slot.waker.is_some() {
            if let Some(waker) = slot.waker.take() {
                waker.wake();
            }
        }
    }
}

// ---- compatibility self-test -------------------------------------------

use core::sync::atomic::{AtomicBool, AtomicU32};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};

use crate::exec::AsyncTask;
use crate::sched::PRIO_MED;
use crate::timers::{self, TimerSlot};

static TEST_SIGNAL: Signal<CriticalSectionRawMutex, u32> = Signal::new();
static TEST_TASK: AsyncTask<256> = AsyncTask::new();
static TEST_DONE: AtomicBool = AtomicBool::new(false);
static TEST_ELAPSED_MS: AtomicU32 = AtomicU32::new(0);
static TEST_VALUE: AtomicU32 = AtomicU32::new(0);
static TEST_SELECT_OK: AtomicBool = AtomicBool::new(false);
static TEST_ATOMIC: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(0);

fn signal_cb(_slot: &TimerSlot) {
    TEST_SIGNAL.signal(42);
}

async fn test_task() {
    let selected =
        embassy_futures::select::select(core::future::ready(7u32), core::future::pending::<u32>())
            .await;
    TEST_SELECT_OK.store(
        matches!(selected, embassy_futures::select::Either::First(7)),
        Ordering::Release,
    );

    let start = embassy_time::Instant::now();
    Timer::after(Duration::from_millis(20)).await;
    let elapsed = start.elapsed().as_millis() as u32;
    let value = TEST_SIGNAL.wait().await;
    TEST_ELAPSED_MS.store(elapsed, Ordering::Release);
    TEST_VALUE.store(value, Ordering::Release);
    TEST_DONE.store(true, Ordering::Release);
}

/// Run the embassy compatibility self-test. Called once from the kernel
/// checker, after the priority executor's own tests.
pub fn tests() -> bool {
    TEST_DONE.store(false, Ordering::Release);
    TEST_ELAPSED_MS.store(0, Ordering::Release);
    TEST_VALUE.store(0, Ordering::Release);
    TEST_SELECT_OK.store(false, Ordering::Release);
    TEST_ATOMIC.store(0x0123_4567_89AB_CDEF, Ordering::Relaxed);

    TEST_TASK
        .spawn(test_task(), PRIO_MED)
        .expect("embassy: spawn test task");
    timers::timer_start(rdtime() + 2 * crate::trap::TICK_INTERVAL, signal_cb, 0)
        .expect("embassy: signal timer");

    for _ in 0..200 {
        if TEST_DONE.load(Ordering::Acquire) {
            break;
        }
        timers::task_sleep(1);
    }

    let done = TEST_DONE.load(Ordering::Acquire);
    let elapsed = TEST_ELAPSED_MS.load(Ordering::Acquire);
    let value = TEST_VALUE.load(Ordering::Acquire);
    let select_ok = TEST_SELECT_OK.load(Ordering::Acquire);
    let atomic_ok = TEST_ATOMIC.load(Ordering::Relaxed) == 0x0123_4567_89AB_CDEF;
    let ok = done && elapsed >= 20 && elapsed < 100 && value == 42 && select_ok && atomic_ok;
    crate::println!(
        "[embassy] timer={elapsed}ms signal={value} select={} atomic={} {}",
        if select_ok { "ok" } else { "FAIL" },
        if atomic_ok { "ok" } else { "FAIL" },
        if ok { "ok" } else { "FAIL" }
    );
    ok
}
