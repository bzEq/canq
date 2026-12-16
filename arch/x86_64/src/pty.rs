//! Minimal pseudo-terminal pairs used by terminal emulators.
//!
//! x86 keeps the locked pool, fd-table refcount hooks, scheduler wakeups and
//! signal delivery here; the pair state machine lives in `kernel_core::pty`.

use crate::sync::IrqSpinLock;
use crate::tty::Termios;
use canq_kernel_core::pty::{PtyPool, SlaveReference};
use canq_kernel_core::syscall::Errno;

pub const MAX_PTYS: usize = 16;

static PTYS: IrqSpinLock<PtyPool<MAX_PTYS>> = IrqSpinLock::new(PtyPool::new());

fn error(errno: Errno) -> isize {
    -(errno as isize)
}

pub fn create_master() -> Result<usize, isize> {
    let result = PTYS.lock().create_master();
    if result.is_ok() {
        crate::task::notify();
    }
    result.map_err(error)
}

pub fn open_slave(index: usize) -> Result<(), isize> {
    let pid = crate::task::current_pid();
    let pgid = crate::proc::pgid(pid).max(pid) as u32;
    let result = PTYS
        .lock()
        .open_slave(index, Some(pgid), SlaveReference::PerObject);
    if result.is_ok() {
        crate::task::notify();
    }
    result.map_err(error)
}

pub fn retain_master(index: usize) {
    PTYS.lock().retain_master(index);
}

pub fn retain_slave(index: usize) {
    PTYS.lock().retain_slave(index);
}

pub fn close_master(index: usize) {
    PTYS.lock().close_master(index);
    crate::task::notify();
}

pub fn close_slave(index: usize) {
    PTYS.lock().close_slave(index);
    crate::task::notify();
}

pub fn exists(index: usize) -> bool {
    PTYS.lock().exists(index)
}

pub fn read_master(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let result = PTYS.lock().read_master(index, dst);
    if result.is_ok() {
        crate::task::notify();
    }
    result.map_err(error)
}

pub fn read_slave(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let result = PTYS.lock().read_slave(index, dst);
    if result.is_ok() {
        crate::task::notify();
    }
    result.map_err(error)
}

pub fn write_master(index: usize, src: &[u8]) -> Result<usize, isize> {
    let result = PTYS.lock().write_master(index, src);
    match result {
        Ok((written, signals)) => {
            crate::task::notify();
            let pgid = signals.pgid() as u64;
            for &signal in signals.signals() {
                crate::proc::signal_pgrp(pgid, signal as u64);
            }
            Ok(written)
        }
        Err(errno) => Err(error(errno)),
    }
}

pub fn write_slave(index: usize, src: &[u8]) -> Result<usize, isize> {
    let result = PTYS.lock().write_slave(index, src);
    if result.is_ok() {
        crate::task::notify();
    }
    result.map_err(error)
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
