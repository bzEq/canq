//! Kernel synchronization.
//!
//! `IrqSpinLock` is the low-level primitive. `Mutex` is the Solaris-style
//! turnstile mutex:
//!
//! * a contended locker enqueues itself in the mutex's turnstile (FIFO)
//! * the unlocker pops the first waiter and hands ownership directly to it
//!   (no thundering herd, no lost wakeup)
//! * the woken task re-checks `owner == current` and returns from lock()
//!
//! Solaris allocates turnstiles from a hash table keyed by the object
//! address; this minimal kernel embeds one turnstile per mutex. The
//! owner pointer is also the hook where turnstile-chain priority
//! inheritance will be added.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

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
    owner: *mut Task,
    waiters: LinkedList<WaitAdapter>,
    blocked_total: u64,
}

pub struct Turnstile {
    inner: IrqSpinLock<TurnstileInner>,
}

impl Turnstile {
    pub const fn new() -> Self {
        Self {
            inner: IrqSpinLock::new(TurnstileInner {
                owner: core::ptr::null_mut(),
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
                if t.owner.is_null() {
                    t.owner = cur;
                    true
                } else if woken && t.owner == cur {
                    // Ownership was handed to us by unlock().
                    true
                } else {
                    unsafe {
                        (*cur).state.store(TASK_BLOCKED, Ordering::Relaxed);
                        (*cur).blocks.fetch_add(1, Ordering::Relaxed);
                        t.blocked_total += 1;
                        t.waiters.push_back(UnsafeRef::from_raw(cur));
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
            debug_assert_eq!(t.owner, cur);
            if let Some(w) = t.waiters.pop_front() {
                let w = UnsafeRef::into_raw(w);
                // Direct handoff: the woken task will observe owner == it.
                t.owner = w;
                wake = w;
            } else {
                t.owner = core::ptr::null_mut();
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

