//! Eventfd objects.
//!
//! An eventfd is a 64-bit counter with poll/read/write semantics.  The
//! object table is fixed-size; descriptors hold an index and a reference
//! count so `dup` and `fork` keep the counter alive.  The counter state
//! machine itself lives in `canq_kernel_core::eventfd`.

use canq_kernel_core::eventfd::{EventFd as EventState, EFD_SEMAPHORE};

use crate::sync::IrqSpinLock;

const MAX_EVENTFDS: usize = 32;
const EBADF: isize = -9;
const EINVAL: isize = -22;

#[derive(Clone, Copy)]
struct EventFd {
    used: bool,
    state: EventState,
    nonblock: bool,
    refs: usize,
}

const EMPTY: EventFd = EventFd {
    used: false,
    state: EventState::EMPTY,
    nonblock: false,
    refs: 0,
};

static EVENTFDS: IrqSpinLock<[EventFd; MAX_EVENTFDS]> = IrqSpinLock::new([EMPTY; MAX_EVENTFDS]);

fn errno(error: canq_kernel_core::syscall::Errno) -> isize {
    -(error as isize)
}

pub fn create(init: u32, flags: u32) -> Option<usize> {
    let mut table = EVENTFDS.lock();
    let mut i = 0;
    while i < MAX_EVENTFDS {
        if !table[i].used {
            table[i] = EventFd {
                used: true,
                state: EventState::new(init, flags & EFD_SEMAPHORE != 0),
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
    table[index].state.read_bytes(dst).map_err(errno)
}

pub fn write(index: usize, src: &[u8]) -> Result<usize, isize> {
    if src.len() < 8 {
        return Err(EINVAL);
    }
    let mut table = EVENTFDS.lock();
    if index >= MAX_EVENTFDS || !table[index].used {
        return Err(EBADF);
    }
    table[index].state.write_bytes(src).map_err(errno)
}

/// Poll readiness: `true` when a read would make progress.
pub fn poll(index: usize) -> (bool, bool) {
    let table = EVENTFDS.lock();
    if index >= MAX_EVENTFDS || !table[index].used {
        return (false, true);
    }
    (table[index].state.readable(), false)
}
