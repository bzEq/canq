//! Signalfd objects: read pending signals as `signalfd_siginfo` records.

use core::sync::atomic::Ordering;

use crate::sched::current_task;
use crate::sync::IrqSpinLock;

const MAX_SIGNALFDS: usize = 16;
const EBADF: isize = -9;
const EAGAIN: isize = -11;

#[derive(Clone, Copy)]
struct SignalFd {
    used: bool,
    mask: u32,
    nonblock: bool,
    refs: usize,
}

const EMPTY: SignalFd = SignalFd {
    used: false,
    mask: 0,
    nonblock: false,
    refs: 0,
};

static SIGNALFDS: IrqSpinLock<[SignalFd; MAX_SIGNALFDS]> =
    IrqSpinLock::new([EMPTY; MAX_SIGNALFDS]);

pub fn create(mask: u32, _flags: u32) -> Option<usize> {
    let mut table = SIGNALFDS.lock();
    let mut i = 0;
    while i < MAX_SIGNALFDS {
        if !table[i].used {
            table[i] = SignalFd {
                used: true,
                mask: mask & !((1 << (crate::signal::SIGKILL - 1)) | (1 << (crate::signal::SIGSTOP - 1))),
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
    table[index].mask = mask;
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

fn pending_signal(index: usize) -> Option<u32> {
    let table = SIGNALFDS.lock();
    if index >= MAX_SIGNALFDS || !table[index].used {
        return None;
    }
    let mask = table[index].mask;
    let task = current_task();
    if task.is_null() {
        return None;
    }
    let pending = unsafe { (*task).pending.load(Ordering::Acquire) & mask };
    if pending == 0 {
        None
    } else {
        Some(pending.trailing_zeros() + 1)
    }
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    if dst.len() < 128 {
        return Ok(0);
    }
    let sig = pending_signal(index).ok_or(EAGAIN)?;
    let task = current_task();
    unsafe {
        (*task)
            .pending
            .fetch_and(!(1u32 << (sig - 1)), Ordering::AcqRel);
    }
    dst[..128].fill(0);
    dst[0..4].copy_from_slice(&sig.to_ne_bytes());
    // ssi_code == SI_USER, ssi_pid == 0, ssi_uid == 0.
    dst[8..12].copy_from_slice(&0i32.to_ne_bytes());
    dst[12..16].copy_from_slice(&0u32.to_ne_bytes());
    dst[16..20].copy_from_slice(&0u32.to_ne_bytes());
    Ok(128)
}

pub fn poll(index: usize) -> (bool, bool) {
    let table = SIGNALFDS.lock();
    if index >= MAX_SIGNALFDS || !table[index].used {
        return (false, true);
    }
    drop(table);
    (pending_signal(index).is_some(), false)
}
