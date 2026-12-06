//! Kernel timers on top of the intrusive binary min-heap
//! (`intrusive_heap` crate).
//!
//! * Fixed pool of [`MAX_TIMERS`] slots; the heap and every slot field
//!   are guarded by one `IrqSpinLock`, so nothing is ever allocated.
//! * Expired timers fire from the tick handler ([`on_tick`], interrupt
//!   context, timer lock held): callbacks must be short, must not
//!   block, and must not call other timer APIs.
//! * [`task_sleep`] arms a one-shot timer whose callback wakes the
//!   calling task; granularity is one tick (10 ms).
//!
//! Re-arming: a fired timer's slot is free, so call [`timer_start`]
//! again (the self-test uses a low-rate "refiller" task that re-arms
//! after each fire, because callbacks must not touch the timer lock).
//! [`timer_rearm`] changes the deadline of an armed timer in place
//! (erase, rewrite the key while unlinked, re-insert — the pattern the
//! heap crate documents).

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use intrusive_heap::{HeapLink, HeapNode, IntrusiveHeap};

use crate::cpu::{irq_restore, irq_save, irqs_enabled};
use crate::sched::{self, current_task, Task, TASK_BLOCKED};
use crate::sync::IrqSpinLock;
use crate::trap::{rdtime, TICK_INTERVAL};

/// Timer pool size.
pub const MAX_TIMERS: usize = 16;

/// Timer expiry callback. Runs in interrupt context with the timer lock
/// held: keep it short, never block, never call timer APIs.
pub type TimerFn = fn(&TimerSlot);

/// One timer slot. Slots live in a static array for the lifetime of the
/// kernel; while linked in the heap a slot must not move and its
/// `deadline` (the heap key) must not change except through
/// [`timer_rearm`], which erases it first.
pub struct TimerSlot {
    /// Absolute expiry time in `rdtime()` units.
    deadline: u64,
    func: Option<TimerFn>,
    /// Caller-defined argument handed to `func` (e.g. a `*mut Task`).
    arg: usize,
    id: u32,
    /// Slot is allocated: armed, or pending expiry inside [`on_tick`].
    in_use: bool,
    link: HeapLink<TimerSlot>,
}

const UNLINKED: TimerSlot = TimerSlot {
    deadline: 0,
    func: None,
    arg: 0,
    id: 0,
    in_use: false,
    link: HeapLink::new(),
};

impl TimerSlot {
    /// Caller argument passed to [`timer_start`]; available to callbacks.
    pub fn arg(&self) -> usize {
        self.arg
    }
}

// SAFETY: slots live in a pinned static array and every access happens
// under the timer lock (`HEAP`); the heap itself stores raw pointers
// but never touches a slot outside that lock.
unsafe impl Sync for TimerSlot {}

// SAFETY: slots are pinned (static array), linked into the single
// global heap only under the timer lock, and `deadline` changes only
// while the slot is unlinked.
unsafe impl HeapNode for TimerSlot {
    type Key = u64;

    fn key(&self) -> &u64 {
        &self.deadline
    }

    fn heap_link(&self) -> &HeapLink<Self> {
        &self.link
    }
}

static SLOTS: [TimerSlot; MAX_TIMERS] = [const { UNLINKED }; MAX_TIMERS];

static HEAP: IrqSpinLock<IntrusiveHeap<TimerSlot>> = IrqSpinLock::new(IntrusiveHeap::new());

#[inline]
fn slot_ptr(id: usize) -> *mut TimerSlot {
    debug_assert!(id < MAX_TIMERS);
    unsafe { SLOTS.as_ptr().cast_mut().add(id) }
}

/// Arm a one-shot timer: `func(slot)` runs when `rdtime()` reaches
/// `deadline`. Returns the timer id, or `None` when the pool is full.
pub fn timer_start(deadline: u64, func: TimerFn, arg: usize) -> Option<usize> {
    let mut heap = HEAP.lock();
    let id = SLOTS.iter().position(|s| !s.in_use)?;
    let p = slot_ptr(id);
    unsafe {
        (*p).deadline = deadline;
        (*p).func = Some(func);
        (*p).arg = arg;
        (*p).id = id as u32;
        (*p).in_use = true;
        // SAFETY: the slot is alive (static array), was unlinked (it was
        // free), and stays pinned for the lifetime of the kernel.
        heap.insert(NonNull::new_unchecked(p));
    }
    Some(id)
}

/// Disarm a timer. Returns false if `id` does not name an armed timer.
pub fn timer_cancel(id: usize) -> bool {
    if id >= MAX_TIMERS {
        return false;
    }
    let p = slot_ptr(id);
    let mut heap = HEAP.lock();
    unsafe {
        if !(*p).in_use {
            return false;
        }
        // SAFETY: the slot is alive; erase() tolerates an unlinked node.
        let _ = heap.erase(NonNull::new_unchecked(p));
        (*p).in_use = false;
    }
    true
}

/// Change the deadline of an armed timer in place. Returns false if
/// `id` does not name an armed timer.
pub fn timer_rearm(id: usize, deadline: u64) -> bool {
    if id >= MAX_TIMERS {
        return false;
    }
    let p = slot_ptr(id);
    let mut heap = HEAP.lock();
    unsafe {
        if !(*p).in_use {
            return false;
        }
        // SAFETY: the slot is alive; erase() unlinks it (or reports it
        // unlinked), after which rewriting the key is safe.
        let _ = heap.erase(NonNull::new_unchecked(p));
        (*p).deadline = deadline;
        // SAFETY: the slot is alive, unlinked, and pinned.
        heap.insert(NonNull::new_unchecked(p));
    }
    true
}

/// Fire every timer whose deadline has passed. Called from the timer
/// interrupt path with IRQs disabled; callbacks run here, in interrupt
/// context, under the timer lock.
pub fn on_tick(now: u64) {
    let mut heap = HEAP.lock();
    while let Some(front) = heap.front() {
        let p = front.as_ptr();
        // SAFETY: the front node is a live, linked slot.
        if unsafe { (*p).deadline } > now {
            break;
        }
        let popped = heap.pop_front().expect("front was Some");
        let p = popped.as_ptr();
        unsafe {
            (*p).in_use = false;
            let func = (*p).func;
            // Free the slot before the callback runs: callbacks must not
            // call timer APIs (the timer lock is held), so nothing can
            // observe the slot as armed-but-unlinked.
            if let Some(f) = func {
                f(&*p);
            }
        }
    }
}

/// Timer callback for [`task_sleep`]: wake the sleeping task.
fn wake_task_cb(slot: &TimerSlot) {
    // SAFETY: `arg` is the *mut Task of the task that called
    // task_sleep(); task structs are never freed, and
    // wake_after_handoff only needs the task alive with IRQs disabled
    // (this runs in the timer IRQ path).
    let t = slot.arg as *mut Task;
    unsafe { sched::wake_after_handoff(t) };
}

/// Put the calling task to sleep for `ticks` ticks (10 ms each).
///
/// Task context only; granularity is one tick. Implemented as a
/// one-shot timer whose callback wakes the sleeper via
/// `wake_after_handoff`, so the wake may land on any hart's tick.
pub fn task_sleep(ticks: u32) {
    debug_assert!(irqs_enabled(), "task_sleep: task context only");
    let cur = current_task();
    let deadline = rdtime() + u64::from(ticks) * TICK_INTERVAL;
    timer_start(deadline, wake_task_cb, cur as usize).expect("timers: pool exhausted");

    let flags = irq_save();
    unsafe {
        (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
    }
    // schedule() requires IRQs disabled; the wake comes from the timer
    // callback (runqueue lock + IPI/need_resched).
    sched::schedule();
    irq_restore(flags);
}
