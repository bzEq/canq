//! SMP application-processor bring-up through Limine's MP handoff, ending in
//! each AP's scheduler idle loop.

use core::arch::global_asm;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::LAPIC_MMIO_BASE;
use crate::{apic, cpu, gdt, idt, page_table, percpu, trace, MpInfo};

static AP_ONLINE: AtomicU64 = AtomicU64::new(0);

global_asm!(
    r#"
    .section .text
    .global ap_entry
ap_entry:
    mov rax, [rdi + 24]       // MpInfo.extra_argument
    imul rax, rax, 16384
    lea rdx, [rip + ap_stacks]
    add rdx, rax
    add rdx, 16384
    mov rsp, rdx
    mov rsi, rdx              // stack top for ap_main
    call ap_main
1:
    cli
    hlt
    jmp 1b

    .section .bss
    .align 16
ap_stacks:
    .skip 16 * 16384
"#
);

extern "C" {
    fn ap_entry();
}

/// Release the APs parked by Limine and wait until they have switched to the
/// shared kernel PML4 and initialized their per-CPU state.
///
/// # Safety
/// Must run after the GDT/TSS/IDT and kernel PML4 are ready, and while the
/// Limine MP structures are still accessible.
pub unsafe fn start_aps(cpus: *mut *mut MpInfo, count: u64, bsp_lapic_id: u32) -> u64 {
    if cpus.is_null() || count < 2 {
        return 0;
    }

    let mut index = 1usize;
    let mut expected = 0u64;

    for i in 0..count as usize {
        let info = *cpus.add(i);
        if info.is_null() {
            continue;
        }
        if (*info).lapic_id == bsp_lapic_id {
            continue;
        }
        if index >= percpu::MAX_CPUS {
            break;
        }

        let pc = percpu::get(index);
        (*pc).user_rsp = 0;
        (*pc).kernel_rsp = 0; // set by ap_main from the trampoline stack
        (*pc).cpu_index = index as u64;
        (*pc).lapic_id = (*info).lapic_id as u64;
        (*pc).apic_base = LAPIC_MMIO_BASE;
        (*pc).online = 0;
        (*pc).ipi_count = 0;

        (*info).extra_argument = index as u64;
        let goto = AtomicU64::from_ptr(ptr::addr_of_mut!((*info).goto_address));
        goto.store(ap_entry as usize as u64, Ordering::Release);

        index += 1;
        expected += 1;
    }

    let tsc_start = cpu::rdtsc();
    while AP_ONLINE.load(Ordering::SeqCst) < expected {
        if cpu::rdtsc().wrapping_sub(tsc_start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    AP_ONLINE.load(Ordering::SeqCst)
}

pub fn online() -> u64 {
    AP_ONLINE.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn ap_main(info: *mut MpInfo, stack_top: u64) -> ! {
    let index = unsafe { (*info).extra_argument as usize };
    let lapic_id = unsafe { (*info).lapic_id };
    let pc = percpu::get(index);

    unsafe {
        (*pc).kernel_rsp = stack_top;
        (*pc).cpu_index = index as u64;
        (*pc).lapic_id = lapic_id as u64;
        (*pc).apic_base = LAPIC_MMIO_BASE;
        (*pc).online = 0;
        (*pc).ipi_count = 0;

        // Read all Limine MP data before leaving the boot address space.
        cpu::switch_to_kernel_pml4(page_table::kernel_root());
        gdt::load();
        gdt::set_tss_rsp0(index, stack_top);
        gdt::load_tr(index);
        crate::user::setup_syscall_msrs();
        idt::load();
        percpu::set_gs_base(pc as u64);
        percpu::set_kernel_gs_base(0);
        apic::init_ap();

        crate::task::init_ap(index, stack_top);

        (*pc).online = 1;
        trace::record(trace::SMP_ONLINE, index as u64, lapic_id as u64, 0);
    }
    AP_ONLINE.fetch_add(1, Ordering::SeqCst);
    cpu::interrupts_enable();

    crate::task::idle();
}
