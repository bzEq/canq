//! Minimal pseudo-terminal pairs used by terminal emulators.
//!
//! RISC-V keeps the locked pool, refcount hooks and signal-wave adapter here;
//! the pair state machine lives in `kernel_core::pty`.

use core::sync::atomic::Ordering;

use crate::sync::IrqSpinLock;
use crate::tty::Termios;
use canq_kernel_core::pty::{PtyPool, SlaveReference};
use canq_kernel_core::syscall::Errno;

pub const MAX_PTYS: usize = 4;

static PTYS: IrqSpinLock<PtyPool<MAX_PTYS>> = IrqSpinLock::new(PtyPool::new());

fn error(errno: Errno) -> isize {
    -(errno as isize)
}

pub fn create_master() -> Result<usize, isize> {
    PTYS.lock().create_master().map_err(error)
}

pub fn open_slave(index: usize) -> Result<(), isize> {
    let task = crate::sched::current_task();
    let fg_pgrp = if task.is_null() {
        None
    } else {
        let tgid = unsafe { (*task).tgid.load(Ordering::Acquire) };
        Some(crate::proc::pgid(tgid))
    };
    PTYS.lock()
        .open_slave(index, fg_pgrp, SlaveReference::PerDescriptor)
        .map_err(error)
}

pub fn retain_master(index: usize) {
    PTYS.lock().retain_master(index);
}

pub fn retain_slave(index: usize) {
    PTYS.lock().retain_slave(index);
}

pub fn close_master(index: usize) {
    PTYS.lock().close_master(index);
}

pub fn close_slave(index: usize) {
    PTYS.lock().close_slave(index);
}

pub fn exists(index: usize) -> bool {
    PTYS.lock().exists(index)
}

pub fn read_master(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    PTYS.lock().read_master(index, dst).map_err(error)
}

pub fn read_slave(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    PTYS.lock().read_slave(index, dst).map_err(error)
}

pub fn write_master(index: usize, src: &[u8]) -> Result<usize, isize> {
    let result = PTYS.lock().write_master(index, src);
    match result {
        Ok((written, signals)) => {
            if signals.pgid() != 0 {
                for &signal in signals.signals() {
                    crate::signal::send_pgrp(signals.pgid(), signal);
                }
            }
            Ok(written)
        }
        Err(errno) => Err(error(errno)),
    }
}

pub fn write_slave(index: usize, src: &[u8]) -> Result<usize, isize> {
    PTYS.lock().write_slave(index, src).map_err(error)
}

pub fn poll_master(index: usize, events: u16) -> u16 {
    PTYS.lock().poll_master(index, events)
}

pub fn poll_slave(index: usize, events: u16) -> u16 {
    PTYS.lock().poll_slave(index, events)
}

pub fn termios(index: usize) -> Termios {
    PTYS.lock().termios(index)
}

pub fn set_packet(index: usize, packet: bool) -> Result<(), isize> {
    PTYS.lock().set_packet(index, packet).map_err(error)
}

pub fn set_termios(index: usize, term: Termios) {
    PTYS.lock().set_termios(index, term);
}

pub fn winsize(index: usize) -> (u16, u16, u16, u16) {
    PTYS.lock().winsize(index)
}

pub fn set_winsize(index: usize, rows: u16, cols: u16, xpix: u16, ypix: u16) {
    PTYS.lock().set_winsize(index, rows, cols, xpix, ypix);
}

pub fn fg_pgrp(index: usize) -> u32 {
    PTYS.lock().fg_pgrp(index)
}

pub fn set_fg_pgrp(index: usize, pgid: u32) {
    PTYS.lock().set_fg_pgrp(index, pgid);
}
