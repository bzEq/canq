use core::arch::asm;
use core::sync::atomic::Ordering;

use crate::cpu::this_cpu;
#[cfg(not(rp2350))]
use crate::sbi;

/// 10 MHz timebase on QEMU virt -> 100_000 ticks = 10 ms.
#[cfg(not(rp2350))]
pub const TICK_INTERVAL: u64 = 100_000;
#[cfg(rp2350)]
/// RP2350: mtime ticks at clk_sys = 12 MHz (fullspeed) -> 120_000 = 10 ms.
pub const TICK_INTERVAL: u64 = 120_000;

/// Platform timebase in Hz, used by the embassy-time compatibility layer.
#[cfg(not(rp2350))]
pub const TIMEBASE_HZ: u64 = 10_000_000;
#[cfg(rp2350)]
pub const TIMEBASE_HZ: u64 = 12_000_000;

/// Trap frame. On RP2350 (machine mode) the sepc/sstatus/scause/stval
/// fields hold mepc/mstatus/mcause/mtval - same offsets, same order.
#[repr(C)]
pub struct TrapFrame {
    pub regs: [usize; 32],
    pub sepc: usize,
    pub sstatus: usize,
    pub scause: usize,
    pub stval: usize,
}

// Layout must match asm/trap.S (RV64: 288 bytes) / asm/trap32.S
// (RV32: 144 bytes); derive everything from the pointer width.
const _: () = assert!(core::mem::size_of::<TrapFrame>() == 36 * core::mem::size_of::<usize>());
const _: () =
    assert!(core::mem::offset_of!(TrapFrame, sepc) == 32 * core::mem::size_of::<usize>());
const _: () =
    assert!(core::mem::offset_of!(TrapFrame, sstatus) == 33 * core::mem::size_of::<usize>());
const _: () =
    assert!(core::mem::offset_of!(TrapFrame, scause) == 34 * core::mem::size_of::<usize>());
const _: () =
    assert!(core::mem::offset_of!(TrapFrame, stval) == 35 * core::mem::size_of::<usize>());

extern "C" {
    fn trap_entry();
}

/// Current `time` counter (mtime), 64-bit.
#[cfg(target_arch = "riscv64")]
pub fn rdtime() -> u64 {
    let t: u64;
    unsafe { asm!("rdtime {}", out(reg) t, options(nomem, nostack)) };
    t
}

/// RP2350: read the shared SIO mtime directly - machine mode has full
/// MMIO access, so no shadow clock is needed.
#[cfg(all(target_arch = "riscv32", rp2350))]
pub fn rdtime() -> u64 {
    crate::board::rdtime64()
}

/// Low 32 bits of mtime via the `time` CSR. On RV32 the CSR only
/// exposes the low half; `refresh_time()` reconstructs the 64-bit value.
#[cfg(all(target_arch = "riscv32", not(rp2350)))]
#[inline]
fn rdtime32() -> u32 {
    let t: u32;
    unsafe { asm!("rdtime {}", out(reg) t, options(nomem, nostack)) };
    t
}

/// RV32 64-bit time: the per-hart shadow, refreshed on every tick.
///
/// S-mode cannot read the CLINT mtime MMIO on QEMU virt (OpenSBI keeps
/// the CLINT M-mode only), and the RV32 `time` CSR only exposes the low
/// 32 bits. Each hart therefore keeps its own 64-bit shadow in
/// `Cpu::now_lo`/`now_hi`: the tick handler refreshes it and detects the
/// 2^32 wrap by comparing the new low half against the previous one.
/// Ticks are 10 ms apart while the wrap is ~429 s apart, so at most one
/// wrap can occur between refreshes and detection is exact.
///
/// Concurrency: single writer (this hart's tick handler) and same-hart
/// readers only. The writer stores the low word before the high word;
/// readers retry while the low word changes mid-read, which cannot
/// observe a high word from a newer refresh than the low word.
#[cfg(all(target_arch = "riscv32", not(rp2350)))]
pub fn rdtime() -> u64 {
    let cpu = this_cpu();
    loop {
        let lo1 = cpu.now_lo.load(Ordering::Relaxed);
        let hi = cpu.now_hi.load(Ordering::Relaxed);
        let lo2 = cpu.now_lo.load(Ordering::Relaxed);
        if lo1 == lo2 {
            return ((hi as u64) << 32) | lo1 as u64;
        }
    }
}

/// Seed/refresh this hart's 64-bit time shadow from the `time` CSR.
#[cfg(all(target_arch = "riscv32", not(rp2350)))]
fn refresh_time() {
    let cpu = this_cpu();
    let lo = rdtime32();
    let prev_lo = cpu.now_lo.load(Ordering::Relaxed);
    // Store the low word first so a concurrent lo-hi-lo reader can never
    // pair a new high word with an old low word (see rdtime()).
    cpu.now_lo.store(lo, Ordering::Relaxed);
    if lo < prev_lo {
        // mtime wrapped since this hart's last refresh
        let hi = cpu.now_hi.load(Ordering::Relaxed);
        cpu.now_hi.store(hi.wrapping_add(1), Ordering::Relaxed);
    }
}

pub fn init_trap_vector() {
    #[cfg(rp2350)]
    unsafe {
        asm!(
            "csrw mtvec, {}",
            in(reg) trap_entry as usize,
            options(nomem, nostack)
        );
    }
    #[cfg(not(rp2350))]
    unsafe {
        asm!(
            "csrw stvec, {}",
            in(reg) trap_entry as usize,
            options(nomem, nostack)
        );
    }
}

pub fn init_timer() {
    #[cfg(rp2350)]
    {
        // Machine mode, no SBI: the platform timer drives the standard
        // RISC-V machine timer interrupt (mip.MTIP -> mcause 7), armed
        // here against this core's core-local mtimecmp. Also enable the
        // inter-processor interrupt (the SIO doorbell, xh3irq source 26
        // -> mcause 11), then let machine interrupts run.
        crate::board::timer_init();
        crate::board::ipi_init();
        crate::board::set_mtimecmp(rdtime() + TICK_INTERVAL);
        unsafe {
            asm!("csrsi mstatus, 8", options(nomem, nostack));
        }
    }
    #[cfg(not(rp2350))]
    {
        // RV32: seed this hart's shadow before computing the first deadline
        // (the shadow starts at 0 and rdtime() would otherwise return it).
        #[cfg(target_arch = "riscv32")]
        refresh_time();
        sbi::set_timer(rdtime() + TICK_INTERVAL);
        // Enable SSIE (IPI) and STIE (timer).
        unsafe {
            asm!(
                "csrs sie, {}",
                in(reg) (1usize << 1) | (1usize << 5),
                options(nomem, nostack)
            );
        }
    }
}

/// Called from asm/trap.S with a0 = pointer to the trap frame.
#[no_mangle]
pub extern "C" fn trap_handler(frame: &mut TrapFrame) {
    let scause = frame.scause;
    let is_interrupt = (scause as isize) < 0;

    if is_interrupt {
        #[cfg(rp2350)]
        {
            match scause & 0xff {
                // Standard RISC-V machine timer interrupt (mcause 7). MTIP
                // is level-sensitive: re-arming mtimecmp below is what
                // clears it.
                7 => {
                    let now = rdtime();
                    crate::board::set_mtimecmp(now + TICK_INTERVAL);
                    this_cpu().ticks.fetch_add(1, Ordering::Relaxed);
                    // Fire expired kernel timers: deferred callbacks are
                    // queued for the bottom half, task_sleep wakeups run
                    // inline here (see timers::on_tick).
                    crate::timers::on_tick(now);
                    crate::embassy_compat::on_tick();
                    this_cpu().need_resched.store(true, Ordering::Relaxed);
                }
                // Machine external interrupt (mcause 11) through the
                // Hazard3 xh3irq array. The doorbell is handled inline; any
                // other source goes through the IRQ registry, whose handler
                // must clear the device.
                11 => {
                    let Some(src) = crate::board::ipi_claim() else {
                        // A level-sensitive source deasserted before the
                        // claim. There is nothing left to dispatch.
                        return;
                    };
                    if src == crate::board::SIO_IRQ_BELL {
                        if crate::board::ipi_take() != 0 {
                            this_cpu().need_resched.store(true, Ordering::Relaxed);
                        }
                    } else if !crate::irq::dispatch(src) {
                        panic!("unhandled external IRQ source: {src}");
                    }
                }
                other => panic!("unexpected interrupt: cause={other:#x}"),
            }
        }
        #[cfg(not(rp2350))]
        {
            match scause & 0xff {
                // Supervisor software interrupt: IPI (wakeup/preempt).
                1 => unsafe {
                    asm!("csrci sip, 2", options(nomem, nostack));
                    // TLB shootdown acks only exist where paging is enabled.
                    #[cfg(target_arch = "riscv64")]
                    crate::paging::handle_shootdown_ipi();
                    this_cpu().need_resched.store(true, Ordering::Relaxed);
                },
                // Supervisor timer interrupt.
                5 => {
                    #[cfg(target_arch = "riscv32")]
                    refresh_time();
                    let now = rdtime();
                    sbi::set_timer(now + TICK_INTERVAL);
                    this_cpu().ticks.fetch_add(1, Ordering::Relaxed);
                    // Fire expired kernel timers: deferred callbacks are
                    // queued for the bottom half, task_sleep wakeups run
                    // inline here (see timers::on_tick).
                    crate::timers::on_tick(now);
                    crate::embassy_compat::on_tick();
                    this_cpu().need_resched.store(true, Ordering::Relaxed);
                }
                other => panic!("unexpected interrupt: cause={other:#x}"),
            }
        }
    } else {
        panic!(
            "unexpected exception: scause={:#x} sepc={:#x} stval={:#x}",
            scause, frame.sepc, frame.stval
        );
    }

    // Linux-style: preempt at trap exit if needed. schedule() switches
    // stacks, so the trap frame stays on this task's kernel stack.
    if this_cpu().need_resched.load(Ordering::Relaxed) {
        crate::sched::schedule();
    }
}
