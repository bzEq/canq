//! Event file descriptors: `eventfd`, `timerfd`, `signalfd` and `inotify`.

use canq_common::signal::{encode_signalfd_siginfo, signalfd_mask, SIGNALFD_SIGINFO_SIZE};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};

pub const MAX_EVENTFDS: usize = 64;
pub const MAX_TIMERFDS: usize = 64;
pub const MAX_SIGNALFDS: usize = 16;
pub const MAX_INOTIFY: usize = 16;
pub const MAX_WATCHES: usize = 64;

pub const EAGAIN: i64 = 11;
pub const EINVAL: i64 = 22;
pub const EBADF: i64 = 9;

const EFD_SEMAPHORE: u32 = 1;

#[derive(Clone, Copy)]
struct SignalFd {
    used: bool,
    /// Signals delivered through this descriptor.
    mask: u64,
}

impl SignalFd {
    const EMPTY: Self = Self {
        used: false,
        mask: 0,
    };
}

#[derive(Clone, Copy)]
struct Inotify {
    used: bool,
    watches: [Watch; MAX_WATCHES],
}

impl Inotify {
    const EMPTY: Self = Self {
        used: false,
        watches: [Watch::EMPTY; MAX_WATCHES],
    };
}

#[derive(Clone, Copy)]
struct Watch {
    used: bool,
    wd: i32,
    mask: u32,
    path: [u8; 256],
    path_len: u16,
}

impl Watch {
    const EMPTY: Self = Self {
        used: false,
        wd: 0,
        mask: 0,
        path: [0; 256],
        path_len: 0,
    };
}
const TFD_TIMER_ABSTIME: u64 = 1;

#[derive(Clone, Copy)]
struct EventFd {
    used: bool,
    counter: u64,
    semaphore: bool,
}

impl EventFd {
    const EMPTY: Self = Self {
        used: false,
        counter: 0,
        semaphore: false,
    };
}

#[derive(Clone, Copy)]
struct TimerFd {
    used: bool,
    next_ns: u64,
    interval_ns: u64,
    /// Whether the current expiry has already poked the poll waiters.
    notified: bool,
}

impl TimerFd {
    const EMPTY: Self = Self {
        used: false,
        next_ns: u64::MAX,
        interval_ns: 0,
        notified: false,
    };
}

static EVENTFDS: SyncUnsafeCell<[EventFd; MAX_EVENTFDS]> =
    SyncUnsafeCell::new([EventFd::EMPTY; MAX_EVENTFDS]);
static TIMERFDS: SyncUnsafeCell<[TimerFd; MAX_TIMERFDS]> =
    SyncUnsafeCell::new([TimerFd::EMPTY; MAX_TIMERFDS]);
static SIGNALFDS: SyncUnsafeCell<[SignalFd; MAX_SIGNALFDS]> =
    SyncUnsafeCell::new([SignalFd::EMPTY; MAX_SIGNALFDS]);
static INOTIFYS: SyncUnsafeCell<[Inotify; MAX_INOTIFY]> =
    SyncUnsafeCell::new([Inotify::EMPTY; MAX_INOTIFY]);
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

fn eventfds() -> &'static mut [EventFd; MAX_EVENTFDS] {
    unsafe { &mut *EVENTFDS.get() }
}

fn timerfds() -> &'static mut [TimerFd; MAX_TIMERFDS] {
    unsafe { &mut *TIMERFDS.get() }
}

fn signalfds() -> &'static mut [SignalFd; MAX_SIGNALFDS] {
    unsafe { &mut *SIGNALFDS.get() }
}

fn inotifys() -> &'static mut [Inotify; MAX_INOTIFY] {
    unsafe { &mut *INOTIFYS.get() }
}

pub fn now_ns() -> u64 {
    crate::apic::pit_ticks().wrapping_mul(10_000_000)
}

pub fn eventfd_create(initval: u32, flags: u32) -> i64 {
    let _guard = LOCK.lock();
    for (index, slot) in eventfds().iter_mut().enumerate() {
        if !slot.used {
            *slot = EventFd {
                used: true,
                counter: initval as u64,
                semaphore: flags & EFD_SEMAPHORE != 0,
            };
            return index as i64;
        }
    }
    -24 // EMFILE
}

pub fn eventfd_read(index: u16) -> i64 {
    let _guard = LOCK.lock();
    let Some(slot) = eventfds().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    if slot.counter == 0 {
        return -EAGAIN;
    }
    let value = if slot.semaphore { 1 } else { slot.counter };
    slot.counter -= value;
    value as i64
}

pub fn eventfd_write(index: u16, value: u64) -> i64 {
    if value == u64::MAX {
        return -EINVAL;
    }
    let _guard = LOCK.lock();
    let Some(slot) = eventfds().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    slot.counter = slot.counter.saturating_add(value);
    drop(_guard);
    crate::task::notify();
    8
}

pub fn eventfd_events(index: u16, requested: u32) -> u32 {
    const POLLIN: u32 = canq_common::poll::POLLIN as u32;
    const POLLOUT: u32 = canq_common::poll::POLLOUT as u32;
    let _guard = LOCK.lock();
    let Some(slot) = eventfds().get(index as usize) else {
        return 0;
    };
    let mut ready = 0;
    if slot.used && slot.counter > 0 && requested & POLLIN != 0 {
        ready |= POLLIN;
    }
    if slot.used && requested & POLLOUT != 0 {
        ready |= POLLOUT;
    }
    ready
}

pub fn eventfd_close(index: u16) {
    let _guard = LOCK.lock();
    if let Some(slot) = eventfds().get_mut(index as usize) {
        *slot = EventFd::EMPTY;
    }
}

pub fn timerfd_create(_clock: i32, _flags: u32) -> i64 {
    let _guard = LOCK.lock();
    for (index, slot) in timerfds().iter_mut().enumerate() {
        if !slot.used {
            *slot = TimerFd {
                used: true,
                ..TimerFd::EMPTY
            };
            return index as i64;
        }
    }
    -24
}

pub fn timerfd_settime(index: u16, flags: u64, interval_ns: u64, value_ns: u64) -> i64 {
    let _guard = LOCK.lock();
    let Some(slot) = timerfds().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    let now = now_ns();
    slot.next_ns = if flags & TFD_TIMER_ABSTIME != 0 {
        value_ns
    } else {
        now.saturating_add(value_ns)
    };
    slot.interval_ns = interval_ns;
    slot.notified = false;
    drop(_guard);
    crate::task::notify();
    0
}

pub fn timerfd_gettime(index: u16, out: &mut [u8; 32]) -> i64 {
    let _guard = LOCK.lock();
    let Some(slot) = timerfds().get(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    let now = now_ns();
    let remaining = slot.next_ns.saturating_sub(now);
    out[0..8].copy_from_slice(&(remaining / 1_000_000_000).to_ne_bytes());
    out[8..16].copy_from_slice(&(remaining % 1_000_000_000).to_ne_bytes());
    out[16..24].copy_from_slice(&(slot.interval_ns / 1_000_000_000).to_ne_bytes());
    out[24..32].copy_from_slice(&(slot.interval_ns % 1_000_000_000).to_ne_bytes());
    0
}

pub fn timerfd_read(index: u16) -> i64 {
    let _guard = LOCK.lock();
    let Some(slot) = timerfds().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    let now = now_ns();
    if now < slot.next_ns {
        return -EAGAIN;
    }
    slot.notified = false;
    if slot.interval_ns == 0 {
        slot.next_ns = u64::MAX;
        return 8;
    }
    let elapsed = now - slot.next_ns;
    let count = elapsed / slot.interval_ns + 1;
    slot.next_ns = slot.next_ns.saturating_add(count * slot.interval_ns);
    count as i64
}

pub fn timerfd_events(index: u16, requested: u32) -> u32 {
    const POLLIN: u32 = canq_common::poll::POLLIN as u32;
    let _guard = LOCK.lock();
    let Some(slot) = timerfds().get(index as usize) else {
        return 0;
    };
    if slot.used && requested & POLLIN != 0 && now_ns() >= slot.next_ns {
        POLLIN
    } else {
        0
    }
}

pub fn timerfd_close(index: u16) {
    let _guard = LOCK.lock();
    if let Some(slot) = timerfds().get_mut(index as usize) {
        *slot = TimerFd::EMPTY;
    }
}

/// Periodic timer hook: wake poll waiters once for each due timerfd.
pub fn timer_tick() {
    let mut due = false;
    {
        let _guard = LOCK.lock();
        let now = now_ns();
        for slot in timerfds().iter_mut() {
            if slot.used
                && !slot.notified
                && slot.next_ns != u64::MAX
                && now >= slot.next_ns
            {
                slot.notified = true;
                due = true;
            }
        }
    }
    if due {
        crate::task::notify();
    }
}

pub fn signalfd_create(mask: u64) -> i64 {
    let _guard = LOCK.lock();
    for (index, slot) in signalfds().iter_mut().enumerate() {
        if !slot.used {
            *slot = SignalFd {
                used: true,
                mask: signalfd_mask(mask),
            };
            return index as i64;
        }
    }
    -24 // EMFILE
}

pub fn signalfd_set_mask(index: u16, mask: u64) -> i64 {
    let _guard = LOCK.lock();
    let table = signalfds();
    if index as usize >= MAX_SIGNALFDS || !table[index as usize].used {
        return -EBADF;
    }
    table[index as usize].mask = signalfd_mask(mask);
    0
}

pub fn signalfd_read(
    index: u16,
    pid: u64,
    tid: u64,
    out: &mut [u8; SIGNALFD_SIGINFO_SIZE],
) -> i64 {
    let mask = {
        let _guard = LOCK.lock();
        let table = signalfds();
        if index as usize >= MAX_SIGNALFDS || !table[index as usize].used {
            return -EBADF;
        }
        table[index as usize].mask
    };
    match crate::proc::take_pending_mask(pid, tid, mask) {
        Some(sig) => {
            *out = encode_signalfd_siginfo(sig as u32, 0, 0);
            SIGNALFD_SIGINFO_SIZE as i64
        }
        None => -EAGAIN,
    }
}

pub fn signalfd_events(index: u16, pid: u64, tid: u64, requested: u32) -> u32 {
    const POLLIN: u32 = canq_common::poll::POLLIN as u32;
    let mask = {
        let _guard = LOCK.lock();
        let table = signalfds();
        if index as usize >= MAX_SIGNALFDS || !table[index as usize].used {
            return 0;
        }
        table[index as usize].mask
    };
    if requested & POLLIN != 0 && crate::proc::pending_mask(pid, tid) & mask != 0 {
        POLLIN
    } else {
        0
    }
}

pub fn signalfd_close(index: u16) {
    let _guard = LOCK.lock();
    let table = signalfds();
    if let Some(slot) = table.get_mut(index as usize) {
        *slot = SignalFd::EMPTY;
    }
}

pub fn inotify_create(flags: u32) -> i64 {
    const IN_NONBLOCK: u32 = 0x800;
    const IN_CLOEXEC: u32 = 0x80000;
    if flags & !(IN_NONBLOCK | IN_CLOEXEC) != 0 {
        return -EINVAL;
    }
    let _guard = LOCK.lock();
    for (index, slot) in inotifys().iter_mut().enumerate() {
        if !slot.used {
            *slot = Inotify::EMPTY;
            slot.used = true;
            return index as i64;
        }
    }
    -24
}

pub fn inotify_add_watch(index: u16, path: &[u8], mask: u32) -> i64 {
    if path.is_empty() || path.len() >= 256 {
        return -EINVAL;
    }
    let _guard = LOCK.lock();
    let Some(slot) = inotifys().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    for watch in slot.watches.iter_mut() {
        if watch.used && watch.path[..watch.path_len as usize] == *path {
            watch.mask = mask;
            return watch.wd as i64;
        }
    }
    for (position, watch) in slot.watches.iter_mut().enumerate() {
        if !watch.used {
            watch.used = true;
            watch.wd = position as i32 + 1;
            watch.mask = mask;
            watch.path[..path.len()].copy_from_slice(path);
            watch.path_len = path.len() as u16;
            return watch.wd as i64;
        }
    }
    -28 // ENOSPC
}

pub fn inotify_rm_watch(index: u16, wd: i32) -> i64 {
    let _guard = LOCK.lock();
    let Some(slot) = inotifys().get_mut(index as usize) else {
        return -EBADF;
    };
    if !slot.used {
        return -EBADF;
    }
    for watch in slot.watches.iter_mut() {
        if watch.used && watch.wd == wd {
            *watch = Watch::EMPTY;
            return 0;
        }
    }
    -EINVAL
}

pub fn inotify_close(index: u16) {
    let _guard = LOCK.lock();
    if let Some(slot) = inotifys().get_mut(index as usize) {
        *slot = Inotify::EMPTY;
    }
}
