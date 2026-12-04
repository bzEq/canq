use core::fmt::{self, Write};

use crate::sync::IrqSpinLock;

const UART0: usize = 0x1000_0000;
const UART_THR: usize = 0;
const UART_IER: usize = 1;
const UART_FCR: usize = 2;
const UART_LCR: usize = 3;
const UART_LSR: usize = 5;
const LSR_THRE: u8 = 0x20;

static CONSOLE_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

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
