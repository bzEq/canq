//! Minimal level-triggered epoll objects.

use crate::mm::AddressSpace;
use crate::sync::IrqSpinLock;

const MAX_EPOLLS: usize = 32;
const MAX_INTERESTS: usize = 256;
const EBADF: isize = -9;
const EEXIST: isize = -17;
const ENOENT: isize = -2;
const ENOSPC: isize = -28;
const EINVAL: isize = -22;

pub const EPOLL_CTL_ADD: u32 = 1;
pub const EPOLL_CTL_DEL: u32 = 2;
pub const EPOLL_CTL_MOD: u32 = 3;

#[derive(Clone, Copy)]
struct Interest {
    used: bool,
    fd: usize,
    events: u32,
    data: u64,
}

const EMPTY_INTEREST: Interest = Interest {
    used: false,
    fd: 0,
    events: 0,
    data: 0,
};

#[derive(Clone, Copy)]
struct Epoll {
    used: bool,
    refs: usize,
    interests: [Interest; MAX_INTERESTS],
}

const EMPTY_EPOLL: Epoll = Epoll {
    used: false,
    refs: 0,
    interests: [EMPTY_INTEREST; MAX_INTERESTS],
};

static EPOLLS: IrqSpinLock<[Epoll; MAX_EPOLLS]> = IrqSpinLock::new([EMPTY_EPOLL; MAX_EPOLLS]);

pub fn create(_flags: u32) -> Option<usize> {
    let mut table = EPOLLS.lock();
    let mut i = 0;
    while i < MAX_EPOLLS {
        if !table[i].used {
            table[i] = Epoll {
                used: true,
                refs: 1,
                interests: [EMPTY_INTEREST; MAX_INTERESTS],
            };
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn retain(index: usize) {
    let mut table = EPOLLS.lock();
    if index < MAX_EPOLLS && table[index].used {
        table[index].refs += 1;
    }
}

pub fn release(index: usize) {
    let mut table = EPOLLS.lock();
    if index < MAX_EPOLLS && table[index].used {
        table[index].refs = table[index].refs.saturating_sub(1);
        if table[index].refs == 0 {
            table[index] = EMPTY_EPOLL;
        }
    }
}

pub fn ctl(index: usize, op: u32, fd: usize, events: u32, data: u64) -> isize {
    if op == EPOLL_CTL_DEL && (events != 0 || data != 0) {
        // Linux ignores the event argument for DEL.
    }
    let mut table = EPOLLS.lock();
    if index >= MAX_EPOLLS || !table[index].used {
        return EBADF;
    }
    let mut slot = None;
    let mut free = None;
    let mut i = 0;
    while i < MAX_INTERESTS {
        if table[index].interests[i].used && table[index].interests[i].fd == fd {
            slot = Some(i);
            break;
        }
        if !table[index].interests[i].used && free.is_none() {
            free = Some(i);
        }
        i += 1;
    }
    match op {
        EPOLL_CTL_ADD => {
            if slot.is_some() {
                return EEXIST;
            }
            let Some(slot) = free else {
                return ENOSPC;
            };
            table[index].interests[slot] = Interest {
                used: true,
                fd,
                events,
                data,
            };
            0
        }
        EPOLL_CTL_DEL => {
            let Some(slot) = slot else {
                return ENOENT;
            };
            table[index].interests[slot] = EMPTY_INTEREST;
            0
        }
        EPOLL_CTL_MOD => {
            let Some(slot) = slot else {
                return ENOENT;
            };
            table[index].interests[slot].events = events;
            table[index].interests[slot].data = data;
            0
        }
        _ => EINVAL,
    }
}

/// Collect ready events into `out` as 16-byte native `epoll_event` records.
/// Returns the number written.  The epoll lock is dropped before polling so
/// a socket/pipe callback cannot deadlock against `epoll_ctl`.
pub fn scan(
    mm: *mut AddressSpace,
    index: usize,
    out: &mut [u8],
    maxevents: usize,
) -> Result<usize, isize> {
    if maxevents == 0 || out.len() < maxevents * 16 {
        return Err(EINVAL);
    }
    let list;
    let count = MAX_INTERESTS;
    {
        let table = EPOLLS.lock();
        if index >= MAX_EPOLLS || !table[index].used {
            return Err(EBADF);
        }
        list = table[index].interests;
    }
    let mut n = 0usize;
    let mut i = 0;
    while i < count && n < maxevents {
        if list[i].used {
            let revents = unsafe { (*mm).poll_fd(list[i].fd, list[i].events as u16) } as u32;
            if revents != 0 {
                let off = n * 16;
                out[off..off + 4].copy_from_slice(&revents.to_ne_bytes());
                out[off + 4..off + 8].fill(0);
                out[off + 8..off + 16].copy_from_slice(&list[i].data.to_ne_bytes());
                n += 1;
            }
        }
        i += 1;
    }
    Ok(n)
}

pub fn any_ready(mm: *mut AddressSpace, index: usize) -> bool {
    let mut out = [0u8; 16];
    matches!(scan(mm, index, &mut out, 1), Ok(n) if n != 0)
}
