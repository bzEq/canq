//! Minimal level-triggered epoll objects.

use canq_kernel_core::epoll::EpollInterests;

use crate::mm::AddressSpace;
use crate::sync::IrqSpinLock;

const MAX_EPOLLS: usize = 32;
const MAX_INTERESTS: usize = 256;
const EBADF: isize = -9;
const EINVAL: isize = -22;

#[derive(Clone, Copy)]
struct Epoll {
    used: bool,
    refs: usize,
    interests: EpollInterests<MAX_INTERESTS>,
}

const EMPTY_EPOLL: Epoll = Epoll {
    used: false,
    refs: 0,
    interests: EpollInterests::new(),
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
                interests: EpollInterests::new(),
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
    let mut table = EPOLLS.lock();
    if index >= MAX_EPOLLS || !table[index].used {
        return EBADF;
    }
    match table[index].interests.ctl(op, fd, events, data) {
        Ok(()) => 0,
        Err(error) => -(error as isize),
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
    {
        let table = EPOLLS.lock();
        if index >= MAX_EPOLLS || !table[index].used {
            return Err(EBADF);
        }
        list = table[index].interests;
    }
    let mut n = 0usize;
    let mut i = 0;
    let entries = list.entries();
    while i < MAX_INTERESTS && n < maxevents {
        let entry = entries[i];
        if entry.used {
            let revents = unsafe { (*mm).poll_fd(entry.fd, entry.events as u16) } as u32;
            if revents != 0 {
                let off = n * 16;
                out[off..off + 4].copy_from_slice(&revents.to_ne_bytes());
                out[off + 4..off + 8].fill(0);
                out[off + 8..off + 16].copy_from_slice(&entry.data.to_ne_bytes());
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
