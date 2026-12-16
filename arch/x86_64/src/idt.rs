//! IDT and the common interrupt entry path.

use core::arch::{asm, global_asm};
use core::ptr;

use canq_common::trap::TrapContext as _;

use crate::gdt;
use crate::sync::SyncUnsafeCell;
use crate::trace;

const IDT_ENTRIES: usize = 256;
const ISR_COUNT: usize = 36; // 0..31, LAPIC timer 32, PIT 33, PS/2 34-35

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const EMPTY: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        type_attr: 0,
        offset_mid: 0,
        offset_high: 0,
        reserved: 0,
    };
}

#[repr(C, align(16))]
struct Idt([IdtEntry; IDT_ENTRIES]);

static IDT: SyncUnsafeCell<Idt> = SyncUnsafeCell::new(Idt([IdtEntry::EMPTY; IDT_ENTRIES]));

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

extern "C" {
    static isr_table: [u64; ISR_COUNT];
    fn isr_spurious();
    fn isr_ipi();
    fn isr_virtio();
}

global_asm!(
    r#"
    .section .text

    .macro ISR_NOERR num
        .global isr\num
    isr\num:
        push 0
        push \num
        jmp isr_common
    .endm

    .macro ISR_ERR num
        .global isr\num
    isr\num:
        push \num
        jmp isr_common
    .endm

    ISR_NOERR 0
    ISR_NOERR 1
    ISR_NOERR 2
    ISR_NOERR 3
    ISR_NOERR 4
    ISR_NOERR 5
    ISR_NOERR 6
    ISR_NOERR 7
    ISR_ERR   8
    ISR_NOERR 9
    ISR_ERR   10
    ISR_ERR   11
    ISR_ERR   12
    ISR_ERR   13
    ISR_ERR   14
    ISR_NOERR 15
    ISR_NOERR 16
    ISR_ERR   17
    ISR_NOERR 18
    ISR_NOERR 19
    ISR_NOERR 20
    ISR_ERR   21
    ISR_NOERR 22
    ISR_NOERR 23
    ISR_NOERR 24
    ISR_NOERR 25
    ISR_NOERR 26
    ISR_NOERR 27
    ISR_NOERR 28
    ISR_ERR   29
    ISR_ERR   30
    ISR_NOERR 31
    ISR_NOERR 32
    ISR_NOERR 33
    ISR_NOERR 34
    ISR_NOERR 35

    .global isr_ipi
isr_ipi:
    push 0
    push 0xfe
    jmp isr_common

    .global isr_virtio
isr_virtio:
    push 0
    push 0x50
    jmp isr_common

isr_common:
    test byte ptr [rsp + 24], 3
    jz 1f
    swapgs
1:
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    call task_fpu_save
    mov rbp, rsp
    and rsp, -16
    mov rdi, [rbp + 15*8]
    mov rsi, [rbp + 16*8]
    mov rdx, [rbp + 17*8]
    mov rcx, [rbp + 18*8]
    mov r8,  [rbp + 20*8]
    mov r9, rbp
    call interrupt_dispatch
    mov rsp, rbp
    call task_fpu_restore

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax

    test byte ptr [rsp + 24], 3
    jz 2f
    swapgs
2:
    add rsp, 16
    iretq

    .global isr_spurious
isr_spurious:
    iretq

    .section .rodata
    .align 8
    .global isr_table
isr_table:
    .quad isr0
    .quad isr1
    .quad isr2
    .quad isr3
    .quad isr4
    .quad isr5
    .quad isr6
    .quad isr7
    .quad isr8
    .quad isr9
    .quad isr10
    .quad isr11
    .quad isr12
    .quad isr13
    .quad isr14
    .quad isr15
    .quad isr16
    .quad isr17
    .quad isr18
    .quad isr19
    .quad isr20
    .quad isr21
    .quad isr22
    .quad isr23
    .quad isr24
    .quad isr25
    .quad isr26
    .quad isr27
    .quad isr28
    .quad isr29
    .quad isr30
    .quad isr31
    .quad isr32
    .quad isr33
    .quad isr34
    .quad isr35
"#
);

unsafe fn set_gate(entry: *mut IdtEntry, handler: u64, selector: u16, ist: u8, type_attr: u8) {
    let gate = IdtEntry {
        offset_low: handler as u16,
        selector,
        ist: ist & 0x7,
        type_attr,
        offset_mid: (handler >> 16) as u16,
        offset_high: (handler >> 32) as u32,
        reserved: 0,
    };
    ptr::write_volatile(entry, gate);
}

/// # Safety
/// Must run once on the BSP before interrupts are enabled.
pub unsafe fn init() {
    let idt = IDT.get().cast::<IdtEntry>();

    for i in 0..ISR_COUNT {
        let handler = isr_table[i];
        let ist = if i == 8 { 1 } else { 0 };
        set_gate(idt.add(i), handler, gdt::KERNEL_CS, ist, 0x8e);
    }
    set_gate(
        idt.add(0xfe),
        isr_ipi as usize as u64,
        gdt::KERNEL_CS,
        0,
        0x8e,
    );
    set_gate(
        idt.add(crate::irq::VIRTIO_VECTOR),
        isr_virtio as usize as u64,
        gdt::KERNEL_CS,
        0,
        0x8e,
    );
    set_gate(
        idt.add(0xff),
        isr_spurious as usize as u64,
        gdt::KERNEL_CS,
        0,
        0x8e,
    );

    load();
}

/// Load the IDTR on the current CPU.
pub unsafe fn load() {
    let pointer = IdtPointer {
        limit: (IDT_ENTRIES * core::mem::size_of::<IdtEntry>() - 1) as u16,
        base: IDT.get() as u64,
    };
    asm!(
        "lidt [{}]",
        in(reg) &pointer,
        options(readonly, nostack, preserves_flags)
    );
}

/// Semantic view of the register block saved by `isr_common`.
pub struct InterruptTrap {
    base: *mut u64,
    user: bool,
}

impl InterruptTrap {
    unsafe fn get(&self, slot: usize) -> u64 {
        *self.base.add(slot)
    }

    unsafe fn set(&mut self, slot: usize, value: u64) {
        *self.base.add(slot) = value;
    }
}

impl canq_common::trap::TrapContext for InterruptTrap {
    fn user_mode(&self) -> bool {
        self.user
    }

    fn pc(&self) -> u64 {
        unsafe { self.get(17) }
    }

    fn set_pc(&mut self, pc: u64) {
        unsafe { self.set(17, pc) }
    }

    fn sp(&self) -> u64 {
        unsafe { self.get(20) }
    }

    fn set_sp(&mut self, sp: u64) {
        unsafe { self.set(20, sp) }
    }

    fn return_value(&self) -> u64 {
        unsafe { self.get(14) }
    }

    fn set_return_value(&mut self, value: i64) {
        unsafe { self.set(14, value as u64) }
    }
}

#[no_mangle]
pub extern "C" fn interrupt_dispatch(
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    user_rsp: u64,
    frame: *mut u64,
) {
    let trap = InterruptTrap {
        base: frame,
        user: cs & 3 != 0,
    };
    debug_assert_eq!(trap.pc(), rip);
    match vector {
        32 => {
            trace::record(trace::IRQ_TIMER, vector, crate::apic::ticks(), 0);
            crate::apic::timer_tick();
            crate::event::timer_tick();
            crate::task::on_timer();
            if trap.user_mode() {
                unsafe {
                    crate::user::deliver_interrupt_pending(frame);
                }
            }
        }
        33 => {
            trace::record(trace::IRQ_PIT, vector, crate::apic::pit_ticks(), 0);
            crate::apic::pit_tick();
        }
        34 | 35 => {
            if !crate::irq::dispatch(vector as usize) {
                crate::println!("canq-x86: unhandled IRQ vector={vector}");
            }
            unsafe {
                crate::apic::eoi();
            }
        }
        14 => {
            let va = unsafe { crate::cpu::read_cr2() };
            if crate::mm::page_fault(va, error, rip) {
                return;
            }
            if trap.user_mode() {
                use canq_common::signal::SIGSEGV;
                let code = if error & 1 == 0 { 1 } else { 2 }; // MAPERR/ACCERR
                let delivered = unsafe {
                    crate::user::deliver_fault_signal(
                        frame,
                        SIGSEGV as u64,
                        va,
                        code,
                    )
                };
                if delivered {
                    return;
                }
                crate::user::user_fault(vector, error, va, rip, user_rsp);
            }
            crate::println!("canq-x86: PAGE FAULT va={va:#x} error={error:#x} rip={rip:#x}");
            crate::cpu::halt();
        }
        0x50 => {
            if !crate::irq::dispatch(vector as usize) {
                crate::println!("canq-x86: unhandled IRQ vector={vector}");
            }
            unsafe {
                crate::apic::eoi();
            }
        }
        0xfe => {
            let pc = unsafe { crate::percpu::current() };
            if !pc.is_null() {
                unsafe {
                    (*pc).ipi_count += 1;
                    trace::record(trace::IRQ_IPI, vector, (*pc).ipi_count, 0);
                }
            }
            unsafe {
                crate::apic::eoi();
            }
            crate::tlb::on_ipi();
            crate::task::on_ipi();
        }
        0xff => {}
        _ => {
            let cr2 = unsafe { crate::cpu::read_cr2() };
            if trap.user_mode() {
                crate::user::user_fault(vector, error, cr2, rip, user_rsp);
            }
            crate::println!(
                "canq-x86: EXCEPTION vector={vector} error={error:#x} cr2={cr2:#x} rip={rip:#x}"
            );
            crate::cpu::halt();
        }
    }

    // A thread asked to terminate by exit_group exits only when it is about
    // to return to user mode; at this point the interrupt path holds no
    // kernel locks and the syscall frame still has to be unwound normally.
    if trap.user_mode() {
        if let Some(status) = crate::task::exit_requested() {
            crate::task::exit_current(status);
        }
    }
}
