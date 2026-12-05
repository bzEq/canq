use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use crate::sched::{RunQueue, Task};
use crate::sync::IrqSpinLock;

/// QEMU virt exposes up to 4 harts (must match MAX_CPUS in asm/boot.S and
/// asm/boot32.S). The RP2350 has two Hazard3 cores; core 1 is launched by
/// core 0 through the bootrom FIFO handshake (see board::launch_core1).
#[cfg(not(rp2350))]
pub const MAX_CPUS: usize = 4;
#[cfg(rp2350)]
pub const MAX_CPUS: usize = 2;

/// Per-hart state. Pointed to by the `tp` register, like Linux/RISC-V
/// uses `tp` for `current`.
#[repr(C, align(64))]
pub struct Cpu {
    pub id: u32,
    pub online: AtomicBool,
    pub need_resched: AtomicBool,
    /// 32-bit so the counter stays a native atomic on RV32 (no 64-bit
    /// AMOs there); wraps after ~497 days of 10 ms ticks.
    pub ticks: AtomicU32,
    /// RV32 only: per-hart 64-bit shadow of mtime, split into two 32-bit
    /// words because RV32 has no native 64-bit atomics. The writer (this
    /// hart's tick handler) stores `now_lo` before `now_hi`; readers use
    /// the lo-hi-lo retry in `trap::rdtime()`. RV64 reads mtime exactly
    /// from the `time` CSR and needs no shadow.
    #[cfg(target_arch = "riscv32")]
    pub now_lo: AtomicU32,
    #[cfg(target_arch = "riscv32")]
    pub now_hi: AtomicU32,
    pub current: AtomicPtr<Task>,
    pub idle: AtomicPtr<Task>,
    pub rq: IrqSpinLock<RunQueue>,
}

impl Cpu {
    const fn new(id: u32) -> Self {
        Self {
            id,
            online: AtomicBool::new(false),
            need_resched: AtomicBool::new(false),
            ticks: AtomicU32::new(0),
            #[cfg(target_arch = "riscv32")]
            now_lo: AtomicU32::new(0),
            #[cfg(target_arch = "riscv32")]
            now_hi: AtomicU32::new(0),
            current: AtomicPtr::new(core::ptr::null_mut()),
            idle: AtomicPtr::new(core::ptr::null_mut()),
            rq: IrqSpinLock::new(RunQueue::new()),
        }
    }
}

// All mutation is either per-hart or protected by the runqueue lock.
unsafe impl Sync for Cpu {}

#[cfg(not(rp2350))]
pub static CPUS: [Cpu; MAX_CPUS] = [
    Cpu::new(0),
    Cpu::new(1),
    Cpu::new(2),
    Cpu::new(3),
];
#[cfg(rp2350)]
pub static CPUS: [Cpu; MAX_CPUS] = [Cpu::new(0), Cpu::new(1)];

#[inline(always)]
pub fn this_cpu() -> &'static Cpu {
    let tp: usize;
    unsafe { asm!("mv {}, tp", out(reg) tp, options(nomem, nostack)) };
    // SAFETY: rust_main()/rust_secondary() install a pointer to CPUS[id].
    unsafe { &*(tp as *const Cpu) }
}

pub fn set_this_cpu(id: usize) {
    let ptr = &CPUS[id] as *const Cpu as usize;
    unsafe { asm!("mv tp, {}", in(reg) ptr, options(nomem, nostack)) };
    CPUS[id].online.store(true, Ordering::Release);
}

// QEMU/OpenSBI runs the kernel in supervisor mode: SIE is sstatus bit 1.
// The RP2350 bootrom hands off in machine mode: MIE is mstatus bit 3.
#[cfg(not(rp2350))]
#[inline(always)]
pub fn irq_save() -> usize {
    let old: usize;
    unsafe { asm!("csrrci {}, sstatus, 2", out(reg) old, options(nomem, nostack)) };
    old & 2
}

#[cfg(rp2350)]
#[inline(always)]
pub fn irq_save() -> usize {
    let old: usize;
    unsafe { asm!("csrrci {}, mstatus, 8", out(reg) old, options(nomem, nostack)) };
    old & 8
}

#[cfg(not(rp2350))]
#[inline(always)]
pub fn irq_restore(flags: usize) {
    if flags & 2 != 0 {
        unsafe { asm!("csrsi sstatus, 2", options(nomem, nostack)) };
    }
}

#[cfg(rp2350)]
#[inline(always)]
pub fn irq_restore(flags: usize) {
    if flags & 8 != 0 {
        unsafe { asm!("csrsi mstatus, 8", options(nomem, nostack)) };
    }
}

#[cfg(not(rp2350))]
#[inline(always)]
pub fn irqs_enabled() -> bool {
    let sstatus: usize;
    unsafe { asm!("csrr {}, sstatus", out(reg) sstatus, options(nomem, nostack)) };
    sstatus & 2 != 0
}

#[cfg(rp2350)]
#[inline(always)]
pub fn irqs_enabled() -> bool {
    let mstatus: usize;
    unsafe { asm!("csrr {}, mstatus", out(reg) mstatus, options(nomem, nostack)) };
    mstatus & 8 != 0
}

#[cfg(not(rp2350))]
#[inline(always)]
pub fn enable_irqs() {
    unsafe { asm!("csrsi sstatus, 2", options(nomem, nostack)) };
}

#[cfg(rp2350)]
#[inline(always)]
pub fn enable_irqs() {
    unsafe { asm!("csrsi mstatus, 8", options(nomem, nostack)) };
}

#[cfg(not(rp2350))]
#[inline(always)]
pub fn disable_irqs() {
    unsafe { asm!("csrci sstatus, 2", options(nomem, nostack)) };
}

#[cfg(rp2350)]
#[inline(always)]
pub fn disable_irqs() {
    unsafe { asm!("csrci mstatus, 8", options(nomem, nostack)) };
}

#[inline(always)]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack)) };
}
