use core::fmt::{self, Write};

use crate::sync::IrqSpinLock;

#[cfg(not(rp2350))]
const UART0: usize = 0x1000_0000;
#[cfg(rp2350)]
const UART0: usize = 0x4007_0000;

// QEMU virt: classic 16550-style byte registers.
#[cfg(not(rp2350))]
const UART_THR: usize = 0;
#[cfg(not(rp2350))]
const UART_IER: usize = 1;
#[cfg(not(rp2350))]
const UART_FCR: usize = 2;
#[cfg(not(rp2350))]
const UART_LCR: usize = 3;
#[cfg(not(rp2350))]
const UART_LSR: usize = 5;
#[cfg(not(rp2350))]
const LSR_THRE: u8 = 0x20;

// RP2350: PL011-style 32-bit registers (uart0 at 0x4007_0000).
#[cfg(rp2350)]
const UART_IBRD: usize = 0x24;
#[cfg(rp2350)]
const UART_FBRD: usize = 0x28;
#[cfg(rp2350)]
const UART_LCR_H: usize = 0x2c;
#[cfg(rp2350)]
const UART_CR: usize = 0x30;
// clk_peri = 12 MHz (XOSC direct, see board.rs); 115200 8N1 needs a
// divisor of 12e6 / (16 * 115200) = 6.5104: IBRD 6, FBRD 33 (= 6.5156,
// -0.08% baud error).
#[cfg(rp2350)]
const IBRD: u32 = 6;
#[cfg(rp2350)]
const FBRD: u32 = 33;

static CONSOLE_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

pub fn init() {
    #[cfg(not(rp2350))]
    unsafe {
        let uart = UART0 as *mut u8;
        uart.add(UART_IER).write_volatile(0);
        uart.add(UART_FCR).write_volatile(0x01); // enable FIFO
        uart.add(UART_LCR).write_volatile(0x03); // 8N1
    }
    #[cfg(rp2350)]
    unsafe {
        // Program the divisors and LCR_H while the UART is disabled
        // (pico-sdk's uart_init uses the same ordering), then enable it
        // with TX and RX on.
        let cr = (UART0 + UART_CR) as *mut u32;
        cr.write_volatile(0);
        ((UART0 + UART_IBRD) as *mut u32).write_volatile(IBRD);
        ((UART0 + UART_FBRD) as *mut u32).write_volatile(FBRD);
        ((UART0 + UART_LCR_H) as *mut u32).write_volatile(0x70); // 8N1, FIFOs on
        cr.write_volatile(0x301); // UARTEN | TXE | RXE
    }
}

fn putc_blocking(c: u8) {
    #[cfg(not(rp2350))]
    unsafe {
        let uart = UART0 as *mut u8;
        while uart.add(UART_LSR).read_volatile() & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        uart.add(UART_THR).write_volatile(c);
    }
    #[cfg(rp2350)]
    crate::uart_rx::tx_putc_blocking(c);
}

fn putc(c: u8) {
    #[cfg(not(rp2350))]
    putc_blocking(c);
    #[cfg(rp2350)]
    crate::uart_rx::tx_putc(c);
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

struct BlockingWriter;

impl Write for BlockingWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                putc_blocking(b'\r');
            }
            putc_blocking(b);
        }
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let _guard = CONSOLE_LOCK.lock();
    let mut w = Writer;
    let _ = w.write_fmt(args);
}

/// Raw console output under the console lock. `\n` is translated to
/// `\r\n`, matching the formatted print path.
pub(crate) fn write_bytes(bytes: &[u8]) {
    let _guard = CONSOLE_LOCK.lock();
    for &b in bytes {
        if b == b'\n' {
            putc(b'\r');
        }
        putc(b);
    }
}

/// Best-effort output for the panic path (no locking, no TX ring).
///
/// Panics disable interrupts, so the TX IRQ cannot drain the ring. The
/// blocking writer emits the panic message directly; queued bytes are
/// abandoned.
pub fn _panic_print(args: fmt::Arguments) {
    let mut w = BlockingWriter;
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
