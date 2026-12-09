//! Per-CPU state.  The first implementation keeps it in `.bss`; the layout is
//! fixed so the syscall entry stub can address fields through GS.

use core::arch::asm;

use crate::cpu::{rdmsr, wrmsr};
use crate::sync::SyncUnsafeCell;

pub const MAX_CPUS: usize = 16;
pub const KERNEL_STACK_SIZE: usize = 16 * 1024;
pub const DOUBLE_FAULT_STACK_SIZE: usize = 8 * 1024;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct KernelStack([u8; KERNEL_STACK_SIZE]);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct DoubleFaultStack([u8; DOUBLE_FAULT_STACK_SIZE]);

/// Field offsets are part of the syscall ABI (`gs:0` = user_rsp,
/// `gs:8` = kernel_rsp).  Keep them first.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PerCpu {
    pub user_rsp: u64,    // 0
    pub kernel_rsp: u64,  // 8
    pub cpu_index: u64,   // 16
    pub lapic_id: u64,    // 24
    pub apic_base: u64,   // 32
    pub online: u64,      // 40
    pub ipi_count: u64,   // 48
    pub current_as: u64,  // 56
    pub timer_ticks: u64, // 64
    /// Task index for the local fast path; see [`current_task`].  Kept after
    /// the syscall ABI fields so `gs:0`/`gs:8` do not move.
    pub current_task: u64, // 72
}

impl PerCpu {
    pub const EMPTY: Self = Self {
        user_rsp: 0,
        kernel_rsp: 0,
        cpu_index: 0,
        lapic_id: 0,
        apic_base: 0,
        online: 0,
        ipi_count: 0,
        current_as: 0,
        timer_ticks: 0,
        current_task: 0,
    };
}

const _: () = {
    assert!(core::mem::offset_of!(PerCpu, user_rsp) == 0);
    assert!(core::mem::offset_of!(PerCpu, kernel_rsp) == 8);
    assert!(core::mem::offset_of!(PerCpu, current_task) == 72);
};

static PERCPU: SyncUnsafeCell<[PerCpu; MAX_CPUS]> = SyncUnsafeCell::new([PerCpu::EMPTY; MAX_CPUS]);

static BSP_STACK: SyncUnsafeCell<KernelStack> =
    SyncUnsafeCell::new(KernelStack([0; KERNEL_STACK_SIZE]));

static IST_STACKS: SyncUnsafeCell<[DoubleFaultStack; MAX_CPUS]> =
    SyncUnsafeCell::new([DoubleFaultStack([0; DOUBLE_FAULT_STACK_SIZE]); MAX_CPUS]);

pub fn get(index: usize) -> *mut PerCpu {
    assert!(index < MAX_CPUS, "per-CPU index out of range");
    // Safety: the array is statically sized and the index is checked.
    unsafe { PERCPU.get().cast::<PerCpu>().add(index) }
}

pub fn bsp_kernel_stack_top() -> u64 {
    BSP_STACK.get() as u64 + KERNEL_STACK_SIZE as u64
}

pub fn double_fault_stack_top(index: usize) -> u64 {
    assert!(index < MAX_CPUS, "per-CPU IST index out of range");
    // Safety: the array is statically sized and the index is checked.
    unsafe {
        IST_STACKS.get().cast::<DoubleFaultStack>().add(index) as u64
            + DOUBLE_FAULT_STACK_SIZE as u64
    }
}

pub unsafe fn set_gs_base(value: u64) {
    wrmsr(0xc000_0101, value);
}

pub unsafe fn set_kernel_gs_base(value: u64) {
    wrmsr(0xc000_0102, value);
}

/// Current CPU's per-CPU block from the kernel GS base.
pub unsafe fn current() -> *mut PerCpu {
    rdmsr(0xc000_0101) as *mut PerCpu
}

/// Current task index, read with one GS-relative load.  Registers are
/// per-CPU, so this value follows the CPU the task is running on without a
/// separate `this_cpu()` + array lookup.
#[inline]
pub unsafe fn current_task() -> usize {
    let index: usize;
    asm!(
        "mov {}, gs:[{}]",
        out(reg) index,
        const core::mem::offset_of!(PerCpu, current_task),
    );
    index
}
