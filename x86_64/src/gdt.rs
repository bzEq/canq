//! Kernel GDT, user segments, and the 64-bit TSS.

use core::arch::asm;
use core::ptr;

use crate::percpu;
use crate::sync::SyncUnsafeCell;

const GDT_ENTRIES: usize = 5 + 2 * percpu::MAX_CPUS;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const USER_DS: u16 = 0x18;
pub const USER_CS: u16 = 0x20;
pub const TSS_SELECTOR: u16 = 0x28;

pub const USER_CS_RPL3: u16 = USER_CS | 3;
pub const USER_DS_RPL3: u16 = USER_DS | 3;

#[repr(C, packed)]
pub struct GdtPointer {
    pub limit: u16,
    pub base: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Tss {
    reserved0: u32,
    rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u32,
    reserved3: u16,
    iomap_base: u16,
    reserved4: u32,
}

impl Tss {
    const EMPTY: Self = Self {
        reserved0: 0,
        rsp0: 0,
        rsp1: 0,
        rsp2: 0,
        reserved1: 0,
        ist: [0; 7],
        reserved2: 0,
        reserved3: 0,
        iomap_base: 0,
        reserved4: 0,
    };
}

#[repr(C, align(16))]
struct TssArray([Tss; percpu::MAX_CPUS]);

static GDT: SyncUnsafeCell<[u64; GDT_ENTRIES]> = SyncUnsafeCell::new([0; GDT_ENTRIES]);
static TSS: SyncUnsafeCell<TssArray> =
    SyncUnsafeCell::new(TssArray([Tss::EMPTY; percpu::MAX_CPUS]));

/// Initialize the shared GDT and one TSS per CPU.
///
/// # Safety
/// Must run once on the BSP before any AP loads the GDT.
pub unsafe fn init() {
    assert_eq!(core::mem::size_of::<Tss>(), 104, "unexpected TSS size");

    let gdt = GDT.get().cast::<u64>();
    ptr::write_volatile(gdt.add(0), 0);
    ptr::write_volatile(gdt.add(1), 0x00af_9a00_0000_ffff); // kernel code
    ptr::write_volatile(gdt.add(2), 0x00af_9200_0000_ffff); // kernel data
    ptr::write_volatile(gdt.add(3), 0x00cf_f200_0000_ffff); // user data
    ptr::write_volatile(gdt.add(4), 0x00af_fa00_0000_ffff); // user code

    let tss_array = TSS.get().cast::<Tss>();
    let limit = (core::mem::size_of::<Tss>() - 1) as u64;

    for index in 0..percpu::MAX_CPUS {
        let tss = tss_array.add(index);
        let rsp0 = if index == 0 {
            percpu::bsp_kernel_stack_top()
        } else {
            0 // set by the AP itself before ltr
        };
        ptr::addr_of_mut!((*tss).rsp0).write_unaligned(rsp0);
        ptr::addr_of_mut!((*tss).ist)
            .cast::<u64>()
            .write_unaligned(percpu::double_fault_stack_top(index));
        ptr::addr_of_mut!((*tss).iomap_base).write_unaligned(core::mem::size_of::<Tss>() as u16);

        let base = tss as u64;
        let low = (limit & 0xffff)
            | ((base & 0xffff) << 16)
            | (((base >> 16) & 0xff) << 32)
            | (0x89u64 << 40)
            | (((limit >> 16) & 0xf) << 48)
            | (((base >> 24) & 0xff) << 56);
        let high = base >> 32;

        ptr::write_volatile(gdt.add(5 + 2 * index), low);
        ptr::write_volatile(gdt.add(6 + 2 * index), high);
    }
}

/// Set a CPU's ring-0 stack in its own TSS.  APs call this before `load_tr`.
pub unsafe fn set_tss_rsp0(index: usize, rsp0: u64) {
    assert!(index < percpu::MAX_CPUS, "TSS index out of range");
    let tss = TSS.get().cast::<Tss>().add(index);
    ptr::addr_of_mut!((*tss).rsp0).write_unaligned(rsp0);
}

/// Load the GDTR, reload CS/DS/SS/FS/GS.  Safe to call on every CPU.
pub unsafe fn load() {
    let pointer = GdtPointer {
        limit: (GDT_ENTRIES * 8 - 1) as u16,
        base: GDT.get() as u64,
    };

    asm!(
        "lgdt [{}]",
        in(reg) &pointer,
        options(readonly, nostack, preserves_flags)
    );

    asm!(
        "push 0x08",
        "lea rax, [rip + 2f]",
        "push rax",
        ".byte 0x48, 0xcb", // retfq
        "2:",
        "mov ax, 0x10",
        "mov ds, ax",
        "mov es, ax",
        "mov ss, ax",
        "xor eax, eax",
        "mov fs, ax",
        "mov gs, ax",
        out("rax") _,
    );
}

/// Load this CPU's task register.  Each CPU uses a distinct TSS descriptor.
pub unsafe fn load_tr(index: usize) {
    assert!(index < percpu::MAX_CPUS, "TSS index out of range");
    let selector = TSS_SELECTOR + (index as u16) * 0x10;
    asm!(
        "ltr ax",
        in("ax") selector,
        options(nomem, nostack, preserves_flags)
    );
}
