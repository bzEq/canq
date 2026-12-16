use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use crate::sched::Task;

/// Keep in sync with MAX_CPUS in asm/boot.S.
pub const MAX_CPUS: usize = 4;

/// Per-hart state. Pointed to by the `tp` register, like Linux/RISC-V
/// uses `tp` for `current`.
#[repr(C, align(64))]
pub struct Cpu {
    pub id: u32,
    pub online: AtomicBool,
    pub need_resched: AtomicBool,
    pub ticks: AtomicU64,
    pub current: AtomicPtr<Task>,
    /// Last task-free epoch observed at a scheduling point on this hart.
    pub task_epoch: AtomicU64,
    pub idle: AtomicPtr<Task>,
    /// Outgoing task of the current context switch, consumed by
    /// finish_task_switch() in the incoming context.
    pub prev_task: AtomicPtr<Task>,
}

// asm/trap.S reads Cpu.id at offset 0 to index TRAP_STATE.
const _: () = assert!(core::mem::offset_of!(Cpu, id) == 0);

impl Cpu {
    const fn new(id: u32) -> Self {
        Self {
            id,
            online: AtomicBool::new(false),
            need_resched: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            current: AtomicPtr::new(core::ptr::null_mut()),
            task_epoch: AtomicU64::new(0),
            idle: AtomicPtr::new(core::ptr::null_mut()),
            prev_task: AtomicPtr::new(core::ptr::null_mut()),
        }
    }
}

// All mutation is either per-hart or protected by the runqueue lock.
unsafe impl Sync for Cpu {}

pub static CPUS: [Cpu; MAX_CPUS] = [
    Cpu::new(0),
    Cpu::new(1),
    Cpu::new(2),
    Cpu::new(3),
];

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

/// Enable the FPU in S-mode and mark it Initial.  User traps restore their
/// own FS bits in `sstatus`; task switches save/restore the register file.
#[inline(always)]
pub fn enable_fpu() {
    unsafe {
        asm!(
            "csrs sstatus, {}",
            in(reg) crate::trap::SSTATUS_FS_INITIAL,
            options(nomem, nostack)
        );
    }
}

/// Disable supervisor interrupts, returning the old SIE bit (0 or 2).
pub fn irq_save() -> usize {
    let old: usize;
    // Do not mark this `nomem`: memory accesses must not move across the
    // point where interrupts are disabled, or a load of `cpu.current` can
    // be hoisted into the preemption window and observe the previous task.
    unsafe { asm!("csrrci {}, sstatus, 2", out(reg) old, options(nostack)) };
    old & 2
}

#[inline(always)]
pub fn irq_restore(flags: usize) {
    if flags & 2 != 0 {
        unsafe { asm!("csrsi sstatus, 2", options(nostack)) };
    }
}

#[inline(always)]
pub fn irqs_enabled() -> bool {
    let sstatus: usize;
    unsafe { asm!("csrr {}, sstatus", out(reg) sstatus, options(nomem, nostack)) };
    sstatus & 2 != 0
}

#[inline(always)]
pub fn enable_irqs() {
    unsafe { asm!("csrsi sstatus, 2", options(nostack)) };
}

#[inline(always)]
pub fn disable_irqs() {
    unsafe { asm!("csrci sstatus, 2", options(nostack)) };
}

#[inline(always)]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack)) };
}

/// RISC-V binding for the shared CPU primitives.
pub struct RiscvCpu;

impl canq_common::cpu::CpuOps for RiscvCpu {
    type IrqState = usize;

    fn current_cpu() -> usize {
        crate::cpu::this_cpu().id as usize
    }

    fn irq_save() -> Self::IrqState {
        crate::cpu::irq_save()
    }

    fn irq_restore(state: Self::IrqState) {
        crate::cpu::irq_restore(state);
    }

    fn irqs_enabled() -> bool {
        crate::cpu::irqs_enabled()
    }

    fn wait_for_interrupt() {
        crate::cpu::wfi();
    }

    fn halt() -> ! {
        loop {
            crate::cpu::wfi();
        }
    }

    fn flush_tlb_all() {
        crate::paging::flush_tlb();
    }

    fn flush_tlb_page(address: u64) {
        crate::paging::flush_page(address as usize);
    }

    fn send_reschedule_ipi(cpu: usize) -> bool {
        if cpu >= MAX_CPUS {
            return false;
        }
        crate::sbi::send_ipi(1usize << cpu);
        true
    }
}
