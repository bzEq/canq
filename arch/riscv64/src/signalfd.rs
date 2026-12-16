//! Signalfd objects: read pending signals as `signalfd_siginfo` records.

use core::sync::atomic::Ordering;

use canq_kernel_core::signalfd::{encode_signalfd_siginfo, pending_signal, SignalFd, SIGNALFD_SIGINFO_SIZE};

use crate::sched::current_task;
use crate::sync::IrqSpinLock;

const MAX_SIGNALFDS: usize = 16;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EINVAL: isize = -22;

#[derive(Clone, Copy)]
struct SignalFdEntry {
    used: bool,
    state: SignalFd,
    nonblock: bool,
    refs: usize,
}

const EMPTY: SignalFdEntry = SignalFdEntry {
    used: false,
    state: SignalFd::EMPTY,
    nonblock: false,
    refs: 0,
};

static SIGNALFDS: IrqSpinLock<[SignalFdEntry; MAX_SIGNALFDS]> =
    IrqSpinLock::new([EMPTY; MAX_SIGNALFDS]);

pub fn create(mask: u32, _flags: u32) -> Option<usize> {
    let mut table = SIGNALFDS.lock();
    let mut i = 0;
    while i < MAX_SIGNALFDS {
        if !table[i].used {
            table[i] = SignalFdEntry {
                used: true,
                state: SignalFd::new(mask as u64),
                nonblock: false,
                refs: 1,
            };
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn set_mask(index: usize, mask: u32) -> Result<(), isize> {
    let mut table = SIGNALFDS.lock();
    if index >= MAX_SIGNALFDS || !table[index].used {
        return Err(EBADF);
    }
    table[index].state.set_mask(mask as u64);
    Ok(())
}

pub fn retain(index: usize) {
    let mut table = SIGNALFDS.lock();
    if index < MAX_SIGNALFDS && table[index].used {
        table[index].refs += 1;
    }
}

pub fn release(index: usize) {
    let mut table = SIGNALFDS.lock();
    if index < MAX_SIGNALFDS && table[index].used {
        table[index].refs = table[index].refs.saturating_sub(1);
        if table[index].refs == 0 {
            table[index] = EMPTY;
        }
    }
}

pub fn set_nonblock(index: usize, nonblock: bool) {
    let mut table = SIGNALFDS.lock();
    if index < MAX_SIGNALFDS && table[index].used {
        table[index].nonblock = nonblock;
    }
}

pub fn nonblock(index: usize) -> bool {
    let table = SIGNALFDS.lock();
    index < MAX_SIGNALFDS && table[index].used && table[index].nonblock
}

fn pending_signal_for(index: usize) -> Option<u32> {
    let table = SIGNALFDS.lock();
    if index >= MAX_SIGNALFDS || !table[index].used {
        return None;
    }
    let mask = table[index].state.mask();
    let task = current_task();
    if task.is_null() {
        return None;
    }
    pending_signal(mask, unsafe { (*task).pending.load(Ordering::Acquire) } as u64)
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    if dst.len() < SIGNALFD_SIGINFO_SIZE {
        return Err(EINVAL);
    }
    let sig = pending_signal_for(index).ok_or(EAGAIN)?;
    let task = current_task();
    unsafe {
        (*task)
            .pending
            .fetch_and(!(1u32 << (sig - 1)), Ordering::AcqRel);
    }
    // SI_USER with an unknown sender; the shared encoder also fixes the
    // architecture-independent 128-byte field layout.
    dst[..SIGNALFD_SIGINFO_SIZE].copy_from_slice(&encode_signalfd_siginfo(sig, 0, 0));
    Ok(SIGNALFD_SIGINFO_SIZE)
}

pub fn poll(index: usize) -> (bool, bool) {
    let table = SIGNALFDS.lock();
    if index >= MAX_SIGNALFDS || !table[index].used {
        return (false, true);
    }
    drop(table);
    (pending_signal_for(index).is_some(), false)
}
