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

static CONSOLE_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static INPUT_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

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

/// Poll the 16550 receive buffer.
pub fn try_read_byte() -> Option<u8> {
    let _guard = INPUT_LOCK.lock();
    unsafe {
        let uart = UART0 as *const u8;
        if uart.add(UART_LSR).read_volatile() & LSR_DR == 0 {
            None
        } else {
            Some(uart.add(UART_RBR).read_volatile())
        }
    }
}

fn echo_byte(byte: u8) {
    let _guard = CONSOLE_LOCK.lock();
    putc(byte);
}

/// Read one canonical input line from the UART.  The kernel does the minimal
/// line discipline the firmware/serial console would otherwise provide:
/// local echo, backspace and Ctrl-D.  IRQs must be enabled by the caller.
pub fn read_line(dst: &mut [u8]) -> usize {
    if dst.is_empty() {
        return 0;
    }
    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    loop {
        let byte = loop {
            if let Some(byte) = try_read_byte() {
                break byte;
            }
            crate::sched::yield_now();
        };
        match byte {
            b'\r' | b'\n' => {
                echo_byte(b'\r');
                echo_byte(b'\n');
                line[len] = b'\n';
                len += 1;
                let n = core::cmp::min(len, dst.len());
                dst[..n].copy_from_slice(&line[..n]);
                return n;
            }
            0x7f | 0x08 => {
                if len != 0 {
                    len -= 1;
                    echo_byte(0x08);
                    echo_byte(b' ');
                    echo_byte(0x08);
                }
            }
            0x04 => {
                if len == 0 {
                    return 0;
                }
                let n = core::cmp::min(len, dst.len());
                dst[..n].copy_from_slice(&line[..n]);
                return n;
            }
            0x03 => {
                echo_byte(b'^');
                echo_byte(b'C');
                echo_byte(b'\r');
                echo_byte(b'\n');
                line[0] = b'\n';
                let n = core::cmp::min(1, dst.len());
                dst[..n].copy_from_slice(&line[..n]);
                return n;
            }
            byte if (0x20..0x7f).contains(&byte) => {
                if len + 1 < LINE_MAX {
                    line[len] = byte;
                    len += 1;
                    echo_byte(byte);
                }
            }
            _ => {}
        }
    }
}

/// Write raw user bytes; newlines are still translated to CRLF.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = CONSOLE_LOCK.lock();
    for &b in bytes {
        if b == b'\n' {
            putc(b'\r');
        }
        putc(b);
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
