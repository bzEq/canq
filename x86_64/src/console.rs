//! COM1 serial console.

use core::fmt::{self, Write};

use crate::cpu::{inb, outb};
use crate::sync::IrqSpinLock;

static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

const COM1: u16 = 0x3f8;

/// Writer used while `LOCK` is already held.
struct LockedSerial;

impl Write for LockedSerial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            putc_raw(byte);
        }
        Ok(())
    }
}

pub fn init() {
    unsafe {
        outb(COM1 + 1, 0x00); // disable UART interrupts
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1 + 0, 0x01); // 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xc7); // FIFO enable/clear
        outb(COM1 + 4, 0x0b); // DTR/RTS/OUT2
    }
}

/// Write one byte while the console lock is already held.
fn putc_raw(byte: u8) {
    unsafe {
        while inb(COM1 + 5) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        if byte == b'\n' {
            outb(COM1, b'\r');
        }
        outb(COM1, byte);
    }
}

pub fn _print(args: fmt::Arguments<'_>) {
    let _guard = LOCK.lock();
    let _ = LockedSerial.write_fmt(args);
}

/// Write one complete line atomically.  `println!` must not call `_print`
/// twice, or another CPU can interleave its own line between the body and
/// the newline.
pub fn _println(args: fmt::Arguments<'_>) {
    let _guard = LOCK.lock();
    let mut serial = LockedSerial;
    let _ = serial.write_fmt(args);
    serial.write_str("\n").unwrap();
}

/// Write raw bytes atomically with respect to other console writers.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = LOCK.lock();
    for &byte in bytes {
        putc_raw(byte);
    }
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
        $crate::console::_println(format_args!($($arg)*))
    };
}
