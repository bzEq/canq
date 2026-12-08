//! xAPIC MMIO, LAPIC timer and PIT-based calibration.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{LAPIC_MMIO_BASE, LAPIC_MMIO_PHYS};
use crate::cpu::{inb, outb, rdmsr, rdtsc, wrmsr};
use crate::percpu;

const APIC_BASE_MSR: u32 = 0x1b;

const LAPIC_ID: u32 = 0x20;
const LAPIC_EOI: u32 = 0xb0;
const LAPIC_TPR: u32 = 0x80;
const LAPIC_SPIV: u32 = 0xf0;
const LAPIC_ICR_LOW: u32 = 0x300;
const LAPIC_ICR_HIGH: u32 = 0x310;

/// Vector shared by reschedule wakeups and TLB shootdown IPIs.
pub const RESCHEDULE_VECTOR: u8 = 0xfe;
const LAPIC_TIMER_LVT: u32 = 0x320;
const LAPIC_TIMER_INITIAL: u32 = 0x380;
const LAPIC_TIMER_CURRENT: u32 = 0x390;
const LAPIC_TIMER_DIVIDE: u32 = 0x3e0;

static PIT_TICKS: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn read(reg: u32) -> u32 {
    core::ptr::read_volatile((LAPIC_MMIO_BASE + reg as u64) as *const u32)
}

#[inline]
unsafe fn write(reg: u32, value: u32) {
    core::ptr::write_volatile((LAPIC_MMIO_BASE + reg as u64) as *mut u32, value);
}

/// Return the LAPIC MMIO physical base, enabling the APIC if necessary.
///
/// The current bring-up path only supports xAPIC MMIO; x2APIC would need MSR
/// accesses instead.
pub fn phys_base() -> u64 {
    let value = unsafe { rdmsr(APIC_BASE_MSR) };
    if value & (1 << 10) != 0 {
        crate::println!("canq-x86: x2APIC is enabled, MMIO LAPIC path unavailable");
        crate::cpu::halt();
    }
    if value & (1 << 11) == 0 {
        unsafe { wrmsr(APIC_BASE_MSR, value | (1 << 11)) };
    }
    let base = value & 0xffff_f000;
    if base == 0 {
        LAPIC_MMIO_PHYS
    } else {
        base
    }
}

/// Initialize the BSP LAPIC and start a periodic timer.
pub unsafe fn init_bsp() -> u64 {
    let id = read(LAPIC_ID) >> 24;
    write(LAPIC_SPIV, 0x1ff); // enable APIC, spurious vector 0xff
    write(LAPIC_TPR, 0);
    write(LAPIC_TIMER_DIVIDE, 0x3); // divide by 16

    let period = calibrate_timer();
    write(LAPIC_TIMER_LVT, (1 << 17) | 32); // periodic, vector 32
    write(LAPIC_TIMER_INITIAL, period);

    crate::println!("canq-x86: LAPIC id={id} timer period={period} ticks/10ms");
    id as u64
}

/// Initialize an AP LAPIC and start a fallback periodic timer.  The BSP
/// calibrates its own period; APs use a faster fixed tick so short user tasks
/// are reliably preempted, and ticks are counted per CPU.
pub unsafe fn init_ap() {
    write(LAPIC_SPIV, 0x1ff);
    write(LAPIC_TPR, 0);
    write(LAPIC_TIMER_DIVIDE, 0x3); // divide by 16, same as the BSP
    write(LAPIC_TIMER_LVT, (1 << 17) | 32); // periodic, vector 32
    write(LAPIC_TIMER_INITIAL, 300_000);
}

unsafe fn calibrate_timer() -> u32 {
    // PIT channel 2, mode 0, ~10 ms at 1.193182 MHz.
    const PIT_10MS: u16 = 11932;

    let port61 = inb(0x61);
    outb(0x61, (port61 & !0x02) | 0x01);
    outb(0x43, 0xb0); // channel 2, lobyte/hibyte, mode 0, binary
    outb(0x42, PIT_10MS as u8);
    outb(0x42, (PIT_10MS >> 8) as u8);

    // Wait for the output to go low, then start the LAPIC one-shot timer and
    // wait for the PIT terminal count.
    let mut guard = 0u64;
    while inb(0x61) & 0x20 != 0 && guard < 10_000_000 {
        guard += 1;
        core::hint::spin_loop();
    }

    guard = 0;
    write(LAPIC_TIMER_LVT, 32); // one-shot, vector 32, unmasked
    write(LAPIC_TIMER_INITIAL, 0xffff_ffff);
    while inb(0x61) & 0x20 == 0 && guard < 50_000_000 {
        guard += 1;
        core::hint::spin_loop();
    }

    let timed_out = guard >= 50_000_000;
    let current = read(LAPIC_TIMER_CURRENT);
    write(LAPIC_TIMER_INITIAL, 0); // stop

    let elapsed = 0xffff_ffffu32.wrapping_sub(current);
    if timed_out || elapsed < 1000 {
        1_000_000 // ~100 Hz fallback
    } else {
        elapsed
    }
}

pub fn timer_tick() {
    let pc = unsafe { percpu::current() };
    if !pc.is_null() {
        unsafe {
            (*pc).timer_ticks += 1;
        }
    }
    unsafe {
        eoi();
    }
}

/// Program the PIT channel 0 as a ~100 Hz rate generator.
pub unsafe fn start_pit_irq() {
    const PIT_10MS: u16 = 11932;
    outb(0x43, 0x34); // channel 0, lobyte/hibyte, mode 2, binary
    outb(0x40, PIT_10MS as u8);
    outb(0x40, (PIT_10MS >> 8) as u8);
}

pub fn pit_tick() {
    PIT_TICKS.fetch_add(1, Ordering::Relaxed);
    unsafe {
        eoi();
    }
}

pub fn pit_ticks() -> u64 {
    PIT_TICKS.load(Ordering::Relaxed)
}

/// Wait for `delta` PIT interrupts.  Interrupts must be enabled.
pub fn wait_pit_ticks(delta: u64, tsc_timeout: u64) -> u64 {
    let start = pit_ticks();
    let tsc_start = rdtsc();
    while pit_ticks().wrapping_sub(start) < delta {
        if rdtsc().wrapping_sub(tsc_start) > tsc_timeout {
            break;
        }
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
    pit_ticks().wrapping_sub(start)
}

pub unsafe fn eoi() {
    write(LAPIC_EOI, 0);
}

/// Send a fixed-delivery IPI to all CPUs except the current one.
pub unsafe fn send_ipi_all_but_self(vector: u8) {
    // Destination shorthand 0b11 (all excluding self), level assert, fixed
    // delivery mode, physical destination.
    let icr = (0x3 << 18) | (1 << 14) | vector as u32;
    write(LAPIC_ICR_LOW, icr);

    let mut guard = 0u32;
    while read(LAPIC_ICR_LOW) & (1 << 12) != 0 && guard < 1_000_000 {
        guard += 1;
        core::hint::spin_loop();
    }
}

/// Send a fixed-delivery IPI to one LAPIC id.
pub unsafe fn send_ipi_to(lapic_id: u8, vector: u8) {
    write(LAPIC_ICR_HIGH, (lapic_id as u32) << 24);
    let icr = (1 << 14) | vector as u32;
    write(LAPIC_ICR_LOW, icr);

    let mut guard = 0u32;
    while read(LAPIC_ICR_LOW) & (1 << 12) != 0 && guard < 1_000_000 {
        guard += 1;
        core::hint::spin_loop();
    }
}

/// LAPIC timer ticks observed on the current CPU.
pub fn ticks() -> u64 {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).timer_ticks }
    }
}

/// Wait for `delta` timer ticks.  The caller must have interrupts enabled;
/// `tsc_timeout` is a raw TSC bound used to fail rather than hang.
pub fn wait_ticks(delta: u64, tsc_timeout: u64) -> u64 {
    let start = ticks();
    let tsc_start = rdtsc();
    while ticks().wrapping_sub(start) < delta {
        if rdtsc().wrapping_sub(tsc_start) > tsc_timeout {
            break;
        }
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
    ticks().wrapping_sub(start)
}
