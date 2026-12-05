use crate::sched::Task;

// Per-XLEN assembly: the frame layouts (context switch, trap frame) and
// the load/store widths differ between RV64 and RV32; the Rust side
// parameterises on `size_of::<usize>()` / CTX_FRAME_SIZE accordingly.
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(include_str!("asm/boot.S"));
#[cfg(all(target_arch = "riscv32", not(rp2350)))]
core::arch::global_asm!(include_str!("asm/boot32.S"));
#[cfg(all(target_arch = "riscv32", rp2350))]
core::arch::global_asm!(include_str!("asm/boot_rp2350.S"));
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(include_str!("asm/trap.S"));
#[cfg(all(target_arch = "riscv32", not(rp2350)))]
core::arch::global_asm!(include_str!("asm/trap32.S"));
#[cfg(all(target_arch = "riscv32", rp2350))]
core::arch::global_asm!(include_str!("asm/trap_rp2350.S"));
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(include_str!("asm/switch.S"));
#[cfg(target_arch = "riscv32")]
core::arch::global_asm!(include_str!("asm/switch32.S"));

#[allow(improper_ctypes)]
extern "C" {
    /// First activation trampoline (switch.S).
    pub fn first_switch();
    /// Save callee-saved state, switch stacks, restore callee-saved state.
    pub fn __switch_to(prev: *mut Task, next: *mut Task) -> *mut Task;
    /// SBI HSM entry for secondary harts (boot.S).
    pub fn secondary_entry();
    /// Core 1 launch target on RP2350 (boot_rp2350.S); entered by the
    /// bootrom's wait_for_vector path after board::launch_core1's
    /// handshake.
    #[cfg(rp2350)]
    pub fn core1_entry();
}
