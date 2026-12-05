//! Eventfd objects.
//!
//! An eventfd is a 64-bit counter with poll/read/write semantics.  The
//! object table is fixed-size; descriptors hold an index and a reference
//! count so `dup` and `fork` keep the counter alive.

use crate::sync::IrqSpinLock;

const MAX_EVENTFDS: usize = 32;
const EAGAIN: isize = -11;
const EBADF: isize = -9;
const EINVAL: isize = -22;

/// Linux `EFD_SEMAPHORE`; `EFD_CLOEXEC`/`EFD_NONBLOCK` are handled as fd
/// flags by the descriptor layer.
pub const EFD_SEMAPHORE: u32 = 1;

#[derive(Clone, Copy)]
struct EventFd {
    used: bool,
    counter: u64,
    semaphore: bool,
    nonblock: bool,
    refs: usize,
}

const EMPTY: EventFd = EventFd {
    used: false,
    counter: 0,
    semaphore: false,
    nonblock: false,
    refs: 0,
};

static EVENTFDS: IrqSpinLock<[EventFd; MAX_EVENTFDS]> = IrqSpinLock::new([EMPTY; MAX_EVENTFDS]);

pub fn create(init: u32, flags: u32) -> Option<usize> {
    let mut table = EVENTFDS.lock();
    let mut i = 0;
    while i < MAX_EVENTFDS {
        if !table[i].used {
            table[i] = EventFd {
                used: true,
                counter: init as u64,
                semaphore: flags & EFD_SEMAPHORE != 0,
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
    let mut table = EVENTFDS.lock();
    if index < MAX_EVENTFDS && table[index].used {
        table[index].refs += 1;
    }
}

pub fn release(index: usize) {
    let mut table = EVENTFDS.lock();
    if index < MAX_EVENTFDS && table[index].used {
        table[index].refs = table[index].refs.saturating_sub(1);
        if table[index].refs == 0 {
            table[index] = EMPTY;
        }
    }
}

pub fn set_nonblock(index: usize, nonblock: bool) {
    let mut table = EVENTFDS.lock();
    if index < MAX_EVENTFDS && table[index].used {
        table[index].nonblock = nonblock;
    }
}

pub fn nonblock(index: usize) -> bool {
    let table = EVENTFDS.lock();
    index < MAX_EVENTFDS && table[index].used && table[index].nonblock
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    if dst.len() < 8 {
        return Err(EINVAL);
    }
    let mut table = EVENTFDS.lock();
    if index >= MAX_EVENTFDS || !table[index].used {
        return Err(EBADF);
    }
    if table[index].counter == 0 {
        return Err(EAGAIN);
    }
    let value = if table[index].semaphore {
        table[index].counter -= 1;
        1
    } else {
        let value = table[index].counter;
        table[index].counter = 0;
        value
    };
    dst[..8].copy_from_slice(&value.to_ne_bytes());
    Ok(8)
}

pub fn write(index: usize, src: &[u8]) -> Result<usize, isize> {
    if src.len() < 8 {
        return Err(EINVAL);
    }
    let value = u64::from_ne_bytes(src[..8].try_into().unwrap());
    if value == u64::MAX {
        return Err(EINVAL);
    }
    let mut table = EVENTFDS.lock();
    if index >= MAX_EVENTFDS || !table[index].used {
        return Err(EBADF);
    }
    let limit = u64::MAX - 1;
    if value > limit - table[index].counter {
        return Err(EAGAIN);
    }
    table[index].counter += value;
    Ok(8)
}

/// Poll readiness: `true` when a read would make progress.
pub fn poll(index: usize) -> (bool, bool) {
    let table = EVENTFDS.lock();
    if index >= MAX_EVENTFDS || !table[index].used {
        return (false, true);
    }
    (table[index].counter != 0, false)
}

