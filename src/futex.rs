//! Futex wait queues.
//!
//! The implementation is intentionally small: a fixed global table keyed by
//! (address space, user address) and a 10 ms polling wake.  Waiters sleep in
//! the timer queue and check the queue/timer/signal/fatal-group state on each
//! tick, which keeps the locking and lost-wakeup reasoning simple.  This is
//! enough for musl mutexes, condition variables and `pthread_join`.

use core::sync::atomic::{AtomicBool, Ordering};

use canq_common::futex::Key;

use crate::sched::{self, current_task, Task};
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
    key: Key,
    /// WAIT_BITSET/WAKE_BITSET selection mask; MATCH_ANY for plain waits.
    bitset: u32,
    task: *mut Task,
    woken: AtomicBool,
}

const EMPTY: Waiter = Waiter {
    used: false,
    key: Key::private(0, 0),
    bitset: 0,
    task: core::ptr::null_mut(),
    woken: AtomicBool::new(false),
};

/// Build the futex identity for `addr`.  Private futexes are keyed by the
/// address space and virtual address; shared futexes use the backing physical
/// page and offset so different mappings of the same page agree.
pub fn key(mm: *mut crate::mm::AddressSpace, addr: usize, shared: bool) -> Result<Key, isize> {
    if addr & 3 != 0 {
        return Err(EINVAL);
    }
    if shared {
        match crate::mm::AddressSpace::user_page_identity(mm, addr) {
            Some((page, off)) => Ok(Key::shared(mm as u64, addr as u64, page, off)),
            None => Err(EFAULT),
        }
    } else {
        Ok(Key::private(mm as u64, addr as u64))
    }
}

static WAITERS: IrqSpinLock<[Waiter; MAX_WAITERS]> = IrqSpinLock::new([EMPTY; MAX_WAITERS]);

fn remove(slot: usize) {
    let mut waiters = WAITERS.lock();
    waiters[slot].used = false;
    waiters[slot].task = core::ptr::null_mut();
    waiters[slot].woken.store(false, Ordering::Release);
}

/// Clear the slot and report whether a waker claimed it first.  The capture
/// and the clear happen under one lock, so a wake that races a timeout is
/// either fully observed here or cannot happen afterwards.
fn remove_checked(slot: usize) -> bool {
    let mut waiters = WAITERS.lock();
    let woken = waiters[slot].woken.load(Ordering::Acquire);
    waiters[slot].used = false;
    waiters[slot].task = core::ptr::null_mut();
    waiters[slot].woken.store(false, Ordering::Release);
    woken
}

/// Complete a wait after the waiter has been woken.  `WAIT_REQUEUE_PI`
/// waiters consume the PI target installed by `CMP_REQUEUE_PI` and acquire
/// the mutex before returning.
fn finish_wake(task: *mut Task, requeue_pi: bool) -> isize {
    if requeue_pi {
        if let Some((target, shared)) = take_requeue(task) {
            return lock_pi(target, false, None, shared);
        }
    }
    0
}

fn read_u32(addr: usize) -> Result<u32, isize> {
    let mut raw = [0u8; 4];
    crate::user::copy_from_user(addr, &mut raw)?;
    Ok(u32::from_ne_bytes(raw))
}

const REQUEUE_SHARED: usize = 1;

fn set_requeue(task: *mut Task, addr: usize, shared: bool) {
    unsafe {
        (*task)
            .futex_requeue
            .store(addr | shared as usize, Ordering::Release);
    }
}

fn clear_requeue(task: *mut Task) {
    unsafe { (*task).futex_requeue.store(0, Ordering::Release) };
}

fn take_requeue(task: *mut Task) -> Option<(usize, bool)> {
    let value = unsafe { (*task).futex_requeue.swap(0, Ordering::AcqRel) };
    if value == 0 {
        None
    } else {
        Some((value & !REQUEUE_SHARED, value & REQUEUE_SHARED != 0))
    }
}

/// Block while `*addr == expected`.  `timeout_ns == None` waits forever.
pub fn wait(
    key: Key,
    addr: usize,
    expected: u32,
    timeout_ns: Option<u64>,
    bitset: u32,
) -> isize {
    wait_impl(key, addr, expected, timeout_ns, bitset, false)
}

/// `FUTEX_WAIT_REQUEUE_PI`: sleep on the condition futex, then acquire the
/// PI mutex installed by a matching `FUTEX_CMP_REQUEUE_PI`.
pub fn wait_requeue_pi(
    key: Key,
    addr: usize,
    expected: u32,
    timeout_ns: Option<u64>,
) -> isize {
    wait_impl(
        key,
        addr,
        expected,
        timeout_ns,
        canq_common::futex::BITSET_MATCH_ANY,
        true,
    )
}

fn wait_impl(
    key: Key,
    addr: usize,
    expected: u32,
    timeout_ns: Option<u64>,
    bitset: u32,
    requeue_pi: bool,
) -> isize {
    let task = current_task();
    if task.is_null() || unsafe { (*task).mm.is_null() } {
        return EFAULT;
    }
    if requeue_pi {
        clear_requeue(task);
    }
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
            key,
            bitset,
            task,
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
            return finish_wake(task, requeue_pi);
        }
        if sched::group_exit_pending(task) || crate::signal::pending_unblocked(task) {
            if remove_checked(slot) {
                return finish_wake(task, requeue_pi);
            }
            if requeue_pi {
                clear_requeue(task);
            }
            return EINTR;
        }
        let step_ms = match deadline {
            Some(deadline) => {
                let now = crate::trap::rdtime();
                if now >= deadline {
                    if remove_checked(slot) {
                        return finish_wake(task, requeue_pi);
                    }
                    if requeue_pi {
                        clear_requeue(task);
                    }
                    return ETIMEDOUT;
                }
                core::cmp::min((deadline - now) / 10_000 + 1, 10)
            }
            None => 10,
        };
        crate::timer::sleep_ms(step_ms);
    }
}

/// `FUTEX_CMP_REQUEUE_PI`: move up to `nr_requeue` waiters from the
/// condition futex onto the PI mutex.  The waiter performs the actual
/// `LOCK_PI` when it runs, which keeps the PI table lock ordering intact.
pub fn cmp_requeue_pi(
    cond_key: Key,
    pi_addr: usize,
    expected: u32,
    nr_requeue: usize,
    shared: bool,
) -> isize {
    if pi_addr & 3 != 0 || nr_requeue == 0 {
        return EINVAL;
    }
    match read_u32(pi_addr) {
        Ok(word) if word == expected => {}
        Ok(_) => return EAGAIN,
        Err(error) => return error,
    }
    let waiters = WAITERS.lock();
    let mut count = 0usize;
    let mut i = 0;
    while i < MAX_WAITERS && count < nr_requeue {
        if waiters[i].used
            && waiters[i].key == cond_key
            && !waiters[i].woken.load(Ordering::Acquire)
        {
            let task = waiters[i].task;
            if !task.is_null() {
                set_requeue(task, pi_addr, shared);
                // Leave `used` set: the waiter clears its own slot once it
                // observes the wake.  Releasing it here would let another
                // waiter claim the slot before the owner notices `woken`.
                waiters[i].woken.store(true, Ordering::Release);
                count += 1;
            }
        }
        i += 1;
    }
    count as isize
}

/// Wake up to `max` waiters for `key` whose bitset intersects `bitset`.
/// Returns the number woken.
pub fn wake(key: Key, max: usize, bitset: u32) -> usize {
    let waiters = WAITERS.lock();
    let mut count = 0;
    let mut i = 0;
    while i < MAX_WAITERS && count < max {
        if waiters[i].used
            && waiters[i].key == key
            && waiters[i].bitset & bitset != 0
            && !waiters[i].woken.load(Ordering::Acquire)
        {
            waiters[i].woken.store(true, Ordering::Release);
            count += 1;
        }
        i += 1;
    }
    count
}

/// Wake waiters for `addr` regardless of whether userland registered the
/// futex as private or shared.  Kernel-initiated wakes (clear_child_tid,
/// robust-list death) do not know the flag the waiter used.
pub fn wake_addr(mm: *mut crate::mm::AddressSpace, addr: usize, max: usize) -> usize {
    let bitset = canq_common::futex::BITSET_MATCH_ANY;
    let mut n = wake(Key::private(mm as u64, addr as u64), max, bitset);
    if n < max {
        if let Ok(key) = key(mm, addr, true) {
            n += wake(key, max - n, bitset);
        }
    }
    n
}

/// Move up to `requeue` waiters from `addr` to `new_addr`, waking up to
/// `wake_max` first.  Matches Linux `FUTEX_REQUEUE`.
pub fn requeue(
    key: Key,
    new_key: Key,
    wake_max: usize,
    requeue: usize,
) -> usize {
    let mut waiters = WAITERS.lock();
    let requeue_end = wake_max.saturating_add(requeue);
    let mut moved = 0;
    let mut i = 0;
    while i < MAX_WAITERS {
        if waiters[i].used
            && waiters[i].key == key
            && !waiters[i].woken.load(Ordering::Acquire)
        {
            if moved < wake_max {
                waiters[i].woken.store(true, Ordering::Release);
                moved += 1;
            } else if moved < requeue_end {
                waiters[i].key = new_key;
                moved += 1;
            } else {
                break;
            }
        }
        i += 1;
    }
    moved
}

/// Boot-time check: the same physical futex page mapped into two address
/// spaces at different virtual addresses must produce one shared key, while
/// the private keys remain per-address-space.
pub fn shared_key_self_test() {
    use crate::paging_core::{PageTable, PteFlags};
    let Some(a) = crate::mm::AddressSpace::new() else {
        return;
    };
    let Some(b) = crate::mm::AddressSpace::new() else {
        unsafe { crate::mm::AddressSpace::destroy(a) };
        return;
    };
    let Some(frame) = crate::frames::alloc_frame() else {
        unsafe {
            crate::mm::AddressSpace::destroy(a);
            crate::mm::AddressSpace::destroy(b);
        }
        return;
    };
    let va_a = crate::mm::USER_BASE + 0x1000;
    let va_b = crate::mm::USER_BASE + 0x2000;
    let mut mem = crate::paging::KernelMem;
    let pt_a = PageTable::from_root(unsafe { (*a).root() });
    let pt_b = PageTable::from_root(unsafe { (*b).root() });
    pt_a.map(&mut mem, va_a, frame.address(), PteFlags::user_rw())
        .expect("futex key self-test: map a");
    pt_b.map(&mut mem, va_b, frame.address(), PteFlags::user_rw())
        .expect("futex key self-test: map b");

    let shared_a = key(a, va_a, true).expect("shared key a");
    let shared_b = key(b, va_b, true).expect("shared key b");
    assert!(
        shared_a == shared_b,
        "shared futex key differs across mappings"
    );
    let private_a = key(a, va_a, false).expect("private key a");
    let private_b = key(b, va_b, false).expect("private key b");
    assert!(
        private_a != private_b,
        "private futex key ignores the address space"
    );

    // The shared frame belongs to one mapping only; remove b's alias before
    // destroying both so the frame is freed exactly once.
    let _ = pt_b.unmap(&mut mem, va_b);
    unsafe {
        crate::mm::AddressSpace::destroy(a);
        crate::mm::AddressSpace::destroy(b);
    }
    crate::println!("[futex] shared key self-test ok");
}

// ---- priority-inheritance futexes ------------------------------------------

use crate::sync::Turnstile;

use canq_common::futex::{
    OWNER_DIED as FUTEX_OWNER_DIED, TID_MASK, WAITERS as FUTEX_WAITERS,
};

/// PI futex entries.  Keep this aligned with the x86 table size; the
/// turnstile owns the waiters, so the cap only limits distinct futexes.
const MAX_PI_STATES: usize = 512;
const EDEADLK: isize = -35;
const EPERM: isize = -1;
const EOWNERDEAD: isize = -130;

struct PiState {
    used: bool,
    key: Key,
    /// Last virtual address used by the owner (or the creator) to access the
    /// word.  Shared futexes can be mapped at different VAs in each process.
    va: usize,
    owner_tid: u32,
    turnstile: Turnstile,
}

impl PiState {
    const fn new() -> Self {
        Self {
            used: false,
            key: Key::private(0, 0),
            va: 0,
            owner_tid: 0,
            turnstile: Turnstile::new(),
        }
    }

    /// Replace the owner and transfer the table's reference.  Called under
    /// the PI table lock.
    fn set_owner(&mut self, owner: *mut crate::sched::Task) {
        let old = self.turnstile.owner_ptr();
        if old == owner {
            return;
        }
        if !owner.is_null() {
            crate::sched::task_retain(owner);
        }
        self.turnstile.set_owner_ptr(owner);
        if !old.is_null() {
            crate::sched::task_release(old);
        }
    }
}

static PI: IrqSpinLock<[PiState; MAX_PI_STATES]> =
    IrqSpinLock::new([const { PiState::new() }; MAX_PI_STATES]);

fn find_state(table: &[PiState; MAX_PI_STATES], key: Key) -> Option<usize> {
    let mut i = 0;
    while i < MAX_PI_STATES {
        if table[i].used && table[i].key == key {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn owner_task(
    tid: u32,
    mm: *mut crate::mm::AddressSpace,
    key: Key,
) -> *mut crate::sched::Task {
    if tid == 0 {
        return core::ptr::null_mut();
    }
    let task = crate::sched::find_task(tid);
    if task.is_null() {
        return core::ptr::null_mut();
    }
    // Private futexes are confined to one address space.  Shared futexes may
    // be owned by a task in another address space that maps the same page.
    if !key.const_shared() && unsafe { (*task).mm } != mm {
        core::ptr::null_mut()
    } else {
        task
    }
}

fn get_or_create(
    table: &mut [PiState; MAX_PI_STATES],
    key: Key,
    va: usize,
    owner: *mut crate::sched::Task,
    owner_tid: u32,
    update_va: bool,
) -> Result<usize, isize> {
    if let Some(index) = find_state(table, key) {
        if update_va {
            table[index].va = va;
        }
        table[index].owner_tid = owner_tid;
        table[index].set_owner(owner);
        return Ok(index);
    }
    let mut index = 0;
    while index < MAX_PI_STATES && table[index].used {
        index += 1;
    }
    if index == MAX_PI_STATES {
        index = MAX_PI_STATES;
        let mut i = 0;
        while i < MAX_PI_STATES {
            if table[i].turnstile.waiter_count() == 0 {
                index = i;
                break;
            }
            i += 1;
        }
        if index == MAX_PI_STATES {
            return Err(ENOMEM);
        }
    }
    table[index].set_owner(core::ptr::null_mut());
    table[index] = PiState {
        used: true,
        key,
        va,
        owner_tid,
        turnstile: Turnstile::new(),
    };
    table[index].set_owner(owner);
    Ok(index)
}

/// Record an uncontended PI owner so task exit can publish OWNER_DIED.
fn record_owner(key: Key, va: usize, task: *mut crate::sched::Task, tid: u32) {
    let mut table = PI.lock();
    let _ = get_or_create(&mut table, key, va, task, tid, true);
}

fn clear_waiters_bit(addr: usize) {
    if let Ok(word) = crate::user::copy_u32_from_user(addr) {
        if word & FUTEX_WAITERS != 0 && word & TID_MASK != 0 {
            let _ = crate::user::user_cmpxchg_u32(addr, word, word & !FUTEX_WAITERS);
        }
    }
}

/// Abort our own PI wait.  Returns 0 when ownership was handed to us while
/// the timeout/signal path was racing with `FUTEX_UNLOCK_PI`.
fn abort_wait(addr: usize, tid: u32, key: Key) -> isize {
    let task = current_task();
    let table = PI.lock();
    if let Ok(word) = crate::user::copy_u32_from_user(addr) {
        if word & TID_MASK == tid {
            return if word & FUTEX_OWNER_DIED != 0 {
                EOWNERDEAD
            } else {
                0
            };
        }
    }
    if let Some(index) = find_state(&table, key) {
        let owner = table[index].turnstile.owner_ptr();
        let owner_pin = if owner.is_null() {
            owner
        } else {
            crate::sched::task_retain(owner)
        };
        let removed = table[index].turnstile.remove_waiter(task);
        if removed && table[index].turnstile.waiter_count() == 0 {
            drop(table);
            clear_waiters_bit(addr);
            if !owner_pin.is_null() {
                unsafe { crate::sched::recompute_priority(owner_pin) };
                crate::sched::task_release(owner_pin);
            }
            return EAGAIN;
        }
        if removed {
            drop(table);
            if !owner_pin.is_null() {
                unsafe { crate::sched::recompute_priority(owner_pin) };
                crate::sched::task_release(owner_pin);
            }
            return EAGAIN;
        }
        if !owner_pin.is_null() {
            crate::sched::task_release(owner_pin);
        }
    }
    EAGAIN
}

/// Linux `FUTEX_LOCK_PI` / `FUTEX_TRYLOCK_PI`.
pub fn lock_pi(addr: usize, try_only: bool, timeout_ns: Option<u64>, shared: bool) -> isize {
    let task = current_task();
    if task.is_null() || unsafe { (*task).mm.is_null() } {
        return EFAULT;
    }
    let mm = unsafe { (*task).mm };
    let key = match key(mm, addr, shared) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let tid = unsafe { (*task).id };
    let deadline = timeout_ns.map(|ns| {
        crate::trap::rdtime().saturating_add((ns / 100).max(1))
    });

    loop {
        let word = match crate::user::copy_u32_from_user(addr) {
            Ok(word) => word,
            Err(error) => return error,
        };
        let owner_tid = word & TID_MASK;
        if owner_tid == 0 {
            let new = tid | (word & FUTEX_OWNER_DIED);
            if crate::user::user_cmpxchg_u32(addr, word, new).is_ok_and(|old| old == word) {
                record_owner(key, addr, task, tid);
                return if word & FUTEX_OWNER_DIED != 0 {
                    EOWNERDEAD
                } else {
                    0
                };
            }
            if try_only {
                return EAGAIN;
            }
            continue;
        }
        if owner_tid == tid {
            return EDEADLK;
        }
        let owner = if word & FUTEX_OWNER_DIED != 0 {
            core::ptr::null_mut()
        } else {
            owner_task(owner_tid, mm, key)
        };
        if owner.is_null() {
            // The owner is gone.  Take the lock and leave OWNER_DIED set so
            // the caller observes EOWNERDEAD.
            if crate::user::user_cmpxchg_u32(addr, word, tid | FUTEX_OWNER_DIED)
                .is_ok_and(|old| old == word)
            {
                record_owner(key, addr, task, tid);
                return EOWNERDEAD;
            }
            if try_only {
                return EAGAIN;
            }
            continue;
        }
        if try_only {
            return EAGAIN;
        }

        // Serialize the WAITERS transition and enqueue with UNLOCK_PI.
        let mut table = PI.lock();
        let current = match crate::user::copy_u32_from_user(addr) {
            Ok(word) => word,
            Err(error) => return error,
        };
        if current != word || current & TID_MASK != owner_tid {
            drop(table);
            continue;
        }
        let index = match get_or_create(&mut table, key, addr, owner, owner_tid, false) {
            Ok(index) => index,
            Err(error) => return error,
        };
        let want = word | FUTEX_WAITERS;
        if !crate::user::user_cmpxchg_u32(addr, word, want).is_ok_and(|old| old == word) {
            drop(table);
            continue;
        }
        table[index].turnstile.enqueue_waiter(task);
        drop(table);
        break;
    }

    loop {
        let word = match crate::user::copy_u32_from_user(addr) {
            Ok(word) => word,
            Err(error) => return error,
        };
        if word & TID_MASK == tid {
            return if word & FUTEX_OWNER_DIED != 0 {
                EOWNERDEAD
            } else {
                0
            };
        }
        if crate::signal::interrupted(task) {
            let result = abort_wait(addr, tid, key);
            return if result == 0 {
                0
            } else if result == EOWNERDEAD {
                EOWNERDEAD
            } else {
                EINTR
            };
        }
        if let Some(deadline) = deadline {
            if crate::trap::rdtime() >= deadline {
                let result = abort_wait(addr, tid, key);
                return if result == 0 {
                    0
                } else if result == EOWNERDEAD {
                    EOWNERDEAD
                } else {
                    ETIMEDOUT
                };
            }
        }
        let step = match deadline {
            Some(deadline) => {
                let left = deadline.saturating_sub(crate::trap::rdtime());
                core::cmp::min((left / 10_000).max(1), 10) as usize
            }
            None => 10,
        };
        crate::timer::sleep_ms(step as u64);
    }
}

/// Linux `FUTEX_UNLOCK_PI`.
pub fn unlock_pi(addr: usize, shared: bool) -> isize {
    let task = current_task();
    if task.is_null() || unsafe { (*task).mm.is_null() } {
        return EFAULT;
    }
    let mm = unsafe { (*task).mm };
    let key = match key(mm, addr, shared) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let tid = unsafe { (*task).id };
    let mut table = PI.lock();
    let word = match crate::user::copy_u32_from_user(addr) {
        Ok(word) => word,
        Err(error) => return error,
    };
    if word & TID_MASK != tid {
        return EPERM;
    }
    let index = match find_state(&table, key) {
        Some(index) => index,
        None => {
            drop(table);
            return match crate::user::user_cmpxchg_u32(addr, word, 0) {
                Ok(old) if old == word => 0,
                Ok(_) => EAGAIN,
                Err(error) => error,
            };
        }
    };
    table[index].va = addr;
    if table[index].turnstile.waiter_count() == 0 {
        // No waiter to hand off.  Clear the cached owner together with the
        // user word and release the table slot.
        let result = match crate::user::user_cmpxchg_u32(addr, word, 0) {
            Ok(old) if old == word => {
                table[index].owner_tid = 0;
                table[index].set_owner(core::ptr::null_mut());
                table[index].used = false;
                0
            }
            Ok(_) => EAGAIN,
            Err(error) => error,
        };
        drop(table);
        return result;
    }
    let Some(next) = table[index].turnstile.take_highest_waiter() else {
        return EAGAIN;
    };
    let remaining = table[index].turnstile.waiter_count() != 0;
    let next_tid = unsafe { (*next).id };
    let newword = next_tid | if remaining { FUTEX_WAITERS } else { 0 };
    if !crate::user::user_cmpxchg_u32(addr, word, newword).is_ok_and(|old| old == word) {
        table[index].turnstile.enqueue_waiter(next);
        return EAGAIN;
    }
    table[index].owner_tid = next_tid;
    table[index].va = addr;
    table[index].set_owner(next);
    let next_pin = crate::sched::task_retain(next);
    if !remaining {
        // Keep the state addressable in case the next owner fast-unlocks.
        table[index].owner_tid = next_tid;
    }
    drop(table);
    unsafe {
        crate::sched::recompute_priority(task);
        crate::sched::recompute_priority(next_pin);
        crate::sched::wake_after_handoff(next_pin);
    }
    crate::sched::task_release(next_pin);
    0
}

/// Highest waiter priority donated to `task` through a PI futex.  Called by
/// `sched::recompute_priority` with IRQs disabled.
pub fn max_waiter_prio(task: *mut crate::sched::Task) -> u8 {
    let table = PI.lock_raw();
    let mut best = 0u8;
    let mut i = 0;
    while i < MAX_PI_STATES {
        if table[i].used && table[i].turnstile.owner_ptr() == task {
            let prio = table[i].turnstile.max_waiter_prio();
            if prio > best {
                best = prio;
            }
        }
        i += 1;
    }
    best
}

/// True when the current address space has a PI state for this futex.
/// Robust-list death must leave PI entries to `task_exit`, which performs
/// the ownership handoff under the PI lock.
pub fn has_pi(mm: *mut crate::mm::AddressSpace, addr: usize) -> bool {
    let table = PI.lock();
    if find_state(&table, Key::private(mm as u64, addr as u64)).is_some() {
        return true;
    }
    if let Ok(shared) = key(mm, addr, true) {
        return find_state(&table, shared).is_some();
    }
    false
}

/// Clean up a task that is exiting: remove it from any PI wait queue and
/// transfer or mark dead every PI futex it owns.
pub fn task_exit(task: *mut crate::sched::Task) {
    let tid = unsafe { (*task).id };
    let mut owners = [core::ptr::null_mut::<crate::sched::Task>(); MAX_PI_STATES];
    let mut owner_count = 0usize;
    let mut table = PI.lock();
    let mut i = 0;
    while i < MAX_PI_STATES {
        if table[i].used {
            let removed = table[i].turnstile.remove_waiter(task);
            if removed && table[i].turnstile.waiter_count() == 0 {
                let addr = table[i].va;
                if let Ok(word) = crate::user::copy_u32_from_user(addr) {
                    if word & FUTEX_WAITERS != 0 && word & TID_MASK != 0 {
                        let _ = crate::user::user_cmpxchg_u32(
                            addr,
                            word,
                            word & !FUTEX_WAITERS,
                        );
                    }
                }
            }
            if removed {
                let owner = table[i].turnstile.owner_ptr();
                if !owner.is_null()
                    && owner != task
                    && !owners[..owner_count].contains(&owner)
                    && owner_count < MAX_PI_STATES
                {
                    owners[owner_count] = crate::sched::task_retain(owner);
                    owner_count += 1;
                }
            }
            if table[i].turnstile.owner_ptr() == task {
                let addr = table[i].va;
                let word = crate::user::copy_u32_from_user(addr).unwrap_or(0);
                if word & TID_MASK == tid {
                    if let Some(next) = table[i].turnstile.take_highest_waiter() {
                        let remaining = table[i].turnstile.waiter_count() != 0;
                        let next_tid = unsafe { (*next).id };
                        let newword = next_tid
                            | FUTEX_OWNER_DIED
                            | if remaining { FUTEX_WAITERS } else { 0 };
                        let _ = crate::user::user_cmpxchg_u32(addr, word, newword);
                        table[i].owner_tid = next_tid;
                        table[i].set_owner(next);
                        if !owners[..owner_count].contains(&next)
                            && owner_count < MAX_PI_STATES
                        {
                            owners[owner_count] = crate::sched::task_retain(next);
                            owner_count += 1;
                        }
                        unsafe { crate::sched::wake_after_handoff(next) };
                    } else {
                        let _ = crate::user::user_cmpxchg_u32(addr, word, FUTEX_OWNER_DIED);
                        table[i].owner_tid = 0;
                        table[i].set_owner(core::ptr::null_mut());
                        table[i].used = false;
                    }
                } else if let Some(next) = table[i].turnstile.take_highest_waiter() {
                    // The word is not accessible through the owner's last
                    // mapping (for example a shared futex whose owner mapping
                    // was torn down).  Hand the turnstile to the next waiter;
                    // its LOCK_PI retry repairs OWNER_DIED in its own mapping.
                    let next_tid = unsafe { (*next).id };
                    table[i].owner_tid = next_tid;
                    table[i].set_owner(next);
                    if !owners[..owner_count].contains(&next)
                        && owner_count < MAX_PI_STATES
                    {
                        owners[owner_count] = crate::sched::task_retain(next);
                        owner_count += 1;
                    }
                    unsafe { crate::sched::wake_after_handoff(next) };
                } else {
                    table[i].owner_tid = 0;
                    table[i].set_owner(core::ptr::null_mut());
                    table[i].used = false;
                }
            }
        }
        i += 1;
    }
    drop(table);
    let mut i = 0;
    while i < owner_count {
        unsafe { crate::sched::recompute_priority(owners[i]) };
        crate::sched::task_release(owners[i]);
        i += 1;
    }
}
