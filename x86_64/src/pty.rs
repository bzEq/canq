//! Minimal pseudo-terminal pairs used by terminal emulators.
//!
//! The pool is sized for terminal-emulator clients: bytes written to one
//! side are queued for the other side, and termios/window-size state is
//! shared per pair.  There is no line discipline beyond byte queues.

use crate::sync::IrqSpinLock;
use crate::tty::{self, Termios};

pub const MAX_PTYS: usize = 16;
const BUF_SIZE: usize = 4096;
const EAGAIN: isize = -11;
const EIO: isize = -5;
const ENOENT: isize = -2;
const EMFILE: isize = -24;

#[derive(Clone, Copy)]
struct Ring {
    data: [u8; BUF_SIZE],
    head: usize,
    len: usize,
}

const EMPTY_RING: Ring = Ring {
    data: [0; BUF_SIZE],
    head: 0,
    len: 0,
};

impl Ring {
    fn ready(&self) -> bool {
        self.len != 0
    }

    fn free(&self) -> usize {
        BUF_SIZE - self.len
    }

    fn write(&mut self, src: &[u8]) -> usize {
        let n = core::cmp::min(src.len(), self.free());
        let mut done = 0;
        while done < n {
            let tail = (self.head + self.len) % BUF_SIZE;
            self.data[tail] = src[done];
            self.len += 1;
            done += 1;
        }
        n
    }

    fn read(&mut self, dst: &mut [u8]) -> usize {
        let n = core::cmp::min(dst.len(), self.len);
        let mut done = 0;
        while done < n {
            dst[done] = self.data[self.head];
            self.head = (self.head + 1) % BUF_SIZE;
            self.len -= 1;
            done += 1;
        }
        n
    }
}

#[derive(Clone, Copy)]
struct Pty {
    used: bool,
    master_refs: usize,
    slave_refs: usize,
    to_slave: Ring,
    to_master: Ring,
    termios: Termios,
    packet: bool,
    rows: u16,
    cols: u16,
    xpix: u16,
    ypix: u16,
    fg_pgrp: u32,
}

const EMPTY_PTY: Pty = Pty {
    used: false,
    master_refs: 0,
    slave_refs: 0,
    to_slave: EMPTY_RING,
    to_master: EMPTY_RING,
    termios: tty::DEFAULT,
    packet: false,
    rows: 24,
    cols: 80,
    xpix: 0,
    ypix: 0,
    fg_pgrp: 0,
};

static PTYS: IrqSpinLock<[Pty; MAX_PTYS]> = IrqSpinLock::new([EMPTY_PTY; MAX_PTYS]);

fn with(index: usize, f: impl FnOnce(&mut Pty) -> Result<usize, isize>) -> Result<usize, isize> {
    let result = {
        let mut table = PTYS.lock();
        let pty = table.get_mut(index).ok_or(EIO)?;
        if !pty.used {
            return Err(EIO);
        }
        f(pty)
    };
    if result.is_ok() {
        crate::task::notify();
    }
    result
}

pub fn create_master() -> Result<usize, isize> {
    let result = {
        let mut table = PTYS.lock();
        let mut result = Err(EMFILE);
        for (index, pty) in table.iter_mut().enumerate() {
            if !pty.used {
                *pty = EMPTY_PTY;
                pty.used = true;
                pty.master_refs = 1;
                result = Ok(index);
                break;
            }
        }
        result
    };
    if result.is_ok() {
        crate::task::notify();
    }
    result
}

pub fn open_slave(index: usize) -> Result<(), isize> {
    {
        let mut table = PTYS.lock();
        let pty = table.get_mut(index).ok_or(ENOENT)?;
        if !pty.used || pty.master_refs == 0 {
            return Err(ENOENT);
        }
        if pty.slave_refs == 0 {
            pty.slave_refs = 1;
        }
        if pty.fg_pgrp == 0 {
            let pid = crate::task::current_pid();
            pty.fg_pgrp = crate::proc::pgid(pid).max(pid) as u32;
        }
    }
    crate::task::notify();
    Ok(())
}

pub fn close_master(index: usize) {
    {
        let mut table = PTYS.lock();
        if let Some(pty) = table.get_mut(index) {
            pty.master_refs = pty.master_refs.saturating_sub(1);
            if pty.master_refs == 0 && pty.slave_refs == 0 {
                *pty = EMPTY_PTY;
            }
        }
    }
    crate::task::notify();
}

pub fn close_slave(index: usize) {
    {
        let mut table = PTYS.lock();
        if let Some(pty) = table.get_mut(index) {
            pty.slave_refs = pty.slave_refs.saturating_sub(1);
            if pty.master_refs == 0 && pty.slave_refs == 0 {
                *pty = EMPTY_PTY;
            }
        }
    }
    crate::task::notify();
}

pub fn read_master(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    with(index, |pty| {
        if dst.is_empty() {
            return Ok(0);
        }
        if pty.to_master.ready() {
            if pty.packet {
                // TIOCPKT mode prefixes every read with a status byte; VTE
                // uses this for flow-control notifications.  We only emit
                // TIOCPKT_DATA (0) because the line discipline is minimal.
                dst[0] = 0;
                return Ok(1 + pty.to_master.read(&mut dst[1..]));
            }
            return Ok(pty.to_master.read(dst));
        }
        if pty.slave_refs == 0 {
            return Ok(0);
        }
        Err(EAGAIN)
    })
}

pub fn read_slave(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    with(index, |pty| {
        if pty.to_slave.ready() {
            return Ok(pty.to_slave.read(dst));
        }
        if pty.master_refs == 0 {
            return Ok(0);
        }
        Err(EAGAIN)
    })
}

pub fn write_master(index: usize, src: &[u8]) -> Result<usize, isize> {
    use canq_common::signal::{SIGINT, SIGQUIT, SIGTSTP};

    let mut pending = [0u32; 4];
    let mut npending = 0usize;
    let mut target = 0u32;
    let result = with(index, |pty| {
        if pty.slave_refs == 0 {
            return Err(EIO);
        }
        let term = pty.termios;
        let isig = term.lflag & tty::ISIG != 0;
        let echo = term.lflag & tty::ECHO != 0;
        let mut done = 0;
        while done < src.len() {
            let byte = src[done];
            let signal = if isig {
                if byte == term.c_cc[tty::VINTR] {
                    Some((SIGINT, b'C'))
                } else if byte == term.c_cc[tty::VQUIT] {
                    Some((SIGQUIT, b'\\'))
                } else if byte == term.c_cc[tty::VSUSP] {
                    Some((SIGTSTP, b'Z'))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((sig, letter)) = signal {
                if pty.fg_pgrp != 0 {
                    target = pty.fg_pgrp;
                    if npending < pending.len() {
                        pending[npending] = sig;
                        npending += 1;
                    }
                }
                if echo {
                    let _ = pty.to_master.write(b"^");
                    let _ = pty.to_master.write(&[letter]);
                    let _ = pty.to_master.write(b"\r\n");
                }
                done += 1;
                continue;
            }
            if pty.to_slave.free() == 0 {
                break;
            }
            let _ = pty.to_slave.write(&[byte]);
            // Minimal line-discipline echo: xterm writes keystrokes to the
            // master and expects the terminal to echo them back.
            if echo {
                if byte == b'\r' || byte == b'\n' {
                    let _ = pty.to_master.write(b"\r\n");
                } else if byte == 0x7f || byte == 0x08 {
                    let _ = pty.to_master.write(b"\x08 \x08");
                } else if byte >= 0x20 || byte == b'\t' {
                    let _ = pty.to_master.write(&[byte]);
                }
            }
            done += 1;
        }
        if done == 0 {
            Err(EAGAIN)
        } else {
            Ok(done)
        }
    });
    for &sig in &pending[..npending] {
        crate::proc::signal_pgrp(target as u64, sig as u64);
    }
    result
}

pub fn write_slave(index: usize, src: &[u8]) -> Result<usize, isize> {
    with(index, |pty| {
        if pty.master_refs == 0 {
            return Err(EIO);
        }
        if pty.termios.oflag & (tty::OPOST | tty::ONLCR) == (tty::OPOST | tty::ONLCR) {
            // Output post-processing: terminals expect NL to arrive as CR-NL,
            // otherwise every new line keeps the previous column.
            let mut done = 0;
            while done < src.len() {
                let byte = src[done];
                if byte == b'\n' {
                    if pty.to_master.free() < 2 {
                        break;
                    }
                    pty.to_master.write(b"\r\n");
                } else {
                    if pty.to_master.free() < 1 {
                        break;
                    }
                    pty.to_master.write(&[byte]);
                }
                done += 1;
            }
            return if done == 0 { Err(EAGAIN) } else { Ok(done) };
        }
        let n = pty.to_master.write(src);
        if n == 0 {
            Err(EAGAIN)
        } else {
            Ok(n)
        }
    })
}

pub fn poll_master(index: usize, events: u16) -> u16 {
    const POLLIN: u16 = canq_common::poll::POLLIN;
    const POLLOUT: u16 = canq_common::poll::POLLOUT;
    const POLLERR: u16 = canq_common::poll::POLLERR;
    const POLLHUP: u16 = canq_common::poll::POLLHUP;
    let table = PTYS.lock();
    let Some(pty) = table.get(index) else {
        return POLLERR;
    };
    if !pty.used {
        return POLLERR;
    }
    let mut revents = 0;
    if pty.to_master.ready() || pty.slave_refs == 0 {
        revents |= POLLIN | POLLHUP;
    }
    if pty.to_slave.free() != 0 && pty.slave_refs != 0 {
        revents |= POLLOUT;
    }
    if pty.master_refs == 0 {
        revents |= POLLHUP;
    }
    revents & (events | POLLERR | POLLHUP)
}

pub fn poll_slave(index: usize, events: u16) -> u16 {
    const POLLIN: u16 = canq_common::poll::POLLIN;
    const POLLOUT: u16 = canq_common::poll::POLLOUT;
    const POLLERR: u16 = canq_common::poll::POLLERR;
    const POLLHUP: u16 = canq_common::poll::POLLHUP;
    let table = PTYS.lock();
    let Some(pty) = table.get(index) else {
        return POLLERR;
    };
    if !pty.used {
        return POLLERR;
    }
    let mut revents = 0;
    if pty.to_slave.ready() || pty.master_refs == 0 {
        revents |= POLLIN | POLLHUP;
    }
    if pty.to_master.free() != 0 && pty.master_refs != 0 {
        revents |= POLLOUT;
    }
    if pty.slave_refs == 0 {
        revents |= POLLHUP;
    }
    revents & (events | POLLERR | POLLHUP)
}

pub fn termios(index: usize) -> Termios {
    let table = PTYS.lock();
    table.get(index).map_or(tty::DEFAULT, |pty| pty.termios)
}

pub fn set_packet(index: usize, packet: bool) -> Result<(), isize> {
    let mut table = PTYS.lock();
    let pty = table.get_mut(index).ok_or(ENOENT)?;
    if !pty.used {
        return Err(ENOENT);
    }
    pty.packet = packet;
    Ok(())
}

pub fn set_termios(index: usize, term: Termios) {
    let mut table = PTYS.lock();
    if let Some(pty) = table.get_mut(index) {
        if pty.used {
            pty.termios = term;
        }
    }
}

pub fn winsize(index: usize) -> (u16, u16, u16, u16) {
    let table = PTYS.lock();
    table.get(index).map_or((24, 80, 0, 0), |pty| {
        (pty.rows, pty.cols, pty.xpix, pty.ypix)
    })
}

pub fn set_winsize(index: usize, rows: u16, cols: u16, xpix: u16, ypix: u16) {
    let mut table = PTYS.lock();
    if let Some(pty) = table.get_mut(index) {
        if pty.used {
            pty.rows = rows;
            pty.cols = cols;
            pty.xpix = xpix;
            pty.ypix = ypix;
        }
    }
}

pub fn fg_pgrp(index: usize) -> u32 {
    let table = PTYS.lock();
    table.get(index).map_or(0, |pty| pty.fg_pgrp)
}

pub fn set_fg_pgrp(index: usize, pgid: u32) {
    let mut table = PTYS.lock();
    if let Some(pty) = table.get_mut(index) {
        if pty.used {
            pty.fg_pgrp = pgid;
        }
    }
}
