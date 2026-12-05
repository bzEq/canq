//! Futex wait queues.
//!
//! The implementation is intentionally small: a fixed global table keyed by
//! (address space, user address) and a 10 ms polling wake.  Waiters sleep in
//! the timer queue and check the queue/timer/signal/fatal-group state on each
//! tick, which keeps the locking and lost-wakeup reasoning simple.  This is
//! enough for musl mutexes, condition variables and `pthread_join`.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sched::{self, current_task};
use crate::sync::IrqSpinLock;

const MAX_WAITERS: usize = 64;
const EAGAIN: isize = -11;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ETIMEDOUT: isize = -110;
const EINTR: isize = -4;

struct Waiter {
    used: bool,
    mm: usize,
    addr: usize,
    woken: AtomicBool,
}

const EMPTY: Waiter = Waiter {
    used: false,
    mm: 0,
    addr: 0,
    woken: AtomicBool::new(false),
};

static WAITERS: IrqSpinLock<[Waiter; MAX_WAITERS]> = IrqSpinLock::new([EMPTY; MAX_WAITERS]);

fn remove(slot: usize) {
    let mut waiters = WAITERS.lock();
    waiters[slot].used = false;
    waiters[slot].woken.store(false, Ordering::Release);
}

fn read_u32(addr: usize) -> Result<u32, isize> {
    let mut raw = [0u8; 4];
    crate::user::copy_from_user(addr, &mut raw)?;
    Ok(u32::from_ne_bytes(raw))
}

/// Block while `*addr == expected`.  `timeout_ns == None` waits forever.
pub fn wait(addr: usize, expected: u32, timeout_ns: Option<u64>) -> isize {
    if addr & 3 != 0 {
        return EINVAL;
    }
    let task = current_task();
    if task.is_null() || unsafe { (*task).mm.is_null() } {
        return EFAULT;
    }
    let mm = unsafe { (*task).mm as usize };
    match read_u32(addr) {
        Ok(value) if value == expected => {}
        Ok(_) => return EAGAIN,
        Err(error) => return error,
    }

    let slot = {
        let mut waiters = WAITERS.lock();
        let mut slot = None;
        let mut i = 0;
        while i < MAX_WAITERS {
            if !waiters[i].used {
                slot = Some(i);
                break;
            }
            i += 1;
        }
        let Some(slot) = slot else {
            return ENOMEM;
        };
        waiters[slot] = Waiter {
            used: true,
            mm,
            addr,
            woken: AtomicBool::new(false),
        };
        // Re-check while the waiter is visible: a waker that changed the
        // value (and found no waiter) before our check must be observed
        // here, and a waker after this point will find this entry.
        match read_u32(addr) {
            Ok(value) if value == expected => {}
            Ok(_) => {
                waiters[slot].used = false;
                return EAGAIN;
            }
            Err(error) => {
                waiters[slot].used = false;
                return error;
            }
        }
        slot
    };

    let deadline = timeout_ns.map(|ns| {
        let ticks = ns / 100;
        crate::trap::rdtime().saturating_add(ticks)
    });
    loop {
        if WAITERS.lock()[slot].woken.load(Ordering::Acquire) {
            remove(slot);
            return 0;
        }
        if sched::group_exit_pending(task) || crate::signal::pending_unblocked(task) {
            remove(slot);
            return EINTR;
        }
        let step_ms = match deadline {
            Some(deadline) => {
                let now = crate::trap::rdtime();
                if now >= deadline {
                    remove(slot);
                    return ETIMEDOUT;
                }
                core::cmp::min((deadline - now) / 10_000 + 1, 10)
            }
            None => 10,
        };
        crate::timer::sleep_ms(step_ms);
    }
}

/// Wake up to `max` waiters at (mm, addr).  Returns the number woken.
pub fn wake(mm: *mut crate::mm::AddressSpace, addr: usize, max: usize) -> usize {
    let key = mm as usize;
    let waiters = WAITERS.lock();
    let mut count = 0;
    let mut i = 0;
    while i < MAX_WAITERS && count < max {
        if waiters[i].used
            && waiters[i].mm == key
            && waiters[i].addr == addr
            && !waiters[i].woken.load(Ordering::Acquire)
        {
            waiters[i].woken.store(true, Ordering::Release);
            count += 1;
        }
        i += 1;
    }
    count
}

/// Move up to `requeue` waiters from `addr` to `new_addr`, waking up to
/// `wake_max` first.  Matches Linux `FUTEX_REQUEUE`.
pub fn requeue(
    mm: *mut crate::mm::AddressSpace,
    addr: usize,
    new_addr: usize,
    wake_max: usize,
    requeue: usize,
) -> usize {
    let key = mm as usize;
    let mut waiters = WAITERS.lock();
    let requeue_end = wake_max.saturating_add(requeue);
    let mut moved = 0;
    let mut i = 0;
    while i < MAX_WAITERS {
        if waiters[i].used
            && waiters[i].mm == key
            && waiters[i].addr == addr
            && !waiters[i].woken.load(Ordering::Acquire)
        {
            if moved < wake_max {
                waiters[i].woken.store(true, Ordering::Release);
                moved += 1;
            } else if moved < requeue_end {
                waiters[i].addr = new_addr;
                moved += 1;
            } else {
                break;
            }
        }
        i += 1;
    }
    moved
}
