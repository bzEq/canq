//! Kernel timers on top of the intrusive binary min-heap
//! (`intrusive_heap` crate).
//!
//! * Fixed pool of [`MAX_TIMERS`] slots. The heap, slot state and the
//!   deferred due queue have separate IRQ-safe locks; nothing is allocated.
//! * Deferred timers expire in the tick handler, which moves them to a
//!   bounded due queue. A CPU0 bottom-half task runs the callbacks in task
//!   context without the timer lock, so they may call the timer API. A
//!   blocking callback stalls all deferred timers.
//! * [`task_sleep`] uses an inline timer: its wake callback runs directly in
//!   the tick handler so sleeping tasks are not delayed by the bottom half.
//! * [`TimerId`] pairs the slot index with a generation, so a stale handle
//!   cannot cancel or rearm a reused slot.
//!
//! Cancel/rearm semantics:
//! * ARMED: removed/rekeyed immediately.
//! * PENDING (queued, callback not started): removed from the queue if
//!   possible; rearm schedules the new deadline.
//! * RUNNING: cancel is a request that takes effect after the callback
//!   returns; rearm schedules the next deadline after the callback returns.
//!   A cancel wins over a concurrent rearm.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use intrusive_heap::{HeapLink, HeapNode, IntrusiveHeap};

use crate::cpu::{irq_restore, irq_save, irqs_enabled};
use crate::sched::{self, current_task, Task, PRIO_TIMER, TASK_BLOCKED};
use crate::sem::Semaphore;
use crate::sync::IrqSpinLock;
use crate::trap::{rdtime, TICK_INTERVAL};

/// Timer pool size.
pub const MAX_TIMERS: usize = 16;

/// Bound on queued expirations. Rearming a pending timer can briefly leave
/// a stale entry, so this is larger than the slot pool.
const DUE_CAP: usize = 2 * MAX_TIMERS;

/// Timer expiry callback.
///
/// Deferred callbacks run in task context on the timer bottom-half task
/// (priority [`PRIO_TIMER`]) without the timer lock, so they may call the
/// timer API but must not block. Inline callbacks (`task_sleep`) run in the
/// tick IRQ under the timer lock and must not call timer APIs.
pub type TimerFn = fn(&TimerSlot);

/// Identity of an active timer.
///
/// The generation changes whenever the slot is reused, so a stale ID cannot
/// cancel or rearm a newer timer in the same slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerId {
    slot: u8,
    generation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerState {
    Free,
    Armed,
    Pending,
    Running,
    Cancelled,
}

/// One timer slot. Slots live in a static array for the lifetime of the
/// kernel; while linked in the heap a slot must not move and its
/// `deadline` (the heap key) must not change except while unlinked.
pub struct TimerSlot {
    /// Absolute expiry time in `rdtime()` units.
    deadline: u64,
    func: Option<TimerFn>,
    /// Caller-defined argument handed to `func` (e.g. a `*mut Task`).
    arg: usize,
    index: u8,
    generation: u32,
    state: TimerState,
    /// `task_sleep` wakeups run directly from the tick handler.
    inline: bool,
    /// A cancel arrived while the deferred callback was running.
    cancel_requested: bool,
    /// A rearm arrived while the deferred callback was running.
    rearm_after_run: Option<u64>,
    link: HeapLink<TimerSlot>,
}

const UNLINKED: TimerSlot = TimerSlot {
    deadline: 0,
    func: None,
    arg: 0,
    index: 0,
    generation: 0,
    state: TimerState::Free,
    inline: false,
    cancel_requested: false,
    rearm_after_run: None,
    link: HeapLink::new(),
};

impl TimerSlot {
    /// Caller argument passed to [`timer_start`]; available to callbacks.
    pub fn arg(&self) -> usize {
        self.arg
    }

    /// Identity to pass to [`timer_rearm`] or [`timer_cancel`], for example
    /// from inside the callback to make a periodic timer.
    pub fn id(&self) -> TimerId {
        TimerId {
            slot: self.index,
            generation: self.generation,
        }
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

struct DueQueue {
    entries: [Option<TimerId>; DUE_CAP],
    len: usize,
}

impl DueQueue {
    const fn new() -> Self {
        Self {
            entries: [None; DUE_CAP],
            len: 0,
        }
    }

    fn push(&mut self, id: TimerId) -> bool {
        if self.len == DUE_CAP {
            return false;
        }
        self.entries[self.len] = Some(id);
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<TimerId> {
        if self.len == 0 {
            return None;
        }
        let id = self.entries[0].take();
        for i in 0..self.len - 1 {
            self.entries[i] = self.entries[i + 1].take();
        }
        self.entries[self.len - 1] = None;
        self.len -= 1;
        id
    }

    fn remove(&mut self, id: &TimerId) -> bool {
        let Some(pos) = self.entries[..self.len]
            .iter()
            .position(|entry| entry.as_ref() == Some(id))
        else {
            return false;
        };
        for i in pos..self.len - 1 {
            self.entries[i] = self.entries[i + 1].take();
        }
        self.entries[self.len - 1] = None;
        self.len -= 1;
        true
    }
}

static DUE: IrqSpinLock<DueQueue> = IrqSpinLock::new(DueQueue::new());
static BH_SIGNAL: Semaphore = Semaphore::new(0);

#[inline]
fn slot_ptr(index: usize) -> *mut TimerSlot {
    debug_assert!(index < MAX_TIMERS);
    unsafe { SLOTS.as_ptr().cast_mut().add(index) }
}

/// Must be called with the timer lock held.
fn id_of(p: *mut TimerSlot) -> TimerId {
    unsafe {
        TimerId {
            slot: (*p).index,
            generation: (*p).generation,
        }
    }
}

/// Look up an active slot for `id`. Must be called with the timer lock held.
fn slot_for(id: TimerId) -> Option<*mut TimerSlot> {
    if id.slot as usize >= MAX_TIMERS {
        return None;
    }
    let p = slot_ptr(id.slot as usize);
    unsafe {
        if (*p).generation == id.generation && (*p).state != TimerState::Free {
            Some(p)
        } else {
            None
        }
    }
}

fn start(deadline: u64, func: TimerFn, arg: usize, inline: bool) -> Option<TimerId> {
    let mut heap = HEAP.lock();
    let index = SLOTS.iter().position(|s| s.state == TimerState::Free)?;
    let p = slot_ptr(index);
    unsafe {
        (*p).deadline = deadline;
        (*p).func = Some(func);
        (*p).arg = arg;
        (*p).index = index as u8;
        (*p).generation = (*p).generation.wrapping_add(1);
        (*p).state = TimerState::Armed;
        (*p).inline = inline;
        (*p).cancel_requested = false;
        (*p).rearm_after_run = None;
        // SAFETY: the slot is alive (static array), was unlinked (it was
        // free), and stays pinned for the lifetime of the kernel.
        heap.insert(NonNull::new_unchecked(p));
        Some(id_of(p))
    }
}

/// Arm a deferred one-shot timer: `func(slot)` runs from the timer
/// bottom-half task when `rdtime()` reaches `deadline`. Returns the timer
/// ID, or `None` when the pool is full.
pub fn timer_start(deadline: u64, func: TimerFn, arg: usize) -> Option<TimerId> {
    start(deadline, func, arg, false)
}

/// Disarm a timer. Returns false if `id` does not name an active timer.
///
/// Cancelling a RUNNING timer only requests cancellation: the callback
/// already executing cannot be stopped, but the slot is not reused until
/// it returns.
pub fn timer_cancel(id: TimerId) -> bool {
    let mut heap = HEAP.lock();
    let Some(p) = slot_for(id) else {
        return false;
    };
    unsafe {
        match (*p).state {
            TimerState::Armed => {
                // SAFETY: the slot is alive and linked.
                let _ = heap.erase(NonNull::new_unchecked(p));
                (*p).state = TimerState::Free;
                true
            }
            TimerState::Pending => {
                let mut due = DUE.lock();
                if due.remove(&id) {
                    (*p).state = TimerState::Free;
                    true
                } else {
                    // The bottom half popped the entry but has not started
                    // the callback yet; it will see CANCELLED and free the
                    // slot without running it.
                    (*p).state = TimerState::Cancelled;
                    true
                }
            }
            TimerState::Running => {
                (*p).cancel_requested = true;
                true
            }
            _ => false,
        }
    }
}

/// Change the deadline of an active timer. Returns false if `id` does not
/// name an active timer, or if a running timer is already being cancelled.
///
/// Rearming a RUNNING timer schedules the new deadline after the current
/// callback returns.
pub fn timer_rearm(id: TimerId, deadline: u64) -> bool {
    let mut heap = HEAP.lock();
    let Some(p) = slot_for(id) else {
        return false;
    };
    unsafe {
        match (*p).state {
            TimerState::Armed => {
                // SAFETY: the slot is alive; erase() unlinks it, after which
                // rewriting the key is safe.
                let _ = heap.erase(NonNull::new_unchecked(p));
                (*p).deadline = deadline;
                // SAFETY: the slot is alive, unlinked, and pinned.
                heap.insert(NonNull::new_unchecked(p));
                true
            }
            TimerState::Pending => {
                let mut due = DUE.lock();
                // If the bottom half already popped the entry, it will see
                // ARMED after we drop the timer lock and skip it.
                let _ = due.remove(&id);
                (*p).deadline = deadline;
                (*p).state = TimerState::Armed;
                (*p).cancel_requested = false;
                (*p).rearm_after_run = None;
                // SAFETY: the slot is alive, unlinked (the tick handler
                // popped it), and pinned.
                heap.insert(NonNull::new_unchecked(p));
                true
            }
            TimerState::Running => {
                if (*p).cancel_requested {
                    return false;
                }
                (*p).rearm_after_run = Some(deadline);
                true
            }
            _ => false,
        }
    }
}

/// Fire every timer whose deadline has passed. Called from the timer
/// interrupt path with IRQs disabled. Inline callbacks run here under the
/// timer lock; deferred callbacks are queued for the bottom half.
pub fn on_tick(now: u64) {
    let mut heap = HEAP.lock();
    let mut queued = false;
    while let Some(front) = heap.front() {
        let p = front.as_ptr();
        // SAFETY: the front node is a live, linked slot.
        if unsafe { (*p).deadline } > now {
            break;
        }
        if unsafe { (*p).inline } {
            let popped = heap.pop_front().expect("front was Some");
            let p = popped.as_ptr();
            unsafe {
                (*p).state = TimerState::Free;
                let func = (*p).func;
                // Inline callbacks must not call timer APIs: the timer lock
                // is held and the slot is already reusable.
                if let Some(f) = func {
                    f(&*p);
                }
            }
            continue;
        }

        let mut due = DUE.lock();
        if due.len == DUE_CAP {
            // Leave the timer armed; the bottom half will make room and the
            // next tick retries.
            break;
        }
        let popped = heap.pop_front().expect("front was Some");
        let p = popped.as_ptr();
        unsafe {
            (*p).state = TimerState::Pending;
            let id = id_of(p);
            let pushed = due.push(id);
            debug_assert!(pushed);
        }
        queued = true;
    }
    drop(heap);
    if queued {
        BH_SIGNAL.post();
    }
}

/// Timer bottom-half task: run deferred callbacks in task context, with no
/// timer lock held. A blocking callback stalls every later deferred timer.
extern "C" fn bottom_half(_arg: usize) {
    loop {
        BH_SIGNAL.wait();
        drain_due();
    }
}

fn drain_due() {
    loop {
        let Some(id) = DUE.lock().pop() else {
            break;
        };
        let p = slot_ptr(id.slot as usize);
        let func = {
            let heap = HEAP.lock();
            let _ = &heap;
            unsafe {
                if (*p).generation != id.generation {
                    continue;
                }
                match (*p).state {
                    TimerState::Pending => {
                        (*p).state = TimerState::Running;
                        (*p).func
                    }
                    TimerState::Cancelled => {
                        (*p).state = TimerState::Free;
                        continue;
                    }
                    // Rearmed or already finished: this was a stale entry.
                    _ => continue,
                }
            }
        };

        if let Some(f) = func {
            // SAFETY: the slot stays RUNNING until the callback returns, so
            // it cannot be reused while this reference is live. Deferred
            // callbacks are documented to receive the recorded `arg`.
            f(unsafe { &*p });
        }

        let mut heap = HEAP.lock();
        unsafe {
            if (*p).state == TimerState::Running {
                if (*p).cancel_requested {
                    (*p).state = TimerState::Free;
                } else if let Some(deadline) = (*p).rearm_after_run.take() {
                    (*p).deadline = deadline;
                    (*p).state = TimerState::Armed;
                    // SAFETY: the slot is alive, unlinked, and pinned.
                    heap.insert(NonNull::new_unchecked(p));
                } else {
                    (*p).state = TimerState::Free;
                }
            }
            (*p).cancel_requested = false;
            (*p).rearm_after_run = None;
        }
    }
}

/// Spawn the timer bottom half on CPU0. Must be called once at boot, before
/// any deferred timer can fire.
pub fn init() {
    sched::spawn_on(0, "timer-bh", bottom_half, 0, PRIO_TIMER);
}

/// Timer callback for [`task_sleep`]: wake the sleeping task.
///
/// This is an inline timer: it runs in the tick IRQ with the timer lock
/// held, so it must not call timer APIs. The sleeping task is blocked in
/// `task_sleep` and cannot exit until this callback wakes it, which keeps
/// the slab-allocated `Task` alive for the duration of the call.
fn wake_task_cb(slot: &TimerSlot) {
    // SAFETY: `arg` is the *mut Task of the task that called
    // task_sleep(); a blocked task cannot exit, and wake_after_handoff
    // only needs the task alive with IRQs disabled.
    let t = slot.arg as *mut Task;
    unsafe { sched::wake_after_handoff(t) };
}

/// Put the calling task to sleep for `ticks` ticks (10 ms each).
///
/// Task context only; granularity is one tick. Implemented as an inline
/// one-shot timer whose callback wakes the sleeper via `wake_after_handoff`,
/// so the wake may land on any hart's tick and is not delayed by the timer
/// bottom half.
pub fn task_sleep(ticks: u32) {
    debug_assert!(irqs_enabled(), "task_sleep: task context only");
    let cur = current_task();
    let deadline = rdtime() + u64::from(ticks) * TICK_INTERVAL;
    start(deadline, wake_task_cb, cur as usize, true).expect("timers: pool exhausted");

    let flags = irq_save();
    unsafe {
        (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
    }
    // schedule() requires IRQs disabled; the wake comes from the timer
    // callback (runqueue lock + IPI/need_resched).
    sched::schedule();
    irq_restore(flags);
}
