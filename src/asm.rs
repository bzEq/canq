use crate::sched::Task;

core::arch::global_asm!(include_str!("asm/boot.S"));
core::arch::global_asm!(include_str!("asm/trap.S"));
core::arch::global_asm!(include_str!("asm/switch.S"));

#[allow(improper_ctypes)]
extern "C" {
    /// First activation trampoline (switch.S).
    pub fn first_switch();
    /// Save callee-saved state, switch stacks, restore callee-saved state.
    pub fn __switch_to(prev: *mut Task, next: *mut Task) -> *mut Task;
    /// SBI HSM entry for secondary harts (boot.S).
    pub fn secondary_entry();
}
