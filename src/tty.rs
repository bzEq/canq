//! Minimal single-console terminal settings and foreground process group.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::sync::IrqSpinLock;

pub use canq_common::tty::*;

static TTY: IrqSpinLock<Termios> = IrqSpinLock::new(DEFAULT);
static FG_PGRP: AtomicU32 = AtomicU32::new(0);

pub fn termios() -> Termios {
    *TTY.lock()
}

pub fn set_termios(term: Termios) {
    *TTY.lock() = term;
}

pub fn fg_pgrp() -> u32 {
    FG_PGRP.load(Ordering::Acquire)
}

pub fn set_fg_pgrp(pgid: u32) {
    FG_PGRP.store(pgid, Ordering::Release);
}
