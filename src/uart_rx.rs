//! UART0 receive interrupt and the interactive console shell.
//!
//! The top half runs in the UART0 IRQ (Hazard3 external source 33), drains
//! the PL011 RX FIFO into a ring buffer, counts line errors and wakes the
//! shell through an async signal. The shell runs in the MED priority band,
//! reads one byte at a time, provides line editing and dispatches commands.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;

use crate::exec::AsyncTask;
use crate::irq;
use crate::sched::PRIO_MED;
use crate::sync::IrqSpinLock;

const UART0: usize = 0x4007_0000;
const UART_DR: usize = 0x00;
const UART_FR: usize = 0x18;
const UART_CR: usize = 0x30;
const UART_IFLS: usize = 0x34;
const UART_IMSC: usize = 0x38;
const UART_RIS: usize = 0x3c;
const UART_MIS: usize = 0x40;
const UART_ICR: usize = 0x44;

const FR_RXFE: u32 = 1 << 4;
const RXIM: u32 = 1 << 4;
const RTIM: u32 = 1 << 6;
const RXIC: u32 = 1 << 4;
const RTIC: u32 = 1 << 6;

const RIS_FE: u32 = 1 << 7;
const RIS_PE: u32 = 1 << 8;
const RIS_BE: u32 = 1 << 9;
const RIS_OE: u32 = 1 << 10;

/// RP2350 UART0 interrupt source (intctrl.h).
const UART0_IRQ: usize = 33;

const RX_CAP: usize = 256;
const LINE_CAP: usize = 128;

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

#[derive(Clone, Copy)]
pub struct Stats {
    pub irqs: u32,
    pub bytes: u32,
    pub drops: u32,
    pub framing: u32,
    pub parity: u32,
    pub break_: u32,
    pub overrun: u32,
}

static RX: IrqSpinLock<Ring> = IrqSpinLock::new(Ring::new());
static RX_IRQS: AtomicU32 = AtomicU32::new(0);
static RX_BYTES: AtomicU32 = AtomicU32::new(0);
static RX_DROPS: AtomicU32 = AtomicU32::new(0);
static RX_FE: AtomicU32 = AtomicU32::new(0);
static RX_PE: AtomicU32 = AtomicU32::new(0);
static RX_BE: AtomicU32 = AtomicU32::new(0);
static RX_OE: AtomicU32 = AtomicU32::new(0);
static RX_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static SHELL_TASK: AsyncTask<1024> = AsyncTask::new();

fn read_reg(offset: usize) -> u32 {
    unsafe { ((UART0 + offset) as *const u32).read_volatile() }
}

fn write_reg(offset: usize, value: u32) {
    unsafe { ((UART0 + offset) as *mut u32).write_volatile(value) }
}

/// Snapshot the receive counters for the `uart` shell command.
pub fn stats() -> Stats {
    Stats {
        irqs: RX_IRQS.load(Ordering::Relaxed),
        bytes: RX_BYTES.load(Ordering::Relaxed),
        drops: RX_DROPS.load(Ordering::Relaxed),
        framing: RX_FE.load(Ordering::Relaxed),
        parity: RX_PE.load(Ordering::Relaxed),
        break_: RX_BE.load(Ordering::Relaxed),
        overrun: RX_OE.load(Ordering::Relaxed),
    }
}

/// Interrupt-context top half: drain the FIFO, latch bytes, wake the shell.
fn top_half() {
    RX_IRQS.fetch_add(1, Ordering::Relaxed);
    let ris = read_reg(UART_RIS);
    if ris & RIS_FE != 0 {
        RX_FE.fetch_add(1, Ordering::Relaxed);
    }
    if ris & RIS_PE != 0 {
        RX_PE.fetch_add(1, Ordering::Relaxed);
    }
    if ris & RIS_BE != 0 {
        RX_BE.fetch_add(1, Ordering::Relaxed);
    }
    if ris & RIS_OE != 0 {
        RX_OE.fetch_add(1, Ordering::Relaxed);
    }

    let mis = read_reg(UART_MIS);
    if mis & (RXIM | RTIM) == 0 {
        return;
    }

    let mut got = 0;
    {
        let mut ring = RX.lock();
        // The PL011 FIFO holds at most 16 bytes; the bound is deliberately
        // larger so an unexpected trigger cannot hold the lock forever.
        while got < 64 && read_reg(UART_FR) & FR_RXFE == 0 {
            let byte = read_reg(UART_DR) as u8;
            if !ring.push(byte) {
                RX_DROPS.fetch_add(1, Ordering::Relaxed);
            }
            RX_BYTES.fetch_add(1, Ordering::Relaxed);
            got += 1;
        }
    }
    // Acknowledge RX, RX-timeout and all line-error sources.
    write_reg(UART_ICR, 0x7ff);
    if got > 0 {
        RX_SIGNAL.signal(());
    }
}

/// Wait for at least one received byte and copy it into `buf`.
///
/// This is the shell's async read path. The signal is latched by the top
/// half, so bytes that arrive before the future is polled are not lost.
pub async fn read(buf: &mut [u8]) -> usize {
    loop {
        let n = RX.lock().pop(buf);
        if n > 0 {
            return n;
        }
        RX_SIGNAL.wait().await;
    }
}

fn prompt() {
    crate::print!("canq> ");
}

async fn shell() {
    crate::println!("\ncanq shell ready - type 'help'");
    prompt();

    let mut line = [0u8; LINE_CAP];
    let mut len = 0;
    let mut last_cr = false;

    loop {
        let mut byte = [0u8; 1];
        if read(&mut byte).await == 0 {
            continue;
        }
        let b = byte[0];
        match b {
            b'\r' => {
                last_cr = true;
                end_line(&mut line, &mut len);
            }
            b'\n' => {
                if !last_cr {
                    end_line(&mut line, &mut len);
                }
                last_cr = false;
            }
            0x7f | 0x08 => {
                last_cr = false;
                if len > 0 {
                    len -= 1;
                    crate::console::write_bytes(b"\x08 \x08");
                }
            }
            0x03 => {
                last_cr = false;
                len = 0;
                crate::println!("^C");
                prompt();
            }
            b if (0x20..0x7f).contains(&b) => {
                last_cr = false;
                if len < line.len() {
                    line[len] = b;
                    len += 1;
                    crate::console::write_bytes(&[b]);
                }
            }
            _ => {
                last_cr = false;
            }
        }
    }
}

fn end_line(line: &mut [u8], len: &mut usize) {
    crate::console::write_bytes(b"\r\n");
    if *len > 0 {
        execute(&line[..*len]);
        *len = 0;
    }
    prompt();
}

fn execute(line: &[u8]) {
    let Ok(text) = core::str::from_utf8(line) else {
        crate::println!("shell: input is not valid UTF-8");
        return;
    };
    let mut words = text.split_ascii_whitespace();
    let cmd = words.next().unwrap_or("");
    match cmd {
        "" => {}
        "help" | "?" => print_help(),
        "net" => print_net(),
        "wifi" => print_wifi(),
        "tasks" => print_tasks(),
        "mem" => print_mem(),
        "work" => print_work(),
        "uart" => print_uart(),
        "uptime" => print_uptime(),
        _ => crate::println!("shell: unknown command '{cmd}' (try 'help')"),
    }
}

fn print_help() {
    crate::println!("commands:");
    crate::println!("  help | ?   this list");
    crate::println!("  net        DHCP address, gateway and DNS");
    crate::println!("  wifi       SSID, join state and CYW43 event IRQs");
    crate::println!("  tasks      per-CPU current task and runqueue depth");
    crate::println!("  mem        bump heap and frame allocator");
    crate::println!("  work       deferred work queue counters");
    crate::println!("  uart       RX IRQ, byte, drop and line-error counts");
    crate::println!("  uptime     kernel ticks since boot");
}

fn print_net() {
    match crate::net::info() {
        Some(info) => {
            crate::println!("net: ip={} gw={:?}", info.address, info.gateway);
            if let Some(dns) = info.dns {
                crate::println!("net: dns={dns}");
            }
        }
        None => crate::println!("net: DHCP not up yet"),
    }
}

fn print_wifi() {
    let (ssid, joined, irqs) = crate::cyw43::wifi_status();
    match ssid {
        Some(ssid) => crate::println!(
            "wifi: ssid={ssid} joined={} event_irqs={irqs}",
            if joined { "yes" } else { "no" }
        ),
        None => crate::println!("wifi: no credentials configured"),
    }
}

fn print_tasks() {
    for cpu in 0..crate::cpu::MAX_CPUS {
        let s = crate::sched::snapshot(cpu);
        crate::println!(
            "cpu{} online={} current={} prio={} queued={} ticks={}",
            s.id,
            s.online as u8,
            s.current,
            s.prio,
            s.queued,
            s.ticks
        );
    }
}

fn print_mem() {
    let (heap_used, heap_total) = crate::alloc::stats();
    let (free, allocated, reserved) = crate::frames::stats();
    crate::println!("heap: {heap_used}/{heap_total} bytes");
    crate::println!("frames: free={free} allocated={allocated} reserved={reserved}");
}

fn print_work() {
    for (name, prio) in [
        ("high", crate::workqueue::Priority::High),
        ("med", crate::workqueue::Priority::Med),
        ("low", crate::workqueue::Priority::Low),
    ] {
        let s = crate::workqueue::stats(prio);
        crate::println!(
            "work {name}: posted={} completed={} cancelled={} rejected={}",
            s.posted,
            s.completed,
            s.cancelled,
            s.rejected
        );
    }
}

fn print_uart() {
    let s = stats();
    crate::println!(
        "uart: irqs={} bytes={} drops={} fe={} pe={} be={} oe={}",
        s.irqs,
        s.bytes,
        s.drops,
        s.framing,
        s.parity,
        s.break_,
        s.overrun
    );
}

fn print_uptime() {
    let ticks = crate::trap::rdtime() / crate::trap::TICK_INTERVAL;
    crate::println!("uptime: {ticks} ticks ({} ms)", ticks * 10);
}

/// Register the top half, start the shell, then unmask the UART IRQ.
/// Must run after trap::init_timer (which enables MEIE and mstatus.MIE).
pub fn init() {
    irq::register(UART0_IRQ, top_half).expect("uart: register IRQ");
    SHELL_TASK
        .spawn(shell(), PRIO_MED)
        .expect("uart: spawn shell");

    // Drain the FIFO and clear every PL011 interrupt source before arming
    // RX and RX-timeout interrupts.
    while read_reg(UART_FR) & FR_RXFE == 0 {
        let _ = read_reg(UART_DR);
    }
    write_reg(UART_ICR, 0x7ff);
    write_reg(UART_IFLS, 0); // 1/8 RX trigger; a single byte also trips RTIM
    write_reg(UART_IMSC, RXIM | RTIM);
    irq::enable(UART0_IRQ);
    crate::println!(
        "canq: uart0 rx irq enabled (irq {UART0_IRQ}, fr=0x{:08x} imsc=0x{:08x} cr=0x{:08x})",
        read_reg(UART_FR),
        read_reg(UART_IMSC),
        read_reg(UART_CR)
    );
}
