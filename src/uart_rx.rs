//! UART0 receive interrupt with an async bottom half.
//!
//! The top half runs in the UART0 IRQ (Hazard3 external source 33), drains
//! the PL011 RX FIFO into a ring buffer, and wakes a static async task. The
//! bottom half echoes received bytes and answers `?` with a status line. This
//! is the first real-device user of the priority executor: the interrupt is
//! the only producer, the bottom half is the only consumer, and the wake
//! crosses from IRQ context into the MED band.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::exec::{self, AsyncTask};
use crate::irq;
use crate::sched::PRIO_MED;
use crate::sync::IrqSpinLock;

const UART0: usize = 0x4007_0000;
const UART_DR: usize = 0x00;
const UART_FR: usize = 0x18;
const UART_CR: usize = 0x30;
const UART_IFLS: usize = 0x34;
const UART_IMSC: usize = 0x38;
const UART_MIS: usize = 0x40;
const UART_ICR: usize = 0x44;

const FR_RXFE: u32 = 1 << 4;
const RXIM: u32 = 1 << 4;
const RTIM: u32 = 1 << 6;
const RXIC: u32 = 1 << 4;
const RTIC: u32 = 1 << 6;

/// RP2350 UART0 interrupt source (intctrl.h).
const UART0_IRQ: usize = 33;

const RX_CAP: usize = 256;

struct Ring {
    buf: [u8; RX_CAP],
    head: usize,
    len: usize,
}

impl Ring {
    const fn new() -> Self {
        Self {
            buf: [0; RX_CAP],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, byte: u8) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        let tail = (self.head + self.len) % self.buf.len();
        self.buf[tail] = byte;
        self.len += 1;
        true
    }

    fn pop(&mut self, out: &mut [u8]) -> usize {
        let n = self.len.min(out.len());
        for slot in &mut out[..n] {
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % self.buf.len();
        }
        self.len -= n;
        n
    }
}

static RX: IrqSpinLock<Ring> = IrqSpinLock::new(Ring::new());
static RX_IRQS: AtomicU32 = AtomicU32::new(0);
static RX_BYTES: AtomicU32 = AtomicU32::new(0);
static RX_DROPS: AtomicU32 = AtomicU32::new(0);
static BOTTOM_HALF: AsyncTask<256> = AsyncTask::new();

fn read(offset: usize) -> u32 {
    unsafe { ((UART0 + offset) as *const u32).read_volatile() }
}

fn write(offset: usize, value: u32) {
    unsafe { ((UART0 + offset) as *mut u32).write_volatile(value) }
}

/// Interrupt-context top half: drain the FIFO, latch bytes, wake the task.
fn top_half() {
    RX_IRQS.fetch_add(1, Ordering::Relaxed);
    let mis = read(UART_MIS);
    if mis & (RXIM | RTIM) == 0 {
        return;
    }

    let mut got = 0;
    {
        let mut ring = RX.lock();
        // The PL011 FIFO holds at most 16 bytes; the bound is deliberately
        // larger so an unexpected trigger cannot hold the lock forever.
        while got < 64 && read(UART_FR) & FR_RXFE == 0 {
            let byte = read(UART_DR) as u8;
            if !ring.push(byte) {
                RX_DROPS.fetch_add(1, Ordering::Relaxed);
            }
            RX_BYTES.fetch_add(1, Ordering::Relaxed);
            got += 1;
        }
    }
    // Acknowledge both the RX trigger and the RX-timeout source.
    write(UART_ICR, RXIC | RTIC);
    if got > 0 {
        BOTTOM_HALF.wake();
    }
}

async fn bottom_half() {
    let mut buf = [0u8; 64];
    loop {
        loop {
            let n = RX.lock().pop(&mut buf);
            if n == 0 {
                break;
            }
            for &byte in &buf[..n] {
                match byte {
                    b'?' => crate::println!(
                        "[uart] rx bottom half alive, irqs={} bytes={} drops={}",
                        RX_IRQS.load(Ordering::Relaxed),
                        RX_BYTES.load(Ordering::Relaxed),
                        RX_DROPS.load(Ordering::Relaxed)
                    ),
                    _ => crate::console::write_bytes(&[byte]),
                }
            }
        }
        // Drain first, then park: bytes that arrived before the first poll
        // (or while this task was queued) are not lost.
        exec::wait_for_wake().await;
    }
}

/// Register the top half, spawn the bottom half, then unmask the UART IRQ.
/// Must run after trap::init_timer (which enables MEIE and mstatus.MIE).
pub fn init() {
    irq::register(UART0_IRQ, top_half).expect("uart: register IRQ");
    BOTTOM_HALF
        .spawn(bottom_half(), PRIO_MED)
        .expect("uart: spawn bottom half");

    // Drain the FIFO and clear every PL011 interrupt source before arming
    // RX and RX-timeout interrupts.
    while read(UART_FR) & FR_RXFE == 0 {
        let _ = read(UART_DR);
    }
    write(UART_ICR, 0x7ff);
    write(UART_IFLS, 0); // 1/8 RX trigger; a single byte also trips RTIM
    write(UART_IMSC, RXIM | RTIM);
    irq::enable(UART0_IRQ);
    crate::println!(
        "canq: uart0 rx irq enabled (irq {UART0_IRQ}, fr=0x{:08x} imsc=0x{:08x} cr=0x{:08x})",
        read(UART_FR),
        read(UART_IMSC),
        read(UART_CR)
    );
}
