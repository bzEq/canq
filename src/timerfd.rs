//! Timerfd objects backed by the platform time counter.

use crate::sync::IrqSpinLock;

const MAX_TIMERFDS: usize = 32;
const EAGAIN: isize = -11;
const EBADF: isize = -9;
const EINVAL: isize = -22;

pub const TFD_TIMER_ABSTIME: u32 = 1;
pub const TFD_TIMER_CANCEL_ON_SET: u32 = 2;

#[derive(Clone, Copy)]
struct TimerFd {
    used: bool,
    nonblock: bool,
    interval_ns: u64,
    next_ns: u64,
    armed: bool,
    refs: usize,
}

const EMPTY: TimerFd = TimerFd {
    used: false,
    nonblock: false,
    interval_ns: 0,
    next_ns: 0,
    armed: false,
    refs: 0,
};

static TIMERFDS: IrqSpinLock<[TimerFd; MAX_TIMERFDS]> = IrqSpinLock::new([EMPTY; MAX_TIMERFDS]);

fn now_ns() -> u64 {
    crate::trap::rdtime().saturating_mul(100)
}

pub fn create(clockid: u32, _flags: u32) -> Option<usize> {
    if clockid > 1 {
        return None;
    }
    let mut table = TIMERFDS.lock();
    let mut i = 0;
    while i < MAX_TIMERFDS {
        if !table[i].used {
            table[i] = TimerFd {
                used: true,
                nonblock: false,
                interval_ns: 0,
                next_ns: 0,
                armed: false,
                refs: 1,
            };
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn retain(index: usize) {
    let mut table = TIMERFDS.lock();
    if index < MAX_TIMERFDS && table[index].used {
        table[index].refs += 1;
    }
}

pub fn release(index: usize) {
    let mut table = TIMERFDS.lock();
    if index < MAX_TIMERFDS && table[index].used {
        table[index].refs = table[index].refs.saturating_sub(1);
        if table[index].refs == 0 {
            table[index] = EMPTY;
        }
    }
}

pub fn set_nonblock(index: usize, nonblock: bool) {
    let mut table = TIMERFDS.lock();
    if index < MAX_TIMERFDS && table[index].used {
        table[index].nonblock = nonblock;
    }
}

pub fn nonblock(index: usize) -> bool {
    let table = TIMERFDS.lock();
    index < MAX_TIMERFDS && table[index].used && table[index].nonblock
}

/// Set a relative/absolute timer.  Returns the old interval and remaining
/// value unless `old` is zero.
pub fn settime(
    index: usize,
    flags: u32,
    interval_ns: u64,
    value_ns: u64,
) -> Result<(u64, u64), isize> {
    let mut table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return Err(EBADF);
    }
    let now = now_ns();
    let old = if table[index].armed {
        (
            table[index].interval_ns,
            table[index].next_ns.saturating_sub(now),
        )
    } else {
        (table[index].interval_ns, 0)
    };
    table[index].interval_ns = interval_ns;
    if value_ns == 0 {
        table[index].armed = false;
        table[index].next_ns = 0;
    } else {
        table[index].armed = true;
        table[index].next_ns = if flags & TFD_TIMER_ABSTIME != 0 {
            value_ns
        } else {
            now.saturating_add(value_ns)
        };
    }
    Ok(old)
}

pub fn gettime(index: usize) -> Result<(u64, u64), isize> {
    let table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return Err(EBADF);
    }
    let now = now_ns();
    let remaining = if table[index].armed {
        table[index].next_ns.saturating_sub(now)
    } else {
        0
    };
    Ok((table[index].interval_ns, remaining))
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    if dst.len() < 8 {
        return Err(EINVAL);
    }
    let mut table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return Err(EBADF);
    }
    let now = now_ns();
    if !table[index].armed || now < table[index].next_ns {
        return Err(EAGAIN);
    }
    let expirations = if table[index].interval_ns == 0 {
        table[index].armed = false;
        1
    } else {
        let elapsed = now - table[index].next_ns;
        let count = elapsed / table[index].interval_ns + 1;
        table[index].next_ns = table[index]
            .next_ns
            .saturating_add(count.saturating_mul(table[index].interval_ns));
        count
    };
    dst[..8].copy_from_slice(&expirations.to_ne_bytes());
    Ok(8)
}

pub fn poll(index: usize) -> (bool, bool) {
    let table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return (false, true);
    }
    (
        table[index].armed && now_ns() >= table[index].next_ns,
        false,
    )
}
