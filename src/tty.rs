//! Minimal single-console terminal settings and foreground process group.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::sync::IrqSpinLock;

pub const NCCS: usize = 19;
pub const VINTR: usize = 0;
pub const VQUIT: usize = 1;
pub const VERASE: usize = 2;
pub const VKILL: usize = 3;
pub const VEOF: usize = 4;
pub const VSUSP: usize = 10;

pub const ICRNL: u32 = 0x100;
pub const IXON: u32 = 0x400;
pub const OPOST: u32 = 0x1;
pub const ONLCR: u32 = 0x4;
pub const CS8: u32 = 0x30;
pub const CREAD: u32 = 0x80;
pub const B38400: u32 = 0x0000_000f;
pub const ISIG: u32 = 0x1;
pub const ICANON: u32 = 0x2;
pub const ECHO: u32 = 0x8;
pub const ECHOE: u32 = 0x10;
pub const ECHOK: u32 = 0x20;
pub const ECHOCTL: u32 = 0x200;
pub const IEXTEN: u32 = 0x8000;

#[derive(Clone, Copy)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; NCCS],
}

pub const DEFAULT: Termios = Termios {
    iflag: ICRNL | IXON,
    oflag: OPOST | ONLCR,
    cflag: CS8 | CREAD | B38400,
    lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | IEXTEN,
    c_line: 0,
    c_cc: [
        3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 22, 23, 24, 0, 0, 0,
    ],
};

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
