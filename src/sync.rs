//! Kernel synchronization.
//!
//! `IrqSpinLock` is the low-level primitive. `Mutex` is the Solaris-style
//! turnstile mutex with priority inheritance:
//!
//! * a contended locker enqueues itself in the mutex's turnstile (FIFO
//!   within a priority) and donates its effective priority to the owner
//! * `unlock()` picks the highest-priority waiter and hands ownership
//!   directly to it (no thundering herd, no lost wakeup)
//! * every task tracks the turnstiles it owns; releasing one lock recomputes
//!   the task's effective priority from all remaining held locks, so a
//!   donation for a nested lock is not lost
//!
//! Solaris allocates turnstiles from a hash table keyed by the object
//! address; this minimal kernel embeds one turnstile per mutex and keeps a
//! per-task held-lock list instead.  The owner pointer and `Task::waiting_on`
//! implement the turnstile chain used by `sched::propagate_priority()`.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use canq_common::turnstile::{Turnstile as WaitQueue, WaiterOps};
use intrusive_collections::{intrusive_adapter, LinkedListLink, UnsafeRef};

use crate::cpu::{irq_restore, irq_save, irqs_enabled};
use crate::sched::{self, current_task, Task, TASK_BLOCKED};

pub(crate) struct TaskWaiters;

impl WaiterOps for TaskWaiters {
    type Handle = *mut Task;

    fn next(handle: *mut Task) -> Option<*mut Task> {
        let next = unsafe { (*handle).wait_next };
        (!next.is_null()).then_some(next)
    }

    fn set_next(handle: *mut Task, next: Option<*mut Task>) {
        unsafe {
            (*handle).wait_next = next.unwrap_or(core::ptr::null_mut());
        }
    }

    fn set_waiting(handle: *mut Task, turnstile: *mut ()) {
        unsafe {
            (*handle)
                .waiting_on
                .store(turnstile as *mut Turnstile, Ordering::Relaxed);
        }
    }

    fn priority(handle: *mut Task) -> u8 {
        unsafe { (*handle).eprio() }
    }

    fn ticket(handle: *mut Task) -> u64 {
        unsafe { (*handle).wait_ticket }
    }
}

static WAIT_TICKET: AtomicU64 = AtomicU64::new(1);

/// Allocate a FIFO ticket for a turnstile/semaphore waiter.
pub(crate) fn new_wait_ticket() -> u64 {
    WAIT_TICKET.fetch_add(1, Ordering::AcqRel)
}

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

    /// Address of the protected value.  For checks that need the storage
    /// address without taking the lock; the pointer must not be used to
    /// access the data.
    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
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
    waiters: WaitQueue<TaskWaiters>,
    blocked_total: u64,
}

pub struct Turnstile {
    /// Lock-free readable by the PI chain walk; written under `inner`.
    pub owner: AtomicPtr<Task>,
    /// Minimum effective priority while this turnstile is held.  A plain
    /// mutex uses 0; a priority-ceiling mutex sets this to its ceiling.
    ceiling: u8,
    /// Links this turnstile into the owner task's `owned` list.  A turnstile
    /// is owned by at most one task, so one link is sufficient.
    owner_link: LinkedListLink,
    inner: IrqSpinLock<TurnstileInner>,
}

intrusive_adapter!(pub OwnerAdapter = UnsafeRef<Turnstile>: Turnstile {
    owner_link => LinkedListLink
});

impl Turnstile {
    pub const fn new() -> Self {
        Self::with_ceiling(0)
    }

    pub const fn with_ceiling(ceiling: u8) -> Self {
        assert!(ceiling <= crate::sched::PRIO_MAX);
        Self {
            owner: AtomicPtr::new(core::ptr::null_mut()),
            ceiling,
            owner_link: LinkedListLink::new(),
            inner: IrqSpinLock::new(TurnstileInner {
                waiters: WaitQueue::new(),
                blocked_total: 0,
            }),
        }
    }

    /// Link this turnstile into `owner`'s held list.  Called under `inner`
    /// while `owner` is either running (fast path) or blocked (handoff).
    pub(crate) fn link_owner(&self, owner: *mut Task) {
        assert!(!owner.is_null());
        unsafe {
            (*owner)
                .owned
                .push_back(UnsafeRef::from_raw(self as *const Turnstile as *mut Turnstile));
        }
    }

    /// Remove this turnstile from `owner`'s held list.
    pub(crate) fn unlink_owner(&self, owner: *mut Task) {
        assert!(!owner.is_null());
        unsafe {
            let mut cursor = (*owner)
                .owned
                .cursor_mut_from_ptr(self as *const Turnstile);
            assert!(cursor.remove().is_some(), "turnstile not in owner list");
        }
    }

    /// Priority this turnstile requires while held: its ceiling or the
    /// highest waiter.  The caller must have IRQs disabled.
    pub(crate) fn max_waiter_prio(&self) -> u8 {
        let inner = self.inner.lock_raw();
        inner.waiters.max_priority().max(self.ceiling)
    }

    pub(crate) fn owner_ptr(&self) -> *mut Task {
        self.owner.load(Ordering::Relaxed)
    }

    pub(crate) fn set_owner_ptr(&self, owner: *mut Task) {
        self.owner.store(owner, Ordering::Relaxed);
    }

    /// Enqueue a PI-futex waiter.  Ownership is not linked into the owner's
    /// `Mutex` list; PI futex states are scanned by `recompute_priority`.
    pub(crate) fn enqueue_waiter(&self, task: *mut Task) {
        let mut inner = self.inner.lock_raw();
        unsafe {
            (*task).state.store(TASK_BLOCKED, Ordering::Relaxed);
            (*task).blocks.fetch_add(1, Ordering::Relaxed);
            (*task).wait_ticket = new_wait_ticket();
            inner.blocked_total += 1;
            inner
                .waiters
                .enqueue_at(task, self as *const Turnstile as *mut ());
            let prio = (*task).eprio();
            let owner = self.owner.load(Ordering::Relaxed);
            if !owner.is_null() {
                sched::propagate_priority(owner, prio);
            }
        }
    }

    /// Remove a waiter that timed out or was interrupted.  Returns true when
    /// it was still queued.
    pub(crate) fn remove_waiter(&self, task: *mut Task) -> bool {
        let mut inner = self.inner.lock_raw();
        inner.waiters.remove(task)
    }

    /// Pop the highest-priority waiter and clear its `waiting_on` link.
    pub(crate) fn take_highest_waiter(&self) -> Option<*mut Task> {
        let mut inner = self.inner.lock_raw();
        let task = inner.waiters.best()?;
        if !inner.waiters.remove(task) {
            return None;
        }
        Some(task)
    }

    pub(crate) fn waiter_count(&self) -> usize {
        let inner = self.inner.lock_raw();
        inner.waiters.count()
    }

    pub(crate) fn best_waiter(&self) -> Option<*mut Task> {
        let inner = self.inner.lock_raw();
        inner.waiters.best()
    }
}

impl canq_common::pi::PiQueue for Turnstile {
    type Handle = *mut Task;
    const EMPTY: Self = Self::new();

    fn owner(&self) -> Option<*mut Task> {
        let owner = self.owner_ptr();
        (!owner.is_null()).then_some(owner)
    }

    /// Replace the owner and transfer the table's lifetime reference.
    fn set_owner(&mut self, owner: Option<*mut Task>) {
        let new = owner.unwrap_or(core::ptr::null_mut());
        let old = self.owner_ptr();
        if old == new {
            return;
        }
        if !new.is_null() {
            sched::task_retain(new);
        }
        self.set_owner_ptr(new);
        if !old.is_null() {
            sched::task_release(old);
        }
    }

    fn count(&self) -> usize {
        Turnstile::waiter_count(self)
    }

    fn enqueue(&mut self, handle: *mut Task) {
        Turnstile::enqueue_waiter(self, handle);
    }

    fn remove(&mut self, handle: *mut Task) -> bool {
        Turnstile::remove_waiter(self, handle)
    }

    fn best(&self) -> Option<*mut Task> {
        Turnstile::best_waiter(self)
    }

    fn max_priority(&self) -> u8 {
        Turnstile::max_waiter_prio(self)
    }

    fn reset(&mut self) {
        self.set_owner(None);
        let mut inner = self.inner.lock_raw();
        inner.waiters.reset();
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

impl<T> Mutex<T> {
    pub const fn new(data: T) -> Self {
        Self::with_ceiling(data, 0)
    }

    /// Build a mutex with a priority ceiling.  While held, the owner's
    /// effective priority is at least `ceiling`; a higher waiter still
    /// raises it through ordinary inheritance.
    pub const fn with_ceiling(data: T, ceiling: u8) -> Self {
        Self {
            turnstile: Turnstile::with_ceiling(ceiling),
            data: UnsafeCell::new(data),
        }
    }

    /// Address of the protected value.  For checks that need the storage
    /// address without taking the lock; the pointer must not be used to
    /// access the data.
    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
    }

    /// Initialize a mutex in place and let `init` fill the protected value
    /// directly.  This avoids constructing a large `T` on the kernel stack
    /// and then moving it into the mutex with a memcpy.
    pub unsafe fn init_in_place(dst: *mut Self, init: impl FnOnce(*mut T)) {
        core::ptr::addr_of_mut!((*dst).turnstile).write(Turnstile::new());
        init(core::ptr::addr_of_mut!((*dst).data).cast::<T>());
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        let flags = irq_save();
        let cur = current_task();
        let mut woken = false;
        let mut queued = false;
        let ts = &self.turnstile as *const Turnstile as *mut Turnstile;

        loop {
            let acquired = {
                let mut t = self.turnstile.inner.lock_raw();
                let owner = self.turnstile.owner.load(Ordering::Relaxed);
                if owner.is_null() {
                    assert!(!queued, "woken waiter found an unowned turnstile");
                    self.turnstile.owner.store(cur, Ordering::Relaxed);
                    self.turnstile.link_owner(cur);
                    true
                } else if woken && owner == cur {
                    // Ownership was handed to us by unlock(); the turnstile
                    // is already linked in our held list.
                    true
                } else if owner == cur {
                    panic!("recursive turnstile lock");
                } else {
                    if !queued {
                        unsafe {
                            (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
                            (*cur).blocks.fetch_add(1, Ordering::Relaxed);
                            (*cur).wait_ticket = new_wait_ticket();
                            t.blocked_total += 1;
                            t.waiters.enqueue_at(cur, ts as *mut ());
                            // Priority inheritance: donate our effective
                            // priority to the owner and up its chain.
                            let prio = (*cur).eprio();
                            sched::propagate_priority(owner, prio);
                        }
                        queued = true;
                    }
                    false
                }
            };

            if acquired {
                if self.turnstile.ceiling != 0 {
                    // Holding a ceiling mutex raises the owner even when no
                    // higher-priority waiter is present yet.
                    unsafe { sched::recompute_priority(cur) };
                }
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

            let owner = self.turnstile.owner.load(Ordering::Relaxed);
            assert_eq!(owner, cur, "unlock by a non-owner");

            self.turnstile.unlink_owner(cur);

            if let Some(w) = t.waiters.best() {
                t.waiters.remove(w);
                self.turnstile.owner.store(w, Ordering::Relaxed);
                self.turnstile.link_owner(w);
                wake = w;
            } else {
                self.turnstile
                    .owner
                    .store(core::ptr::null_mut(), Ordering::Relaxed);
            }
        }

        // The old owner may still hold other contended turnstiles, and the
        // new owner may hold some of its own.  Recompute both from their
        // complete held-lock sets instead of resetting to base priority.
        unsafe {
            sched::recompute_priority(cur);
            if !wake.is_null() {
                sched::recompute_priority(wake);
                sched::wake_after_handoff(wake);
            }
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

/// A mutex with a priority ceiling.  The owner runs at least at `ceiling`
/// while holding the lock, so a medium-priority task cannot preempt a
/// low-priority holder and delay a high-priority waiter.  This implements
/// ceiling elevation, not the full immediate-ceiling admission protocol.
pub struct CeilingMutex<T> {
    inner: Mutex<T>,
}

impl<T> CeilingMutex<T> {
    pub const fn new(data: T, ceiling: u8) -> Self {
        Self {
            inner: Mutex::with_ceiling(data, ceiling),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock()
    }

    pub fn blocked_count(&self) -> u64 {
        self.inner.blocked_count()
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
