//! Minimal ring-3 test: build a user PML4, enter user mode, and handle a
//! write syscall followed by an exit syscall.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{
    HHDM_BASE, KERNEL_BASE, USER_CODE_BASE, USER_DATA_BASE, USER_REPORT_BASE, USER_STACK_TOP,
};
use crate::mm::{AddressSpace, PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::page_table::{
    copy_kernel_half, remap_4k, walk, zero_frame, FrameSource, PageTableBuilder, PAGE_SIZE,
    PTE_ADDR_MASK, PTE_COW, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITE,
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
//   rax = 3: remap the data page with a 0x43 marker and shoot down its TLB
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

global_asm!(
    r#"
    .section .rodata
    .global user_remap_code_start
    .global user_remap_code_end
user_remap_code_start:
    test rdi, rdi
    jz 2f

    // Reader: populate the TLB with the old mapping, then publish 0x42.
    mov eax, 0x600000
    mov dl, [rax]
    mov eax, 0x601000
    mov byte ptr [rax], 0x42

    mov ecx, 0x02000000
1:
    mov eax, 0x600000
    mov dl, [rax]
    cmp dl, 0x43
    je 3f
    dec ecx
    jnz 1b

    mov eax, 0x601000
    mov byte ptr [rax], 0xee
    mov eax, 1
    mov edi, 'F'
    syscall
    mov eax, 2
    syscall

3:
    mov eax, 0x601000
    mov byte ptr [rax], 0x43
    mov eax, 1
    mov edi, 'R'
    syscall
    mov eax, 2
    syscall

2:
    // Remapper: wait for the reader's first read and then remap the page.
    mov ecx, 0x04000000
4:
    mov eax, 0x601000
    cmp byte ptr [rax], 0x42
    je 5f
    dec ecx
    jnz 4b

    mov eax, 0x601000
    mov byte ptr [rax], 0xee
    mov eax, 1
    mov edi, 'T'
    syscall
    mov eax, 2
    syscall

5:
    mov eax, 3
    syscall
    mov eax, 1
    mov edi, 'M'
    syscall
    mov eax, 2
    syscall
6:
    jmp 6b
user_remap_code_end:
    .section .text
"#
);

extern "C" {
    static user_remap_code_start: u8;
    static user_remap_code_end: u8;
}

fn remap_code() -> &'static [u8] {
    unsafe {
        let start = &user_remap_code_start as *const u8;
        let end = &user_remap_code_end as *const u8;
        core::slice::from_raw_parts(start, end as usize - start as usize)
    }
}

global_asm!(
    r#"
    .section .rodata
    .global user_fork_code_start
    .global user_fork_code_end
user_fork_code_start:
    mov eax, 5
    syscall
    test rax, rax
    jz 2f

    // Parent: wait for the child, verify its status, then exec image 1.
    mov r12, rax
1:
    mov eax, 6
    mov rdi, -1
    mov esi, 0x600000
    xor edx, edx
    syscall
    cmp rax, r12
    jne 3f
    mov eax, dword ptr [0x600000]
    cmp eax, 42
    jne 3f
    mov eax, 1
    mov edi, 'K'
    syscall
    mov eax, 7
    mov edi, 1
    xor esi, esi
    syscall

3:
    mov eax, 1
    mov edi, 'F'
    syscall
    mov eax, 2
    mov edi, 99
    syscall

2:
    // Child: announce itself and exit with status 42.
    mov eax, 1
    mov edi, 'C'
    syscall
    mov eax, 2
    mov edi, 42
    syscall
user_fork_code_end:

    .global user_exec_code_start
    .global user_exec_code_end
user_exec_code_start:
    mov eax, 1
    mov edi, 'X'
    syscall
    mov eax, 2
    mov edi, 21
    syscall
user_exec_code_end:
    .section .text
"#
);

extern "C" {
    static user_fork_code_start: u8;
    static user_fork_code_end: u8;
    static user_exec_code_start: u8;
    static user_exec_code_end: u8;
}

fn fork_code() -> &'static [u8] {
    unsafe {
        let start = &user_fork_code_start as *const u8;
        let end = &user_fork_code_end as *const u8;
        core::slice::from_raw_parts(start, end as usize - start as usize)
    }
}

fn exec_code() -> &'static [u8] {
    unsafe {
        let start = &user_exec_code_start as *const u8;
        let end = &user_exec_code_end as *const u8;
        core::slice::from_raw_parts(start, end as usize - start as usize)
    }
}

fn image_code(id: u64) -> Option<&'static [u8]> {
    match id {
        0 => Some(&USER_CODE),
        1 => Some(exec_code()),
        2 => Some(fork_code()),
        3 => Some(remap_code()),
        _ => None,
    }
}

/// User register state captured at `fork`, restored in the child.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserContext {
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
    rip: u64,
    rflags: u64,
    rsp: u64,
}

global_asm!(
    r#"
    .section .text
    .global user_fork_trampoline
user_fork_trampoline:
    // rdi points at the UserContext; rbx keeps that pointer while the
    // remaining user registers are restored.
    mov rbx, rdi
    mov ax, {user_ds}
    mov ds, ax
    mov es, ax

    push {user_ds}
    push qword ptr [rbx + 136]
    push qword ptr [rbx + 128]
    push {user_cs}
    push qword ptr [rbx + 120]

    mov r15, [rbx + 0]
    mov r14, [rbx + 8]
    mov r13, [rbx + 16]
    mov r12, [rbx + 24]
    mov r11, [rbx + 32]
    mov r10, [rbx + 40]
    mov r9,  [rbx + 48]
    mov r8,  [rbx + 56]
    mov rbp, [rbx + 72]
    mov rsi, [rbx + 88]
    mov rdx, [rbx + 96]
    mov rcx, [rbx + 104]
    mov rdi, [rbx + 80]
    mov rax, [rbx + 112]
    mov rbx, [rbx + 64]
    swapgs
    iretq
"#,
    user_ds = const gdt::USER_DS_RPL3 as u64,
    user_cs = const gdt::USER_CS_RPL3 as u64,
);

extern "C" {
    fn user_fork_trampoline(context: *const UserContext) -> !;
}

/// Layout of the values pushed by syscall_entry, in increasing memory order.
#[repr(C)]
#[allow(dead_code)]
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

impl SyscallFrame {
    /// Capture the user register state for a forked child.  The child returns
    /// from the syscall with `rax = 0`.
    fn fork_context(&self) -> UserContext {
        UserContext {
            r15: self.r15,
            r14: self.r14,
            r13: self.r13,
            r12: self.r12,
            r11: 0,
            r10: self.r10,
            r9: self.r9,
            r8: self.r8,
            rbx: self.rbx,
            rbp: self.rbp,
            rdi: self.rdi,
            rsi: self.rsi,
            rdx: self.rdx,
            rcx: 0,
            rax: 0,
            rip: self.user_rip,
            rflags: self.user_rflags,
            rsp: self.user_rsp,
        }
    }

    /// Reset the return frame for a freshly exec'd image.
    fn reset_for_exec(&mut self, arg: u64) {
        self.r15 = 0;
        self.r14 = 0;
        self.r13 = 0;
        self.r12 = 0;
        self.r11 = 0;
        self.r10 = 0;
        self.r9 = 0;
        self.r8 = 0;
        self.rbx = 0;
        self.rbp = 0;
        self.rdi = arg;
        self.rsi = 0;
        self.rdx = 0;
        self.rcx = 0;
        self.rax = 0;
        self.user_rip = USER_CODE_BASE;
        self.user_rflags = 0x202;
        self.user_rsp = USER_STACK_TOP - 16;
    }
}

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
            let status = frame.rdi as i64;
            trace::record(trace::SYSCALL_EXIT, 2, status as u64, 0);
            USER_EXITS.fetch_add(1, Ordering::Release);
            crate::task::exit_current(status);
        }
        3 => {
            let ok = unsafe { remap_data_page() };
            frame.rax = if ok { 0 } else { u64::MAX };
            trace::record(trace::SYSCALL_EXIT, 3, frame.rax, 0);
        }
        4 => {
            frame.rax = crate::task::current_pid();
            trace::record(trace::SYSCALL_EXIT, 4, frame.rax, 0);
        }
        5 => {
            let result = unsafe { sys_fork(frame) };
            frame.rax = result as u64;
            trace::record(trace::SYSCALL_EXIT, 5, frame.rax, 0);
        }
        6 => {
            let result = unsafe { sys_wait(frame.rdi as i64, frame.rsi, frame.rdx) };
            frame.rax = result as u64;
            trace::record(trace::SYSCALL_EXIT, 6, frame.rax, 0);
        }
        7 => {
            let result = unsafe { sys_exec(frame.rdi, frame.rsi, frame) };
            frame.rax = result as u64;
            trace::record(trace::SYSCALL_EXIT, 7, frame.rax, 0);
        }
        nr => {
            trace::record(trace::SYSCALL_EXIT, nr, u64::MAX, 0);
            crate::println!("canq-x86: unknown syscall {nr}");
            cpu::halt();
        }
    }
}

fn this_cpu() -> usize {
    let pc = unsafe { crate::percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

/// `fork`: copy the current address space and resume in a new process with
/// `rax = 0` in the child.
unsafe fn sys_fork(frame: &SyscallFrame) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 || crate::proc::task_count(pid) != 1 {
        return -1;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || (*aspace).active_elsewhere() {
        return -1;
    }

    let mut source = crate::frames::PageSource;
    let Some((child_pid, child)) = crate::proc::fork_child(pid, aspace, &mut source) else {
        return -1;
    };

    // The parent's writable pages are now read-only COW entries.
    cpu::write_cr3((*aspace).root);

    let context = frame.fork_context();
    crate::task::spawn_forked_user_on(this_cpu(), context, (*child).root, child, child_pid);
    child_pid as i64
}

/// `wait(pid, status_ptr, options)`: reap a zombie child, yielding while the
/// child is still running.
unsafe fn sys_wait(want: i64, status_ptr: u64, options: u64) -> i64 {
    if options != 0 {
        return -1;
    }
    let parent = crate::task::current_pid();
    if parent == 0 {
        return -1;
    }

    loop {
        match crate::proc::try_wait(parent, want) {
            crate::proc::WaitOutcome::Reaped {
                pid,
                status,
                aspace,
            } => {
                let ok = status_ptr == 0 || crate::mm::write_user_u64(status_ptr, status as u64);
                if !aspace.is_null() {
                    (*aspace).destroy();
                }
                return if ok { pid as i64 } else { -1 };
            }
            crate::proc::WaitOutcome::Running => crate::task::yield_now(),
            crate::proc::WaitOutcome::NoChild => return -1,
        }
    }
}

/// `exec(image_id, arg)`: replace the current process image with an embedded
/// user image.  The address-space object is kept (tasks reference it by
/// pointer) but its root and VMAs are replaced.
unsafe fn sys_exec(image_id: u64, arg: u64, frame: &mut SyscallFrame) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 || !crate::proc::can_exec(pid) {
        return -1;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || (*aspace).active_elsewhere() {
        return -1;
    }
    let Some(code) = image_code(image_id) else {
        return -1;
    };

    let image = build_image(
        &mut crate::frames::PageSource,
        crate::page_table::kernel_root(),
        code,
    );
    let mut fresh = AddressSpace::EMPTY;
    install_aspace(ptr::addr_of_mut!(fresh), image.root);

    let old_root = (*aspace).root;
    cpu::write_cr3(fresh.root);
    fresh.mark_cpu(this_cpu());
    *aspace = fresh;
    let new_root = (*aspace).root;
    crate::task::set_current_root(new_root);
    crate::proc::note_exec(pid, new_root);
    crate::page_table::teardown_user(old_root, HHDM_BASE);

    frame.reset_for_exec(arg);
    0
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

/// Replace the current address space's data page with a fresh writable frame
/// containing `0x43`, then shoot down stale translations on other CPUs.
unsafe fn remap_data_page() -> bool {
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return false;
    }
    let root = (*aspace).root;
    let mapping = match walk(root, USER_DATA_BASE, HHDM_BASE) {
        Some(mapping) => mapping,
        None => return false,
    };
    if mapping.level != 1 {
        return false;
    }

    let old_pa = mapping.phys & PTE_ADDR_MASK;
    let new_pa = match crate::frames::alloc_frame() {
        Some(frame) => frame,
        None => return false,
    };
    ptr::copy_nonoverlapping(
        (HHDM_BASE + old_pa) as *const u8,
        (HHDM_BASE + new_pa) as *mut u8,
        PAGE_SIZE as usize,
    );
    ptr::write_volatile((HHDM_BASE + new_pa) as *mut u8, 0x43);

    let flags = (mapping.flags | PTE_WRITE) & !PTE_COW;
    if !remap_4k(root, USER_DATA_BASE, HHDM_BASE, new_pa, flags) {
        let _ = crate::frames::free_frame(new_pa);
        return false;
    }

    crate::tlb::invalidate(USER_DATA_BASE);
    let _ = crate::frames::free_frame(old_pa);
    true
}

/// Enter ring 3 on the current task's kernel stack.
///
/// # Safety
/// The current CR3 must be the task's root, the GDT/TSS must be loaded, and
/// the per-CPU GS base must hold the kernel per-CPU pointer.
pub unsafe fn enter_user(rip: u64, rsp: u64, arg: u64) -> ! {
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
        in("rdi") arg,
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

/// Resume a forked user context on a fresh kernel stack.
///
/// # Safety
/// The current CR3 must be the forked address space and the context must
/// describe mapped user code and stack.
pub unsafe fn enter_forked(context: UserContext) -> ! {
    setup_syscall_msrs();
    user_fork_trampoline(&context);
}

struct UserImage {
    root: u64,
    pages: u64,
    data_frame: u64,
    report_frame: u64,
}

unsafe fn build_image(source: &mut dyn FrameSource, kernel_root: u64, code: &[u8]) -> UserImage {
    assert!(
        code.len() <= crate::page_table::PAGE_SIZE as usize,
        "user code too large"
    );
    let root = crate::frames::alloc_frame().expect("out of frames for user page table");
    zero_frame(HHDM_BASE, root);
    copy_kernel_half(root, kernel_root, HHDM_BASE);

    let code_frame = crate::frames::alloc_frame().expect("out of frames for user code");
    zero_frame(HHDM_BASE, code_frame);
    ptr::copy_nonoverlapping(
        code.as_ptr(),
        (HHDM_BASE + code_frame) as *mut u8,
        code.len(),
    );

    let stack_lo = crate::frames::alloc_frame().expect("out of frames for user stack");
    let stack_hi = crate::frames::alloc_frame().expect("out of frames for user stack");
    zero_frame(HHDM_BASE, stack_lo);
    zero_frame(HHDM_BASE, stack_hi);

    let data_frame = crate::frames::alloc_frame().expect("out of frames for user data");
    let report_frame = crate::frames::alloc_frame().expect("out of frames for user report");
    zero_frame(HHDM_BASE, data_frame);
    zero_frame(HHDM_BASE, report_frame);

    let mut user_pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);
    user_pt.map_4k(USER_CODE_BASE, code_frame, PTE_PRESENT | PTE_USER);
    user_pt.map_4k(
        USER_DATA_BASE,
        data_frame,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_REPORT_BASE,
        report_frame,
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
    let pages = user_pt.pages_4k();
    drop(user_pt);

    let code =
        walk(root, USER_CODE_BASE, HHDM_BASE).unwrap_or_else(|| panic!("user code is not mapped"));
    assert!(code.flags & PTE_USER != 0);
    assert!(code.flags & PTE_WRITE == 0);
    assert!(code.flags & PTE_NX == 0);

    let data =
        walk(root, USER_DATA_BASE, HHDM_BASE).unwrap_or_else(|| panic!("user data is not mapped"));
    assert!(data.flags & PTE_USER != 0);
    assert!(data.flags & PTE_WRITE != 0);
    assert!(data.flags & PTE_NX != 0);

    let stack = walk(
        root,
        USER_STACK_TOP - crate::page_table::PAGE_SIZE,
        HHDM_BASE,
    )
    .unwrap_or_else(|| panic!("user stack is not mapped"));
    assert!(stack.flags & PTE_USER != 0);
    assert!(stack.flags & PTE_WRITE != 0);
    assert!(stack.flags & PTE_NX != 0);

    let kernel_in_user = walk(root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from user PML4"));
    let kernel_in_kernel = walk(kernel_root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from kernel PML4"));
    assert_eq!(kernel_in_user.phys, kernel_in_kernel.phys);
    assert_eq!(kernel_in_user.flags & PTE_USER, 0);

    UserImage {
        root,
        pages,
        data_frame,
        report_frame,
    }
}

unsafe fn install_aspace(aspace: *mut AddressSpace, root: u64) {
    *aspace = AddressSpace::EMPTY;
    (*aspace).root = root;
    (*aspace).add_vma(
        USER_CODE_BASE,
        USER_CODE_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_EXEC,
    );
    (*aspace).add_vma(
        USER_DATA_BASE,
        USER_DATA_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_WRITE,
    );
    (*aspace).add_vma(
        USER_REPORT_BASE,
        USER_REPORT_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_WRITE,
    );
    (*aspace).add_vma(
        USER_STACK_TOP - 2 * crate::page_table::PAGE_SIZE,
        USER_STACK_TOP,
        PROT_READ | PROT_WRITE,
    );
}

unsafe fn wait_user_exits(count: u64, exited_before: u64, what: &str) {
    let start = cpu::rdtsc();
    while USER_EXITS.load(Ordering::Acquire) < count {
        if cpu::rdtsc().wrapping_sub(start) > 15_000_000_000 {
            panic!("{what}: timeout waiting for exits");
        }
        crate::task::yield_now();
    }
    let start = cpu::rdtsc();
    while crate::task::exited().wrapping_sub(exited_before) < count {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        crate::task::yield_now();
    }
    assert!(
        crate::task::exited().wrapping_sub(exited_before) >= count,
        "{what}: user tasks were not reaped"
    );
}

/// Run a fork-copy COW pair and then a pair of threads sharing one address
/// space, on the BSP and an AP when available.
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
    let child_cpu = if crate::smp::online() > 0 { 1 } else { 0 };
    let user_rsp = USER_STACK_TOP - 16;
    let as_ptr = USER_AS.get();

    // Phase 1: fork-copy, separate user page-table roots.
    let image = build_image(source, kernel_root, &USER_CODE);
    install_aspace(as_ptr, image.root);
    let shadow = SHADOW_AS.get();
    *shadow = AddressSpace::EMPTY;
    assert!(
        (*as_ptr).fork_copy(source, &mut *shadow),
        "user fork_copy failed"
    );

    USER_EXITS.store(0, Ordering::Release);
    let preempt_before = crate::task::preemptions();
    let ap_preempt_before = crate::task::cpu_preemptions(child_cpu);
    let cow_before = crate::mm::cow_faults();
    let exited_before = crate::task::exited();

    let parent_task = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, image.root, as_ptr);
    let child_task = crate::task::spawn_user_on(
        child_cpu,
        USER_CODE_BASE,
        user_rsp,
        0,
        (*shadow).root,
        shadow,
    );
    crate::println!(
        "canq-x86: user PML4={:#x} shadow={:#x} pages={} code={USER_CODE_BASE:#x} rsp={user_rsp:#x} tasks={parent_task},{child_task} cpus=0,{child_cpu}",
        image.root,
        (*shadow).root,
        image.pages
    );
    crate::println!("canq-x86: entering user mode");

    wait_user_exits(2, exited_before, "fork user tasks");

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
        crate::frames::refs(image.data_frame),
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
        "fork user test leaked frames"
    );

    crate::println!(
        "canq-x86: user mode ok (exit syscall), lapic ticks={}, pit ticks={}, cow_faults={user_cow}, user_preemptions={user_preemptions}, ap_user_preemptions={ap_user_preemptions}, user_smp={user_smp}",
        crate::apic::ticks(),
        crate::apic::pit_ticks()
    );

    // Phase 2: two threads share one root and one AddressSpace.
    let stats_same_before = crate::frames::stats();
    let shared = build_image(source, kernel_root, &USER_CODE);
    install_aspace(as_ptr, shared.root);

    USER_EXITS.store(0, Ordering::Release);
    let same_preempt_before = crate::task::preemptions();
    let same_ap_before = crate::task::cpu_preemptions(child_cpu);
    let same_cow_before = crate::mm::cow_faults();
    let same_exited_before = crate::task::exited();

    let thread_a = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, shared.root, as_ptr);
    let thread_b = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, shared.root, as_ptr);
    let migrated = if child_cpu != 0 {
        crate::task::migrate(thread_b, child_cpu)
    } else {
        false
    };
    assert!(
        child_cpu == 0 || migrated,
        "could not migrate the second same-as thread"
    );
    let migration = if migrated { "yes" } else { "no" };
    crate::println!(
        "canq-x86: same-as PML4={:#x} pages={} tasks={thread_a},{thread_b} cpus=0,{child_cpu} migrated={migration}",
        shared.root,
        shared.pages
    );

    wait_user_exits(2, same_exited_before, "same-as tasks");

    let same_preemptions = crate::task::preemptions() - same_preempt_before;
    let same_ap_preemptions = crate::task::cpu_preemptions(child_cpu).wrapping_sub(same_ap_before);
    let same_cow = crate::mm::cow_faults() - same_cow_before;
    assert!(same_preemptions > 0, "same-as threads were not preempted");
    if child_cpu != 0 {
        assert!(
            same_ap_preemptions > 0,
            "same-as AP thread was not timer-preempted"
        );
    }
    assert_eq!(same_cow, 0, "same-as threads faulted unnecessarily");

    let data = walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("same-as data page missing");
    assert_eq!(data.phys & PTE_ADDR_MASK, shared.data_frame);
    assert!(data.flags & PTE_WRITE != 0 && data.flags & PTE_COW == 0);
    assert_eq!(
        crate::frames::refs(shared.data_frame),
        1,
        "same-as data frame was unexpectedly shared"
    );
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + shared.data_frame) as *const u8),
        0x42
    );

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_same_before,
        "same-as test leaked frames"
    );
    crate::println!(
        "canq-x86: same-as threads ok: root={:#x} tasks={thread_a},{thread_b} cpus=0,{child_cpu} migrated={migration} cow_faults=0 refs=1 preemptions={same_preemptions}",
        shared.root
    );

    // Phase 3: user-visible remap with a cross-CPU TLB shootdown.
    let stats_remap_before = crate::frames::stats();
    let remap = build_image(source, kernel_root, remap_code());
    install_aspace(as_ptr, remap.root);

    USER_EXITS.store(0, Ordering::Release);
    let remap_exited_before = crate::task::exited();
    let remapper = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, remap.root, as_ptr);
    let reader =
        crate::task::spawn_user_on(child_cpu, USER_CODE_BASE, user_rsp, 1, remap.root, as_ptr);
    crate::println!(
        "canq-x86: user remap PML4={:#x} pages={} tasks={remapper},{reader} cpus=0,{child_cpu}",
        remap.root,
        remap.pages
    );

    wait_user_exits(2, remap_exited_before, "user remap tasks");

    let data = walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("remap data page missing");
    let report =
        walk((*as_ptr).root, USER_REPORT_BASE, HHDM_BASE).expect("remap report page missing");
    let data_pa = data.phys & PTE_ADDR_MASK;
    let report_pa = report.phys & PTE_ADDR_MASK;
    assert_eq!(report_pa, remap.report_frame);
    assert_ne!(data_pa, remap.data_frame, "data page was not remapped");
    assert!(data.flags & PTE_WRITE != 0 && data.flags & PTE_COW == 0);
    assert_eq!(
        crate::frames::refs(remap.data_frame),
        0,
        "old data frame still held after remap"
    );
    assert_eq!(ptr::read_volatile((HHDM_BASE + data_pa) as *const u8), 0x43);
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + report_pa) as *const u8),
        0x43,
        "reader did not observe the remapped page"
    );

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_remap_before,
        "user remap test leaked frames"
    );
    crate::println!(
        "canq-x86: user remap ok: root={:#x} tasks={remapper},{reader} cpus=0,{child_cpu} data=0x43 report=0x43",
        remap.root
    );

    // Phase 4: production process lifecycle (fork, wait, exec, exit).
    let stats_proc_before = crate::frames::stats();
    let process_image = build_image(source, kernel_root, fork_code());
    install_aspace(as_ptr, process_image.root);
    crate::proc::reset_stats();

    USER_EXITS.store(0, Ordering::Release);
    let process_exited_before = crate::task::exited();
    let pid = crate::proc::create(0, process_image.root, as_ptr).expect("process table full");
    let process_task = crate::task::spawn_user_process_on(
        0,
        USER_CODE_BASE,
        user_rsp,
        0,
        process_image.root,
        as_ptr,
        pid,
    );
    crate::println!(
        "canq-x86: process PML4={:#x} pid={pid} task={process_task} fork/wait/exec",
        process_image.root
    );

    wait_user_exits(2, process_exited_before, "process lifecycle");

    assert_eq!(crate::proc::forks(), 1, "fork was not counted");
    assert_eq!(crate::proc::waits(), 1, "wait did not reap the child");
    assert_eq!(crate::proc::execs(), 1, "exec was not counted");
    assert_eq!(
        crate::proc::reaped(),
        2,
        "not all process tasks were reaped"
    );
    assert_eq!(
        crate::proc::last_exit(),
        21,
        "exec image status was not seen"
    );
    assert_eq!(crate::proc::live_count(), 0, "process table entry leaked");
    assert_eq!(
        (*as_ptr).root,
        0,
        "orphan process address space was not reaped"
    );
    assert_eq!(
        crate::frames::stats(),
        stats_proc_before,
        "process lifecycle leaked frames"
    );
    crate::println!(
        "canq-x86: fork/wait/exec ok: pid={pid} forks=1 waits=1 execs=1 statuses=42,21"
    );

    if trace::enabled() {
        trace::dump();
    }
    crate::println!("canq-x86: boot stage trace complete");
    cpu::halt()
}
