//! PLIC interrupt controller and top-half dispatch.
//!
//! Each source has a static [`IrqDesc`] holding one top-half handler.  The
//! handler runs with interrupts disabled in the external-interrupt trap, so
//! it must acknowledge its device and latch any work for a bottom half; the
//! async executor (`crate::exec`) is the intended bottom-half consumer.
//!
//! QEMU `virt` wires the PLIC at `0xc000000` with 95 sources and one
//! S-mode context per hart (`2 * hart + 1`).  Source 10 is UART0 and
//! source 11 is the goldfish RTC; virtio-mmio sources are 1 through 8.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::cpu::this_cpu;
use crate::sync::IrqSpinLock;

pub const PLIC_BASE: usize = 0x0c00_0000;
pub const PLIC_SIZE: usize = 0x60_0000;

/// QEMU `virt` reports `riscv,ndev = 95`; source 0 means "no interrupt".
pub const MAX_IRQ: usize = 96;

const PRIORITY: usize = 0x0000_00;
const ENABLE: usize = 0x0020_00;
const ENABLE_STRIDE: usize = 0x80;
const CONTEXT_BASE: usize = 0x20_0000;
const CONTEXT_STRIDE: usize = 0x1000;

/// A top half receives its PLIC source number.
pub type IrqHandler = fn(usize);

/// Per-source state.  `handler` is read on every interrupt, so it is a plain
/// atomic function pointer rather than a lock-protected `Option`.
pub struct IrqDesc {
    handler: AtomicUsize,
    enabled: AtomicBool,
    hits: AtomicU64,
}

impl IrqDesc {
    const fn new() -> Self {
        Self {
            handler: AtomicUsize::new(0),
            enabled: AtomicBool::new(false),
            hits: AtomicU64::new(0),
        }
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

static DESCS: [IrqDesc; MAX_IRQ] = [const { IrqDesc::new() }; MAX_IRQ];
/// Serializes the read-modify-write of the shared PLIC enable registers.
static PLIC_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
/// Bit per hart that has completed its local re-arm.
static LOCAL_READY: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, PartialEq, Eq)]
pub enum IrqError {
    InvalidSource,
    AlreadyRegistered,
    NotRegistered,
}

pub fn desc(source: usize) -> Option<&'static IrqDesc> {
    DESCS.get(source)
}

/// Install a top-half handler for `source`.  The source stays disabled until
/// [`enable`] is called.
pub fn register(source: usize, handler: IrqHandler) -> Result<(), IrqError> {
    let d = DESCS.get(source).ok_or(IrqError::InvalidSource)?;
    if source == 0 {
        return Err(IrqError::InvalidSource);
    }
    d.handler
        .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| IrqError::AlreadyRegistered)?;
    Ok(())
}

pub fn unregister(source: usize) -> Result<(), IrqError> {
    let d = DESCS.get(source).ok_or(IrqError::InvalidSource)?;
    if source == 0 {
        return Err(IrqError::InvalidSource);
    }
    disable(source);
    if d.handler.swap(0, Ordering::AcqRel) == 0 {
        return Err(IrqError::NotRegistered);
    }
    Ok(())
}

/// Program the PLIC: every S-mode context uses threshold 0, so a source with
/// priority 1 is deliverable as soon as it is enabled.
pub fn init() {
    let _guard = PLIC_LOCK.lock();
    for hart in 0..crate::cpu::MAX_CPUS {
        write(context_threshold(hart), 0);
    }
}

/// Per-hart setup: threshold 0, re-enable registered sources for this hart
/// and enable supervisor external interrupts.
///
/// OpenSBI's warm init clears the S-mode PLIC enables when it starts a hart,
/// so every hart must call this after `sbi::hart_start` has released it and
/// after the boot hart has enabled the initial sources.
pub fn init_local() {
    let hart = this_cpu().id as usize;
    {
        let _guard = PLIC_LOCK.lock();
        write(context_threshold(hart), 0);
        let context = 2 * hart + 1;
        for source in 1..MAX_IRQ {
            if !DESCS[source].enabled.load(Ordering::Acquire) {
                continue;
            }
            let offset = ENABLE + ENABLE_STRIDE * context + 4 * (source / 32);
            let bit = 1u32 << (source % 32);
            write(offset, read(offset) | bit);
        }
    }
    // SEIE (bit 9) is the only interrupt source this module delivers.
    unsafe {
        core::arch::asm!("csrs sie, {}", in(reg) 1usize << 9, options(nomem, nostack));
    }
    LOCAL_READY.fetch_or(1u32 << hart, Ordering::Release);
}

/// Set priority 1 and enable `source` on every hart's S-mode context.
pub fn enable(source: usize) {
    if source == 0 || source >= MAX_IRQ {
        return;
    }
    let _guard = PLIC_LOCK.lock();
    write(PRIORITY + 4 * source, 1);
    for hart in 0..crate::cpu::MAX_CPUS {
        let context = 2 * hart + 1;
        let offset = ENABLE + ENABLE_STRIDE * context + 4 * (source / 32);
        let bit = 1u32 << (source % 32);
        write(offset, read(offset) | bit);
    }
    DESCS[source].enabled.store(true, Ordering::Release);
}

pub fn disable(source: usize) {
    if source == 0 || source >= MAX_IRQ {
        return;
    }
    let _guard = PLIC_LOCK.lock();
    for hart in 0..crate::cpu::MAX_CPUS {
        let context = 2 * hart + 1;
        let offset = ENABLE + ENABLE_STRIDE * context + 4 * (source / 32);
        let bit = 1u32 << (source % 32);
        write(offset, read(offset) & !bit);
    }
    DESCS[source].enabled.store(false, Ordering::Release);
}

fn context_threshold(hart: usize) -> usize {
    CONTEXT_BASE + CONTEXT_STRIDE * (2 * hart + 1)
}

fn claim(hart: usize) -> usize {
    read(CONTEXT_BASE + CONTEXT_STRIDE * (2 * hart + 1) + 4) as usize
}

fn complete(hart: usize, source: usize) {
    write(
        CONTEXT_BASE + CONTEXT_STRIDE * (2 * hart + 1) + 4,
        source as u32,
    );
}

/// Complete one claimed PLIC source on the current hart.
pub fn eoi(source: usize) {
    complete(this_cpu().id as usize, source);
}

fn read(offset: usize) -> u32 {
    unsafe { core::ptr::read_volatile((PLIC_BASE + offset) as *const u32) }
}

fn write(offset: usize, value: u32) {
    unsafe { core::ptr::write_volatile((PLIC_BASE + offset) as *mut u32, value) }
}

/// Handle one external interrupt: claim, run the top half, complete.
///
/// A source with no handler is disabled rather than completed forever, so a
/// spurious level-triggered line cannot lock up the hart.
pub fn dispatch() {
    let hart = this_cpu().id as usize;
    let source = claim(hart);
    if source == 0 {
        return;
    }
    if source >= MAX_IRQ {
        // Cannot happen with QEMU's ndev=95, but never leave a claim
        // outstanding if the controller reports a larger source.
        complete(hart, source);
        return;
    }
    let handler = DESCS[source].handler.load(Ordering::Acquire);
    if handler == 0 {
        disable(source);
    } else {
        DESCS[source].hits.fetch_add(1, Ordering::Relaxed);
        let handler: IrqHandler = unsafe { core::mem::transmute(handler) };
        handler(source);
    }
    complete(hart, source);
}

// ---- self-tests ---------------------------------------------------------

fn dummy_handler(_source: usize) {}

fn wait_local_ready() -> bool {
    let want = (1u32 << crate::cpu::MAX_CPUS) - 1;
    let mut waited = 0u64;
    while LOCAL_READY.load(Ordering::Acquire) != want && waited < 300 {
        crate::timer::sleep_ms(10);
        waited += 10;
    }
    LOCAL_READY.load(Ordering::Acquire) == want
}

fn source_enabled_on_all_harts(source: usize) -> bool {
    let bit = 1u32 << (source % 32);
    for hart in 0..crate::cpu::MAX_CPUS {
        let offset = ENABLE + ENABLE_STRIDE * (2 * hart + 1) + 4 * (source / 32);
        if read(offset) & bit == 0 {
            return false;
        }
    }
    true
}

fn plic_registers_test() -> bool {
    const FREE_SOURCE: usize = 40;
    let mut ok = true;

    ok &= register(FREE_SOURCE, dummy_handler).is_ok();
    enable(FREE_SOURCE);
    ok &= desc(FREE_SOURCE).map(|d| d.enabled()).unwrap_or(false);
    ok &= read(PRIORITY + 4 * FREE_SOURCE) == 1;
    let context = 1; // hart 0, S-mode
    let off = ENABLE + ENABLE_STRIDE * context + 4 * (FREE_SOURCE / 32);
    ok &= read(off) & (1u32 << (FREE_SOURCE % 32)) != 0;
    disable(FREE_SOURCE);
    ok &= read(off) & (1u32 << (FREE_SOURCE % 32)) == 0;
    ok &= unregister(FREE_SOURCE).is_ok();
    ok &= desc(FREE_SOURCE).map(|d| d.hits()).unwrap_or(1) == 0;

    // Every hart must have re-armed its S-mode context after OpenSBI's warm
    // init, and the console's source must be enabled on all of them.
    let ready = wait_local_ready();
    let uart_enabled = source_enabled_on_all_harts(crate::console::UART0_SOURCE);
    crate::println!(
        "[irq] per-hart re-arm: ready={ready} uart0={uart_enabled}: {}",
        if ready && uart_enabled { "ok" } else { "FAILED" }
    );
    ok &= ready && uart_enabled;

    crate::println!(
        "[irq] PLIC priority/enable: {}",
        if ok { "ok" } else { "FAILED" }
    );
    ok
}

pub fn tests() -> bool {
    let mut ok = plic_registers_test();
    ok &= crate::console::irq_test();
    ok
}
