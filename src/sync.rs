//! Kernel synchronization.
//!
//! `IrqSpinLock` is the low-level primitive. `Mutex` is the Solaris-style
//! turnstile mutex with priority inheritance:
//!
//! * a contended locker enqueues itself in the mutex's turnstile (FIFO
//!   within a priority) and donates its effective priority to the owner
//! * `unlock()` picks the highest-priority waiter and hands ownership
//!   directly to it (no thundering herd, no lost wakeup)
//! * the owner's effective priority is restored from its base priority
//!   when it releases the last waiter
//!
//! `CeilingMutex` wraps `Mutex` with a static priority ceiling: the owner
//! runs at the ceiling while it holds the lock, covering the window before
//! a high-priority waiter has blocked. It still uses the same turnstile and
//! PI handoff.
//!
//! Solaris allocates turnstiles from a hash table keyed by the object
//! address; this minimal kernel embeds one turnstile per mutex.  The owner
//! pointer and `Task::waiting_on` implement the turnstile chain used by
//! `sched::propagate_priority()`.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use intrusive_collections::{LinkedList, UnsafeRef};

use crate::cpu::{irq_restore, irq_save, irqs_enabled};
use crate::sched::{self, current_task, Task, TASK_BLOCKED, WaitAdapter};

pub struct IrqSpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// Locking rules are enforced by the kernel, not by the type system.
unsafe impl<T> Sync for IrqSpinLock<T> {}
unsafe impl<T> Send for IrqSpinLock<T> {}

pub struct IrqSpinLockGuard<'a, T> {
    lock: &'a IrqSpinLock<T>,
    flags: usize,
    restore: bool,
}

impl<T> IrqSpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    fn acquire(&self) {
        while self.locked.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }

    /// Take the lock and disable local IRQs; the guard restores them.
    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        let flags = irq_save();
        self.acquire();
        IrqSpinLockGuard {
            lock: self,
            flags,
            restore: true,
        }
    }

    /// Take the lock without touching the IRQ state. The caller must have
    /// IRQs disabled already; this avoids restoring them too early while
    /// still inside a critical section.
    pub fn lock_raw(&self) -> IrqSpinLockGuard<'_, T> {
        debug_assert!(!irqs_enabled());
        self.acquire();
        IrqSpinLockGuard {
            lock: self,
            flags: 0,
            restore: false,
        }
    }
}

impl<T> Drop for IrqSpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        if self.restore {
            irq_restore(self.flags);
        }
    }
}

impl<T> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

struct TurnstileInner {
    waiters: LinkedList<WaitAdapter>,
    blocked_total: u64,
}

pub struct Turnstile {
    /// Lock-free readable by the PI chain walk; written under `inner`.
    pub owner: AtomicPtr<Task>,
    inner: IrqSpinLock<TurnstileInner>,
}

impl Turnstile {
    pub const fn new() -> Self {
        Self {
            owner: AtomicPtr::new(core::ptr::null_mut()),
            inner: IrqSpinLock::new(TurnstileInner {
                waiters: LinkedList::new(WaitAdapter::new()),
                blocked_total: 0,
            }),
        }
    }
}

pub struct Mutex<T> {
    turnstile: Turnstile,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for Mutex<T> {}
unsafe impl<T: Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
}

/// Pop the highest-eprio waiter, FIFO among equals, preserving the order
/// of the remaining waiters.
pub(crate) fn take_highest_waiter(list: &mut LinkedList<WaitAdapter>) -> Option<*mut Task> {
    if list.is_empty() {
        return None;
    }

    let mut best: *mut Task = core::ptr::null_mut();
    let mut best_prio = 0u8;
    for t in list.iter() {
        let p = t as *const Task as *mut Task;
        let prio = unsafe { (*p).eprio.load(Ordering::Relaxed) };
        if best.is_null() || prio > best_prio {
            best = p;
            best_prio = prio;
        }
    }
    if best.is_null() {
        return None;
    }

    let mut rest: LinkedList<WaitAdapter> = LinkedList::new(WaitAdapter::new());
    let mut removed = false;
    while let Some(t) = list.pop_front() {
        let p = UnsafeRef::into_raw(t);
        if !removed && p == best {
            removed = true;
        } else {
            unsafe { rest.push_back(UnsafeRef::from_raw(p)) };
        }
    }
    while let Some(t) = rest.pop_front() {
        list.push_back(t);
    }
    Some(best)
}

fn max_waiter_prio(list: &LinkedList<WaitAdapter>) -> u8 {
    let mut max = 0u8;
    for t in list.iter() {
        let prio = t.eprio.load(Ordering::Relaxed);
        if prio > max {
            max = prio;
        }
    }
    max
}

impl<T> Mutex<T> {
    pub const fn new(data: T) -> Self {
        Self {
            turnstile: Turnstile::new(),
            data: UnsafeCell::new(data),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        let flags = irq_save();
        let cur = current_task();
        let mut woken = false;

        loop {
            let acquired = {
                let mut t = self.turnstile.inner.lock_raw();
                let owner = self.turnstile.owner.load(Ordering::Relaxed);
                if owner.is_null() {
                    self.turnstile.owner.store(cur, Ordering::Relaxed);
                    true
                } else if woken && owner == cur {
                    // Ownership was handed to us by unlock().
                    true
                } else {
                    unsafe {
                        (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
                        (*cur).blocks.fetch_add(1, Ordering::Relaxed);
                        (*cur)
                            .waiting_on
                            .store(&self.turnstile as *const Turnstile as *mut Turnstile, Ordering::Relaxed);
                        t.blocked_total += 1;
                        t.waiters.push_back(UnsafeRef::from_raw(cur));
                        // Priority inheritance: donate our effective
                        // priority to the owner and up its chain.
                        let prio = (*cur).eprio.load(Ordering::Relaxed);
                        sched::propagate_priority(owner, prio);
                    }
                    false
                }
            };

            if acquired {
                irq_restore(flags);
                return MutexGuard { mutex: self };
            }

            woken = true;
            // IRQs stay disabled across schedule(); the waker already
            // queued us on our CPU's runqueue before this point.
            sched::schedule();
        }
    }

    fn unlock(&self) {
        let flags = irq_save();
        let cur = current_task();
        let mut wake: *mut Task = core::ptr::null_mut();

        {
            let mut t = self.turnstile.inner.lock_raw();

            debug_assert_eq!(
                self.turnstile.owner.load(Ordering::Relaxed),
                cur,
                "unlock by a non-owner"
            );

            if let Some(w) = take_highest_waiter(&mut t.waiters) {
                unsafe {
                    (*w).waiting_on.store(core::ptr::null_mut(), Ordering::Relaxed);
                }
                self.turnstile.owner.store(w, Ordering::Relaxed);
                wake = w;
            } else {
                self.turnstile
                    .owner
                    .store(core::ptr::null_mut(), Ordering::Relaxed);
            }

            // The old owner no longer inherits from this turnstile; the
            // new owner inherits whatever waiters are left.
            let remaining = max_waiter_prio(&t.waiters);
            unsafe {
                (*cur).eprio.store((*cur).base_prio, Ordering::Relaxed);
                if !wake.is_null() {
                    let base = (*wake).base_prio;
                    (*wake).eprio.store(base.max(remaining), Ordering::Relaxed);
                }
            }
        }

        if !wake.is_null() {
            unsafe { sched::wake_after_handoff(wake) };
        }
        irq_restore(flags);
    }

    /// Number of times a task had to block on this mutex (test/debug).
    pub fn blocked_count(&self) -> u64 {
        let flags = irq_save();
        let t = self.turnstile.inner.lock_raw();
        let n = t.blocked_total;
        drop(t);
        irq_restore(flags);
        n
    }
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.unlock();
    }
}

/// Mutex with a static priority ceiling.
///
/// While held, the owner runs at least at `ceiling`, so a medium-priority
/// task cannot preempt it before a high-priority waiter has blocked (the
/// case plain PI cannot cover). The ceiling must be at least the base
/// priority of every task that can lock the mutex; a violation panics.
///
/// The underlying mutex still performs PI for waiters. Nested-lock
/// restoration remains the existing limitation: unlocking restores the
/// owner to its base priority. Task context only; the ceiling must not be
/// used from interrupt context.
pub struct CeilingMutex<T> {
    inner: Mutex<T>,
    ceiling: u8,
}

pub struct CeilingMutexGuard<'a, T> {
    guard: MutexGuard<'a, T>,
}

impl<T> CeilingMutex<T> {
    pub const fn new(data: T, ceiling: u8) -> Self {
        Self {
            inner: Mutex::new(data),
            ceiling,
        }
    }

    pub fn lock(&self) -> CeilingMutexGuard<'_, T> {
        assert!(
            self.ceiling <= sched::PRIO_MAX,
            "invalid priority ceiling {}",
            self.ceiling
        );
        let cur = current_task();
        unsafe {
            assert!(
                (*cur).base_prio <= self.ceiling,
                "priority ceiling violated: task prio {} > ceiling {}",
                (*cur).base_prio,
                self.ceiling
            );
        }

        let guard = self.inner.lock();
        unsafe {
            let prio = (*cur).eprio.load(Ordering::Relaxed);
            if prio < self.ceiling {
                (*cur).eprio.store(self.ceiling, Ordering::Relaxed);
            }
        }
        CeilingMutexGuard { guard }
    }
}

impl<T> Deref for CeilingMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for CeilingMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}
