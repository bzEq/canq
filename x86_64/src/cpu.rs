//! CPU helpers shared by the boot path, SMP bring-up and user entry.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

#[inline]
pub unsafe fn outb(port: u16, value: u8) {
    asm!(
        "out dx, al",
        in("dx") port,
        in("al") value,
        options(nomem, nostack, preserves_flags)
    );
}

#[inline]
pub unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    asm!(
        "in al, dx",
        out("al") value,
        in("dx") port,
        options(nomem, nostack, preserves_flags)
    );
    value
}

#[inline]
pub unsafe fn outw(port: u16, value: u16) {
    asm!(
        "out dx, ax",
        in("dx") port,
        in("ax") value,
        options(nomem, nostack, preserves_flags)
    );
}

#[inline]
pub unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    asm!(
        "in ax, dx",
        out("ax") value,
        in("dx") port,
        options(nomem, nostack, preserves_flags)
    );
    value
}

#[inline]
pub unsafe fn outl(port: u16, value: u32) {
    asm!(
        "out dx, eax",
        in("dx") port,
        in("eax") value,
        options(nomem, nostack, preserves_flags)
    );
}

#[inline]
pub unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    asm!(
        "in eax, dx",
        out("eax") value,
        in("dx") port,
        options(nomem, nostack, preserves_flags)
    );
    value
}

pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    ((hi as u64) << 32) | lo as u64
}

pub fn halt() -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

pub unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    asm!(
        "rdmsr",
        in("ecx") msr,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack)
    );
    ((hi as u64) << 32) | lo as u64
}

pub unsafe fn wrmsr(msr: u32, value: u64) {
    asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") value as u32,
        in("edx") (value >> 32) as u32,
        options(nomem, nostack)
    );
}

pub unsafe fn read_cr0() -> u64 {
    let value: u64;
    asm!("mov {}, cr0", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

pub unsafe fn write_cr0(value: u64) {
    asm!("mov cr0, {}", in(reg) value, options(nomem, nostack, preserves_flags));
}

pub unsafe fn read_cr2() -> u64 {
    let value: u64;
    asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

/// Invalidate the TLB entry for one virtual address on the current CPU.
pub fn invlpg(va: u64) {
    unsafe {
        asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags));
    }
}

pub unsafe fn read_cr3() -> u64 {
    let value: u64;
    asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

pub unsafe fn write_cr3(value: u64) {
    asm!("mov cr3, {}", in(reg) value, options(nomem, nostack, preserves_flags));
}

pub unsafe fn read_fs_base() -> u64 {
    rdmsr(0xc000_0100)
}

pub unsafe fn write_fs_base(base: u64) {
    wrmsr(0xc000_0100, base);
}

pub unsafe fn read_cr4() -> u64 {
    let value: u64;
    asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

pub unsafe fn write_cr4(value: u64) {
    asm!("mov cr4, {}", in(reg) value, options(nomem, nostack, preserves_flags));
}

pub fn interrupts_enable() {
    unsafe {
        asm!("sti", options(nomem, nostack, preserves_flags));
    }
}

pub fn interrupts_disable() {
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

pub fn interrupts_enabled() -> bool {
    let flags: u64;
    unsafe {
        asm!("pushfq", "pop {}", out(reg) flags);
    }
    flags & (1 << 9) != 0
}

/// Save RFLAGS, then disable interrupts.  Returns the previous RFLAGS.
pub unsafe fn interrupt_save_disable() -> u64 {
    let flags: u64;
    asm!("pushfq", "pop {}", "cli", out(reg) flags);
    flags
}

/// Restore RFLAGS saved by `interrupt_save_disable`.
pub unsafe fn interrupt_restore(flags: u64) {
    asm!("push {}", "popfq", in(reg) flags);
}

/// Mask all legacy 8259 PIC IRQs; the IOAPIC is the interrupt controller.
pub unsafe fn mask_pic() {
    outb(0x21, 0xff);
    outb(0xa1, 0xff);
}

pub fn cpu_has_nx() -> bool {
    unsafe { core::arch::x86_64::__cpuid(0x8000_0001).edx & (1 << 20) != 0 }
}

pub fn cpu_has_1g_pages() -> bool {
    unsafe { core::arch::x86_64::__cpuid(0x8000_0001).edx & (1 << 26) != 0 }
}

pub fn cpu_has_syscall() -> bool {
    unsafe { core::arch::x86_64::__cpuid(0x8000_0001).edx & (1 << 11) != 0 }
}

pub fn cpu_has_smep() -> bool {
    unsafe { core::arch::x86_64::__cpuid(7).ebx & (1 << 7) != 0 }
}

pub fn cpu_has_smap() -> bool {
    unsafe { core::arch::x86_64::__cpuid(7).ebx & (1 << 20) != 0 }
}

static SMAP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// True once at least one CPU enabled CR4.SMAP at boot.  The machine is
/// homogeneous, so the flag can guard `stac`/`clac` on every CPU.
pub fn smap_active() -> bool {
    SMAP_ACTIVE.load(Ordering::Relaxed)
}

/// Allow supervisor accesses to user pages for the next copy.
#[inline]
pub unsafe fn stac() {
    asm!("stac", options(nomem, nostack, preserves_flags));
}

/// Revoke the SMAP override set by [`stac`].
#[inline]
pub unsafe fn clac() {
    asm!("clac", options(nomem, nostack, preserves_flags));
}

pub unsafe fn enable_nx_wp() {
    const EFER_MSR: u32 = 0xc000_0080;
    const EFER_NXE: u64 = 1 << 11;

    let efer = rdmsr(EFER_MSR);
    wrmsr(EFER_MSR, efer | EFER_NXE);

    let cr0 = read_cr0();
    write_cr0(cr0 | (1 << 16)); // CR0.WP
}

/// Enable the x86_64 baseline floating-point/SSE state on this CPU.
///
/// Rust user code uses SSE registers for block copies and zeroing, so CR4
/// must advertise OSFXSR/OSXMMEXCPT and CR0 must not set EM or TS.
pub unsafe fn enable_sse() {
    let cr0 = read_cr0();
    let cr0 = (cr0 | (1 << 1)) & !((1 << 2) | (1 << 3)); // MP, clear EM/TS
    write_cr0(cr0);

    let cr4 = read_cr4();
    write_cr4(cr4 | (1 << 9) | (1 << 10)); // OSFXSR, OSXMMEXCPT
}

/// Switch to the final kernel PML4 without an identity map.
///
/// Clearing PGE first flushes global TLB entries on Intel, so no bootloader
/// translation survives the CR3 write.
pub unsafe fn switch_to_kernel_pml4(root: u64) {
    enable_nx_wp();
    enable_sse();

    let mut cr4 = read_cr4();
    cr4 &= !(1 << 7); // PGE; 1 -> 0 flushes all TLB entries.
    write_cr4(cr4);

    write_cr3(root);

    cr4 |= 1 << 7; // PGE
    if cpu_has_smep() {
        cr4 |= 1 << 20;
    }
    if cpu_has_smap() {
        cr4 |= 1 << 21;
        SMAP_ACTIVE.store(true, Ordering::Relaxed);
    }
    write_cr4(cr4);
}

/// x86_64 binding for the shared CPU primitives.
pub struct X86Cpu;

impl canq_common::cpu::CpuOps for X86Cpu {
    type IrqState = u64;

    fn current_cpu() -> usize {
        unsafe { (*crate::percpu::current()).cpu_index as usize }
    }

    fn irq_save() -> Self::IrqState {
        unsafe { crate::cpu::interrupt_save_disable() }
    }

    fn irq_restore(state: Self::IrqState) {
        unsafe { crate::cpu::interrupt_restore(state) }
    }

    fn irqs_enabled() -> bool {
        crate::cpu::interrupts_enabled()
    }

    fn wait_for_interrupt() {
        unsafe {
            // `sti` takes effect after the following instruction, so `hlt`
            // runs with interrupts enabled; the saved flags then restore the
            // caller's interrupt state.
            asm!("pushfq", "sti", "hlt", "popfq");
        }
    }

    fn halt() -> ! {
        crate::cpu::halt()
    }

    fn flush_tlb_all() {
        unsafe {
            let root = crate::cpu::read_cr3();
            crate::cpu::write_cr3(root);
        }
    }

    fn flush_tlb_page(address: u64) {
        crate::cpu::invlpg(address);
    }

    fn send_reschedule_ipi(cpu: usize) -> bool {
        if cpu >= crate::percpu::MAX_CPUS {
            return false;
        }
        let pc = crate::percpu::get(cpu);
        unsafe {
            if (*pc).online == 0 {
                return false;
            }
            crate::apic::send_ipi_to((*pc).lapic_id as u8, crate::apic::RESCHEDULE_VECTOR);
        }
        true
    }
}
