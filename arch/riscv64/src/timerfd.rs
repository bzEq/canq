//! Timerfd objects backed by the platform time counter.

use canq_kernel_core::timerfd::TimerFd as TimerState;

use crate::sync::IrqSpinLock;

const MAX_TIMERFDS: usize = 32;
const EBADF: isize = -9;
const EINVAL: isize = -22;

#[derive(Clone, Copy)]
struct TimerFd {
    used: bool,
    state: TimerState,
    nonblock: bool,
    refs: usize,
}

const EMPTY: TimerFd = TimerFd {
    used: false,
    state: TimerState::EMPTY,
    nonblock: false,
    refs: 0,
};

static TIMERFDS: IrqSpinLock<[TimerFd; MAX_TIMERFDS]> = IrqSpinLock::new([EMPTY; MAX_TIMERFDS]);

fn now_ns() -> u64 {
    crate::trap::rdtime().saturating_mul(100)
}

fn errno(error: canq_kernel_core::syscall::Errno) -> isize {
    -(error as isize)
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
                state: TimerState::new(),
                nonblock: false,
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
    let old = table[index]
        .state
        .settime(flags, interval_ns, value_ns, now_ns());
    Ok(old)
}

pub fn gettime(index: usize) -> Result<(u64, u64), isize> {
    let table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return Err(EBADF);
    }
    Ok(table[index].state.gettime(now_ns()))
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    if dst.len() < 8 {
        return Err(EINVAL);
    }
    let mut table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return Err(EBADF);
    }
    table[index].state.read_bytes(now_ns(), dst).map_err(errno)
}

pub fn poll(index: usize) -> (bool, bool) {
    let table = TIMERFDS.lock();
    if index >= MAX_TIMERFDS || !table[index].used {
        return (false, true);
    }
    (table[index].state.ready(now_ns()), false)
}
