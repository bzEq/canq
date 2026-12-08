//! Minimal ring-3 test: build a user PML4, enter user mode, and handle a
//! write syscall followed by an exit syscall.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{HHDM_BASE, KERNEL_BASE, USER_CODE_BASE, USER_DATA_BASE, USER_STACK_TOP};
use crate::mm::{AddressSpace, PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::page_table::{
    copy_kernel_half, walk, zero_frame, FrameSource, PageTableBuilder, PTE_ADDR_MASK, PTE_COW,
    PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITE,
};
use crate::sync::SyncUnsafeCell;
use crate::{console, cpu, gdt, trace};

const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_FMASK: u32 = 0xc000_0084;
const EFER_SCE: u64 = 1;

static USER_AS: SyncUnsafeCell<AddressSpace> = SyncUnsafeCell::new(AddressSpace::EMPTY);
static SHADOW_AS: SyncUnsafeCell<AddressSpace> = SyncUnsafeCell::new(AddressSpace::EMPTY);
static USER_EXITS: AtomicU64 = AtomicU64::new(0);

// The syscall ABI is intentionally tiny:
//   rax = 1: write the byte in rdi
//   rax = 2: exit and halt
//
// The delay loop before the first syscall keeps the CPU in ring 3 long enough
// for the 100 Hz LAPIC timer to interrupt it, exercising TSS.RSP0 and the
// user-mode interrupt entry path.  The two data-page stores exercise the COW
// fault path: the first store copies the page, the second only proves the PTE
// is writable again.
const USER_CODE: [u8; 41] = [
    0xb9, 0x00, 0x00, 0x00, 0x04, // mov ecx, 0x04000000
    0xff, 0xc9, // dec ecx
    0x75, 0xfc, // jnz -4
    0xb8, 0x00, 0x00, 0x60, 0x00, // mov eax, 0x600000
    0xc6, 0x00, 0x41, // mov byte [rax], 0x41
    0xc6, 0x00, 0x42, // mov byte [rax], 0x42
    0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
    0xbf, b'U', 0x00, 0x00, 0x00, // mov edi, 'U'
    0x0f, 0x05, // syscall
    0xb8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2
    0x0f, 0x05, // syscall
    0xeb, 0xfe, // jmp $
];

/// Layout of the values pushed by syscall_entry, in increasing memory order.
#[repr(C)]
pub(crate) struct SyscallFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbx: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    user_rip: u64,
    user_rflags: u64,
    user_rsp: u64,
}

const _: () = {
    assert!(core::mem::offset_of!(SyscallFrame, rdi) == 10 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, rax) == 14 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rip) == 15 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rflags) == 16 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rsp) == 17 * 8);
};

global_asm!(
    r#"
    .section .text
    .global syscall_entry
syscall_entry:
    swapgs
    mov gs:[0], rsp
    mov rsp, gs:[8]

    push qword ptr gs:[0]
    push r11
    push rcx
    push rax
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push rbx
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    mov rbp, rsp
    mov rdi, rsp
    call syscall_dispatch
    mov rsp, rbp

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbx
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rax
    pop rcx
    pop r11

    mov rdx, 0x7fffffffffff
    cmp rcx, rdx
    ja 2f

    pop rsp
    swapgs
    sysretq

2:
    mov rdi, rcx
    call syscall_bad_rip
    hlt
    jmp 2b
"#
);

extern "C" {
    fn syscall_entry();
}

#[no_mangle]
pub extern "C" fn syscall_dispatch(frame: *mut SyscallFrame) {
    let frame = unsafe { &mut *frame };
    trace::record(trace::SYSCALL_ENTER, frame.rax, frame.rdi, 0);
    match frame.rax {
        1 => {
            console::putc(frame.rdi as u8);
            frame.rax = 0;
            trace::record(trace::SYSCALL_EXIT, 1, frame.rax, 0);
        }
        2 => {
            trace::record(trace::SYSCALL_EXIT, 2, 0, 0);
            crate::println!();
            USER_EXITS.fetch_add(1, Ordering::Release);
            crate::task::exit_current();
        }
        nr => {
            trace::record(trace::SYSCALL_EXIT, nr, u64::MAX, 0);
            crate::println!("canq-x86: unknown syscall {nr}");
            cpu::halt();
        }
    }
}

#[no_mangle]
pub extern "C" fn syscall_bad_rip(rip: u64) -> ! {
    crate::println!("canq-x86: bad sysret RIP {rip:#x}");
    cpu::halt()
}

/// Program this CPU's syscall entry MSRs.
///
/// # Safety
/// The GDT must already be loaded with the kernel/user selectors.
unsafe fn setup_syscall_msrs() {
    cpu::wrmsr(
        MSR_STAR,
        ((gdt::KERNEL_DS as u64) << 48) | ((gdt::KERNEL_CS as u64) << 32),
    );
    cpu::wrmsr(MSR_LSTAR, syscall_entry as usize as u64);
    cpu::wrmsr(MSR_FMASK, 0x40700);
    let efer = cpu::rdmsr(0xc000_0080);
    cpu::wrmsr(0xc000_0080, efer | EFER_SCE);
}

/// Enter ring 3 on the current task's kernel stack.
///
/// # Safety
/// The current CR3 must be the task's root, the GDT/TSS must be loaded, and
/// the per-CPU GS base must hold the kernel per-CPU pointer.
pub unsafe fn enter_user(rip: u64, rsp: u64) -> ! {
    setup_syscall_msrs();
    asm!(
        "mov ds, ax",
        "mov es, ax",
        in("ax") gdt::USER_DS_RPL3,
        options(nomem, nostack, preserves_flags)
    );
    asm!(
        "push {ss}",
        "push {rsp}",
        "push {rflags}",
        "push {cs}",
        "push {rip}",
        "swapgs",
        "iretq",
        ss = in(reg) gdt::USER_DS_RPL3 as u64,
        rsp = in(reg) rsp,
        rflags = in(reg) 0x202u64,
        cs = in(reg) gdt::USER_CS_RPL3 as u64,
        rip = in(reg) rip,
    );

    loop {
        core::hint::spin_loop();
    }
}

/// Build two user address spaces, schedule ring-3 tasks on the BSP, and
/// report the COW/preemption results after both exit.
///
/// # Safety
/// Must run with the kernel PML4 active, the GDT/TSS/IDT ready, and the BSP
/// per-CPU state initialized.
pub unsafe fn run(source: &mut dyn FrameSource, kernel_root: u64) -> ! {
    if !cpu::cpu_has_syscall() {
        crate::println!("canq-x86: CPU does not support SYSCALL/SYSRET");
        cpu::halt();
    }
    let stats_before = crate::frames::stats();

    let user_root = crate::frames::alloc_frame().expect("out of frames for user page table");
    zero_frame(HHDM_BASE, user_root);
    copy_kernel_half(user_root, kernel_root, HHDM_BASE);

    let code_frame = crate::frames::alloc_frame().expect("out of frames for user code");
    zero_frame(HHDM_BASE, code_frame);
    ptr::copy_nonoverlapping(
        USER_CODE.as_ptr(),
        (HHDM_BASE + code_frame) as *mut u8,
        USER_CODE.len(),
    );

    let stack_lo = crate::frames::alloc_frame().expect("out of frames for user stack");
    let stack_hi = crate::frames::alloc_frame().expect("out of frames for user stack");
    zero_frame(HHDM_BASE, stack_lo);
    zero_frame(HHDM_BASE, stack_hi);

    let data_frame = crate::frames::alloc_frame().expect("out of frames for user data");
    zero_frame(HHDM_BASE, data_frame);

    let mut user_pt = PageTableBuilder::from_root(HHDM_BASE, source, user_root, false);
    user_pt.map_4k(USER_CODE_BASE, code_frame, PTE_PRESENT | PTE_USER);
    user_pt.map_4k(
        USER_DATA_BASE,
        data_frame,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_STACK_TOP - 2 * crate::page_table::PAGE_SIZE,
        stack_lo,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_STACK_TOP - crate::page_table::PAGE_SIZE,
        stack_hi,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    let user_pages = user_pt.pages_4k();
    drop(user_pt);

    let code = walk(user_root, USER_CODE_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("user code is not mapped"));
    assert!(code.flags & PTE_USER != 0);
    assert!(code.flags & PTE_WRITE == 0);
    assert!(code.flags & PTE_NX == 0);

    let data = walk(user_root, USER_DATA_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("user data is not mapped"));
    assert!(data.flags & PTE_USER != 0);
    assert!(data.flags & PTE_WRITE != 0);
    assert!(data.flags & PTE_NX != 0);

    let stack = walk(
        user_root,
        USER_STACK_TOP - crate::page_table::PAGE_SIZE,
        HHDM_BASE,
    )
    .unwrap_or_else(|| panic!("user stack is not mapped"));
    assert!(stack.flags & PTE_USER != 0);
    assert!(stack.flags & PTE_WRITE != 0);
    assert!(stack.flags & PTE_NX != 0);

    let kernel_in_user = walk(user_root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from user PML4"));
    let kernel_in_kernel = walk(kernel_root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from kernel PML4"));
    assert_eq!(kernel_in_user.phys, kernel_in_kernel.phys);
    assert_eq!(kernel_in_user.flags & PTE_USER, 0);

    let as_ptr = USER_AS.get();
    *as_ptr = AddressSpace::EMPTY;
    (*as_ptr).root = user_root;
    (*as_ptr).add_vma(
        USER_CODE_BASE,
        USER_CODE_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_EXEC,
    );
    (*as_ptr).add_vma(
        USER_DATA_BASE,
        USER_DATA_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_WRITE,
    );
    (*as_ptr).add_vma(
        USER_STACK_TOP - 2 * crate::page_table::PAGE_SIZE,
        USER_STACK_TOP,
        PROT_READ | PROT_WRITE,
    );

    let shadow = SHADOW_AS.get();
    *shadow = AddressSpace::EMPTY;
    assert!(
        (*as_ptr).fork_copy(source, &mut *shadow),
        "user fork_copy failed"
    );

    let user_rsp = USER_STACK_TOP - 16;
    let child_cpu = if crate::smp::online() > 0 { 1 } else { 0 };
    let preempt_before = crate::task::preemptions();
    let ap_preempt_before = crate::task::cpu_preemptions(child_cpu);
    let cow_before = crate::mm::cow_faults();
    let exited_before = crate::task::exited();

    let parent_task = crate::task::spawn_user(USER_CODE_BASE, user_rsp, user_root, as_ptr);
    let child_task =
        crate::task::spawn_user_on(child_cpu, USER_CODE_BASE, user_rsp, (*shadow).root, shadow);
    crate::println!(
        "canq-x86: user PML4={user_root:#x} shadow={:#x} pages={user_pages} code={USER_CODE_BASE:#x} rsp={user_rsp:#x} tasks={parent_task},{child_task} cpus=0,{child_cpu}",
        (*shadow).root
    );
    crate::println!("canq-x86: entering user mode");

    while USER_EXITS.load(Ordering::Acquire) < 2 {
        crate::task::yield_now();
    }
    let start = cpu::rdtsc();
    while crate::task::exited().wrapping_sub(exited_before) < 2 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        crate::task::yield_now();
    }
    assert!(
        crate::task::exited().wrapping_sub(exited_before) >= 2,
        "user tasks were not reaped"
    );

    let user_preemptions = crate::task::preemptions() - preempt_before;
    let ap_user_preemptions =
        crate::task::cpu_preemptions(child_cpu).wrapping_sub(ap_preempt_before);
    let user_cow = crate::mm::cow_faults() - cow_before;
    assert!(user_preemptions > 0, "timer did not preempt the user tasks");
    if child_cpu != 0 {
        assert!(
            ap_user_preemptions > 0,
            "AP user task was not timer-preempted"
        );
    }
    assert_eq!(user_cow, 2, "unexpected user COW fault count");
    let user_smp = if child_cpu != 0 { "yes" } else { "no" };

    let parent_data =
        walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("parent data page missing");
    let child_data =
        walk((*shadow).root, USER_DATA_BASE, HHDM_BASE).expect("child data page missing");
    let parent_pa = parent_data.phys & PTE_ADDR_MASK;
    let child_pa = child_data.phys & PTE_ADDR_MASK;
    assert_ne!(parent_pa, child_pa, "COW pages were not isolated");
    assert!(parent_data.flags & PTE_WRITE != 0 && parent_data.flags & PTE_COW == 0);
    assert!(child_data.flags & PTE_WRITE != 0 && child_data.flags & PTE_COW == 0);
    assert_eq!(
        crate::frames::refs(data_frame),
        0,
        "original data frame still held"
    );
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + parent_pa) as *const u8),
        0x42
    );
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + child_pa) as *const u8),
        0x42
    );

    (*as_ptr).destroy();
    (*shadow).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "user task test leaked frames"
    );

    crate::println!(
        "canq-x86: user mode ok (exit syscall), lapic ticks={}, pit ticks={}, cow_faults={user_cow}, user_preemptions={user_preemptions}, ap_user_preemptions={ap_user_preemptions}, user_smp={user_smp}",
        crate::apic::ticks(),
        crate::apic::pit_ticks()
    );
    if trace::enabled() {
        trace::dump();
    }
    crate::println!("canq-x86: boot stage trace complete");
    cpu::halt()
}
