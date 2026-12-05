use core::fmt::{self, Write};

use crate::sync::IrqSpinLock;

const UART0: usize = 0x1000_0000;
const UART_RBR: usize = 0;
const UART_THR: usize = 0;
const UART_IER: usize = 1;
const UART_FCR: usize = 2;
const UART_LCR: usize = 3;
const UART_LSR: usize = 5;
const LSR_DR: u8 = 0x01;
const LSR_THRE: u8 = 0x20;
const LINE_MAX: usize = 256;
const REPLY_MAX: usize = 64;
const INPUT_MAX: usize = 512;

static CONSOLE_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static INPUT_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

struct ReplyQueue {
    buf: [u8; REPLY_MAX],
    len: usize,
}

static REPLIES: IrqSpinLock<ReplyQueue> = IrqSpinLock::new(ReplyQueue {
    buf: [0; REPLY_MAX],
    len: 0,
});

struct InputQueue {
    buf: [u8; INPUT_MAX],
    head: usize,
    len: usize,
}

static INPUT_QUEUE: IrqSpinLock<InputQueue> = IrqSpinLock::new(InputQueue {
    buf: [0; INPUT_MAX],
    head: 0,
    len: 0,
});

fn queue_input(byte: u8) {
    let mut queue = INPUT_QUEUE.lock();
    if queue.len == INPUT_MAX {
        return;
    }
    let pos = (queue.head + queue.len) % INPUT_MAX;
    queue.buf[pos] = byte;
    queue.len += 1;
}

fn pop_input() -> Option<u8> {
    let mut queue = INPUT_QUEUE.lock();
    if queue.len == 0 {
        return None;
    }
    let byte = queue.buf[queue.head];
    queue.head = (queue.head + 1) % INPUT_MAX;
    queue.len -= 1;
    Some(byte)
}

fn input_pending() -> bool {
    INPUT_QUEUE.lock().len != 0
}

fn queue_reply(bytes: &[u8]) {
    let mut queue = REPLIES.lock();
    let mut i = 0;
    while i < bytes.len() && queue.len < REPLY_MAX {
        let pos = queue.len;
        queue.buf[pos] = bytes[i];
        queue.len += 1;
        i += 1;
    }
}

fn pop_reply() -> Option<u8> {
    let mut queue = REPLIES.lock();
    if queue.len == 0 {
        return None;
    }
    let byte = queue.buf[0];
    let mut i = 1;
    while i < queue.len {
        queue.buf[i - 1] = queue.buf[i];
        i += 1;
    }
    queue.len -= 1;
    Some(byte)
}

pub fn init() {
    unsafe {
        let uart = UART0 as *mut u8;
        uart.add(UART_IER).write_volatile(0);
        uart.add(UART_FCR).write_volatile(0x01); // enable FIFO
        uart.add(UART_LCR).write_volatile(0x03); // 8N1
    }
}

fn putc(c: u8) {
    unsafe {
        let uart = UART0 as *mut u8;
        while uart.add(UART_LSR).read_volatile() & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        uart.add(UART_THR).write_volatile(c);
    }
}

struct Writer;

impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                putc(b'\r');
            }
            putc(b);
        }
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let _guard = CONSOLE_LOCK.lock();
    let mut w = Writer;
    let _ = w.write_fmt(args);
}

fn send_signal(sig: u32) {
    let fg = crate::tty::fg_pgrp();
    if fg == 0 {
        crate::signal::send_current(sig);
    } else {
        crate::signal::send_pgrp(fg, sig);
    }
}

/// Consume all bytes currently in the UART FIFO.  The timer interrupt calls
/// this so Ctrl-C/Ctrl-Z work even when no process is blocked in read(0).
/// The whole drain is serialized: reading a byte and queueing it must not be
/// split across CPUs, otherwise two pollers can enqueue bytes out of order.
pub fn poll_input() {
    let _guard = INPUT_LOCK.lock();
    loop {
        let byte = unsafe {
            let uart = UART0 as *const u8;
            if uart.add(UART_LSR).read_volatile() & LSR_DR == 0 {
                None
            } else {
                Some(uart.add(UART_RBR).read_volatile())
            }
        };
        let Some(byte) = byte else {
            break;
        };
        let term = crate::tty::termios();
        let isig = term.lflag & crate::tty::ISIG != 0;
        if isig && byte == term.c_cc[crate::tty::VINTR] {
            send_signal(crate::signal::SIGINT);
            if term.lflag & crate::tty::ECHO != 0 {
                echo_byte(b'^');
                echo_byte(b'C');
                echo_byte(b'\r');
                echo_byte(b'\n');
            }
            continue;
        }
        if isig && byte == term.c_cc[crate::tty::VQUIT] {
            send_signal(crate::signal::SIGQUIT);
            continue;
        }
        if isig && byte == term.c_cc[crate::tty::VSUSP] {
            send_signal(crate::signal::SIGTSTP);
            if term.lflag & crate::tty::ECHO != 0 {
                echo_byte(b'^');
                echo_byte(b'Z');
                echo_byte(b'\r');
                echo_byte(b'\n');
            }
            continue;
        }
        queue_input(byte);
    }
}

/// Poll the 16550 receive buffer without consuming a byte.
pub fn data_ready() -> bool {
    poll_input();
    if REPLIES.lock().len != 0 || input_pending() {
        return true;
    }
    false
}

/// Poll the 16550 receive buffer.
pub fn try_read_byte() -> Option<u8> {
    poll_input();
    if let Some(byte) = pop_reply() {
        return Some(byte);
    }
    pop_input()
}

fn echo_byte(byte: u8) {
    let _guard = CONSOLE_LOCK.lock();
    putc(byte);
}

/// Read one canonical input line from the UART.  The kernel implements the
/// minimal terminal line discipline BusyBox needs: echo, erase/kill and
/// signal characters.  IRQs must be enabled by the caller.
pub fn read_line(dst: &mut [u8]) -> Result<usize, isize> {
    const EINTR: isize = -4;
    if dst.is_empty() {
        return Ok(0);
    }
    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    loop {
        if crate::signal::pending_unblocked(crate::sched::current_task()) {
            return Err(EINTR);
        }
        let byte = loop {
            if let Some(byte) = try_read_byte() {
                break byte;
            }
            if crate::signal::pending_unblocked(crate::sched::current_task()) {
                return Err(EINTR);
            }
            crate::sched::yield_now();
        };
        let term = crate::tty::termios();
        let isig = term.lflag & crate::tty::ISIG != 0;

        if isig && byte == term.c_cc[crate::tty::VINTR] {
            send_signal(crate::signal::SIGINT);
            echo_byte(b'^');
            echo_byte(b'C');
            echo_byte(b'\r');
            echo_byte(b'\n');
            return Err(EINTR);
        }
        if isig && byte == term.c_cc[crate::tty::VQUIT] {
            send_signal(crate::signal::SIGQUIT);
            return Err(EINTR);
        }
        if isig && byte == term.c_cc[crate::tty::VSUSP] {
            send_signal(crate::signal::SIGTSTP);
            echo_byte(b'^');
            echo_byte(b'Z');
            echo_byte(b'\r');
            echo_byte(b'\n');
            return Err(EINTR);
        }

        if term.lflag & crate::tty::ICANON == 0 {
            let out = if byte == b'\r' && term.iflag & crate::tty::ICRNL != 0 {
                b'\n'
            } else {
                byte
            };
            if term.lflag & crate::tty::ECHO != 0 {
                echo_byte(out);
                if out == b'\n' {
                    echo_byte(b'\r');
                }
            }
            dst[0] = out;
            return Ok(1);
        }

        match byte {
            b'\r' | b'\n' => {
                if term.lflag & crate::tty::ECHO != 0 {
                    echo_byte(b'\r');
                    echo_byte(b'\n');
                }
                line[len] = b'\n';
                len += 1;
                let n = core::cmp::min(len, dst.len());
                dst[..n].copy_from_slice(&line[..n]);
                return Ok(n);
            }
            0x04 if byte == term.c_cc[crate::tty::VEOF] => {
                if len == 0 {
                    return Ok(0);
                }
                let n = core::cmp::min(len, dst.len());
                dst[..n].copy_from_slice(&line[..n]);
                return Ok(n);
            }
            byte if byte == term.c_cc[crate::tty::VERASE] => {
                if len != 0 {
                    len -= 1;
                    if term.lflag & (crate::tty::ECHO | crate::tty::ECHOE) != 0 {
                        echo_byte(0x08);
                        echo_byte(b' ');
                        echo_byte(0x08);
                    }
                }
            }
            byte if byte == term.c_cc[crate::tty::VKILL] => {
                if term.lflag & crate::tty::ECHO != 0 {
                    while len != 0 {
                        len -= 1;
                        echo_byte(0x08);
                        echo_byte(b' ');
                        echo_byte(0x08);
                    }
                } else {
                    len = 0;
                }
            }
            byte if (0x20..0x7f).contains(&byte) => {
                if len + 1 < LINE_MAX {
                    line[len] = byte;
                    len += 1;
                    if term.lflag & crate::tty::ECHO != 0 {
                        echo_byte(byte);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Write raw user bytes; newlines are still translated to CRLF.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = CONSOLE_LOCK.lock();
    let mut i = 0;
    while i < bytes.len() {
        // BusyBox's line editor asks the terminal for its cursor position
        // with ESC[6n.  Hide the query and answer with the top-left position.
        if bytes[i..].starts_with(b"\x1b[6n") {
            queue_reply(b"\x1b[1;1R");
            i += 4;
            continue;
        }
        if bytes[i] == b'\n' {
            putc(b'\r');
        }
        putc(bytes[i]);
        i += 1;
    }
}

/// Best-effort output for the panic path (no locking).
pub fn _panic_print(args: fmt::Arguments) {
    let mut w = Writer;
    let _ = w.write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($($arg:tt)*) => {
        $crate::print!("{}\n", format_args!($($arg)*))
    };
}
