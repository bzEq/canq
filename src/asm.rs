core::arch::global_asm!(include_str!("asm/boot.S"));
core::arch::global_asm!(include_str!("asm/trap.S"));
core::arch::global_asm!(include_str!("asm/switch.S"));
core::arch::global_asm!(include_str!("asm/fpu.S"));

#[allow(improper_ctypes)]
extern "C" {
    /// First activation trampoline (switch.S).
    pub fn first_switch();
    /// Save callee-saved state, switch stacks, restore callee-saved state.
    /// Arguments point at the saved stack slots (`TaskData.sp`).
    pub fn __switch_to(prev_sp: *mut usize, next_sp: *const usize);
    /// SBI HSM entry for secondary harts (boot.S).
    pub fn secondary_entry();
    /// Save f0..f31 and fcsr into a 33-word buffer.
    pub fn fpu_save(state: *mut u64);
    /// Restore f0..f31 and fcsr from a 33-word buffer.
    pub fn fpu_restore(state: *const u64);
}
