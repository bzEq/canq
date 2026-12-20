use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::irq;
use crate::sched::PRIO_HIGH;
use crate::sem::Semaphore;
use crate::sync::IrqSpinLock;

const UART0: usize = 0x1000_0000;
const UART_RBR: usize = 0;
const UART_THR: usize = 0;
const UART_IER: usize = 1;
const UART_FCR: usize = 2;
const UART_LCR: usize = 3;
const UART_MCR: usize = 4;
const UART_LSR: usize = 5;

/// QEMU's 16550 uses byte-spaced registers; the VisionFive 2 DesignWare UART
/// uses 32-bit registers with a two-bit register shift.
#[cfg(not(board_vf2))]
#[inline]
unsafe fn read_reg(offset: usize) -> u8 {
    (UART0 as *const u8).add(offset).read_volatile()
}

#[cfg(not(board_vf2))]
#[inline]
unsafe fn write_reg(offset: usize, value: u8) {
    (UART0 as *mut u8).add(offset).write_volatile(value);
}

#[cfg(board_vf2)]
#[inline]
unsafe fn read_reg(offset: usize) -> u8 {
    (UART0 as *const u32).add(offset).read_volatile() as u8
}

#[cfg(board_vf2)]
#[inline]
unsafe fn write_reg(offset: usize, value: u8) {
    (UART0 as *mut u32).add(offset).write_volatile(value as u32);
}
const LSR_DR: u8 = 0x01;
const LSR_THRE: u8 = 0x20;
const IER_RX: u8 = 0x01;
const MCR_LOOP: u8 = 1 << 4;
#[cfg(not(board_vf2))]
pub const UART0_SOURCE: usize = 10;
#[cfg(board_vf2)]
pub const UART0_SOURCE: usize = 32;
const LINE_MAX: usize = 256;
const REPLY_MAX: usize = 64;
const INPUT_MAX: usize = 512;
const RX_RING_MAX: usize = 256;
const RX_BATCH: usize = 64;

static CONSOLE_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static RX_IRQ_READY: AtomicBool = AtomicBool::new(false);
/// Process group of the most recent console reader.  Signal characters are
/// handled by the console thread, where `current_task()` is the thread, so
/// the `fg_pgrp() == 0` fallback must not use the current task.
static LAST_READER_PGRP: AtomicU32 = AtomicU32::new(0);

struct RxRing {
    buf: [u8; RX_RING_MAX],
    head: usize,
    len: usize,
    overruns: u64,
}

static RX_RING: IrqSpinLock<RxRing> = IrqSpinLock::new(RxRing {
    buf: [0; RX_RING_MAX],
    head: 0,
    len: 0,
    overruns: 0,
});

/// UART RX is drained by the top half and the termios work runs in this
/// dedicated kernel thread.  The top half posts the semaphore directly, so
/// console input does not take an executor hop.
static CONSOLE_RX_WAKE: Semaphore = Semaphore::new(0);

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
        write_reg(UART_IER, 0);
        write_reg(UART_FCR, 0x01); // enable FIFO
        write_reg(UART_LCR, 0x03); // 8N1
    }
}

/// Register UART0's RX interrupt and enable it.  Must run after `irq::init`;
/// the console thread is spawned before the source is enabled.
pub fn init_rx_irq() -> bool {
    if RX_IRQ_READY.load(Ordering::Acquire) {
        return true;
    }
    if RX_IRQ_READY.swap(true, Ordering::AcqRel) {
        return true;
    }
    crate::sched::spawn_on(0, "console-rx", console_rx_thread, 0, PRIO_HIGH);
    if irq::register(UART0_SOURCE, uart_rx_top_half).is_err() {
        RX_IRQ_READY.store(false, Ordering::Release);
        return false;
    }
    irq::enable(UART0_SOURCE);
    unsafe { write_reg(UART_IER, IER_RX) };
    true
}

/// Top half: drain the 16550 FIFO into the software ring and wake the
/// console-rx kernel thread.  No echo or signal work runs here.
fn uart_rx_top_half(_source: usize) {
    let mut queued = false;
    {
        let mut ring = RX_RING.lock();
        loop {
            let byte = unsafe {
                if read_reg(UART_LSR) & LSR_DR == 0 {
                    None
                } else {
                    Some(read_reg(UART_RBR))
                }
            };
            let Some(byte) = byte else {
                break;
            };
            if ring.len == RX_RING_MAX {
                ring.overruns += 1;
            } else {
                let pos = (ring.head + ring.len) % RX_RING_MAX;
                ring.buf[pos] = byte;
                ring.len += 1;
                queued = true;
            }
        }
    }
    if queued {
        CONSOLE_RX_WAKE.post();
    }
}

extern "C" fn console_rx_thread(_arg: usize) {
    loop {
        CONSOLE_RX_WAKE.wait();
        let mut processed = 0;
        while processed < RX_BATCH {
            let byte = {
                let mut ring = RX_RING.lock();
                if ring.len == 0 {
                    break;
                }
                let byte = ring.buf[ring.head];
                ring.head = (ring.head + 1) % RX_RING_MAX;
                ring.len -= 1;
                byte
            };
            process_input_byte(byte);
            processed += 1;
        }
        if processed == RX_BATCH && RX_RING.lock().len != 0 {
            // The thread will consume its own token and run another batch.
            CONSOLE_RX_WAKE.post();
        }
    }
}

fn putc(c: u8) {
    unsafe {
        while read_reg(UART_LSR) & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        write_reg(UART_THR, c);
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
    // This runs in the console thread, where `current_task()` is the thread.
    // Prefer the terminal's foreground group; fall back to the group of the
    // last console reader, never to the thread itself.
    let fg = crate::tty::fg_pgrp();
    let pgid = if fg != 0 {
        fg
    } else {
        LAST_READER_PGRP.load(Ordering::Acquire)
    };
    if pgid != 0 {
        crate::signal::send_pgrp(pgid, sig);
    }
}

/// Apply the minimal termios line discipline to one received byte.  This is
/// called only by the console thread, so signal characters work even when no
/// process is blocked in read(0), and bytes reach the input queue in order.
fn process_input_byte(byte: u8) {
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
        return;
    }
    if isig && byte == term.c_cc[crate::tty::VQUIT] {
        send_signal(crate::signal::SIGQUIT);
        return;
    }
    if isig && byte == term.c_cc[crate::tty::VSUSP] {
        send_signal(crate::signal::SIGTSTP);
        if term.lflag & crate::tty::ECHO != 0 {
            echo_byte(b'^');
            echo_byte(b'Z');
            echo_byte(b'\r');
            echo_byte(b'\n');
        }
        return;
    }
    queue_input(byte);
}

/// Check the processed input and terminal-reply queues without consuming.
pub fn data_ready() -> bool {
    REPLIES.lock().len != 0 || input_pending()
}

/// Pop one processed byte (terminal reply first, then user input).
pub fn try_read_byte() -> Option<u8> {
    if let Some(byte) = pop_reply() {
        return Some(byte);
    }
    pop_input()
}

fn echo_byte(byte: u8) {
    let _guard = CONSOLE_LOCK.lock();
    putc(byte);
}

/// Number of bytes dropped because the software RX ring was full.
pub fn rx_overruns() -> u64 {
    RX_RING.lock().overruns
}

/// Drive one byte through the real UART RX path using the 16550 loopback
/// mode.  The byte is ordinary printable input, so the line discipline only
/// queues it; no echo can loop back into the receiver.
pub fn irq_test() -> bool {
    if !RX_IRQ_READY.load(Ordering::Acquire) {
        return false;
    }
    {
        let mut queue = INPUT_QUEUE.lock();
        queue.head = 0;
        queue.len = 0;
    }
    REPLIES.lock().len = 0;
    {
        let mut ring = RX_RING.lock();
        ring.head = 0;
        ring.len = 0;
    }

    let (mcr, ier) = unsafe { (read_reg(UART_MCR), read_reg(UART_IER)) };
    unsafe {
        write_reg(UART_IER, IER_RX);
        write_reg(UART_MCR, mcr | MCR_LOOP);
        while read_reg(UART_LSR) & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        write_reg(UART_THR, b'A');
    }

    let mut waited = 0u64;
    let mut got = None;
    while waited < 300 {
        if let Some(byte) = try_read_byte() {
            got = Some(byte);
            break;
        }
        crate::timer::sleep_ms(10);
        waited += 10;
    }

    unsafe {
        write_reg(UART_MCR, mcr);
        write_reg(UART_IER, ier | IER_RX);
    }

    let ok = got == Some(b'A');
    if !ok {
        // Do not leave a late byte for the shell.
        let mut ring = RX_RING.lock();
        ring.head = 0;
        ring.len = 0;
        drop(ring);
        let _ = try_read_byte();
    }
    crate::println!(
        "[console] UART0 RX loopback: got={:?} waited={waited}ms overruns={}: {}",
        got,
        rx_overruns(),
        if ok { "ok" } else { "FAILED" }
    );
    ok
}

/// Read one canonical input line from the UART.  RX bytes are queued by the
/// console thread; this loop yields until a line is ready.  The
/// kernel implements the minimal terminal line discipline BusyBox needs:
/// echo, erase/kill and signal characters.  Interrupts stay enabled across
/// the syscall body; external callers must preserve the same contract.
pub fn read_line(dst: &mut [u8]) -> Result<usize, isize> {
    const EINTR: isize = -4;
    if dst.is_empty() {
        return Ok(0);
    }
    let task = crate::sched::current_task();
    if !task.is_null() {
        let tgid = unsafe { (*task).tgid.load(Ordering::Acquire) };
        LAST_READER_PGRP.store(crate::proc::pgid(tgid), Ordering::Release);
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
        // Signal characters are consumed by the console thread, so a
        // reader only sees ordinary input and terminal replies here.
        let term = crate::tty::termios();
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
