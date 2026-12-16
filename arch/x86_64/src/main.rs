#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

mod addr;
mod apic;
mod arch_traits;
mod console;
mod cpu;
mod elf;
mod event;
mod fb;
mod frame_alloc;
mod frames;
mod gdt;
mod idt;
mod initramfs;
mod ioapic;
mod irq;
mod mm;
mod net;
mod oom;
mod page_table;
mod percpu;
mod persist;
mod proc;
mod ps2;
mod pty;
mod slab_kernel;
mod smp;
mod sync;
mod task;
mod tlb;
mod trace;
mod tty;
mod turnstile;
mod user;
mod vfs;
mod virtio_blk;
mod vmalloc;

use core::arch::global_asm;
use core::panic::PanicInfo;
use core::ptr::{self, addr_of};
use core::sync::atomic::{AtomicU64, Ordering};

use addr::*;
use page_table::*;
use sync::SyncUnsafeCell;

const COMMON_MAGIC_0: u64 = 0xc7b1_dd30_df4c_8b88;
const COMMON_MAGIC_1: u64 = 0x0a82_e883_a194_f07b;

const LIMINE_BASE_REVISION: u64 = 3;
const MAX_MEMMAP_ENTRIES: usize = 64;

#[repr(C)]
struct HhdmRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut HhdmResponse,
}

#[repr(C)]
struct HhdmResponse {
    revision: u64,
    offset: u64,
}

#[repr(C)]
struct MemmapRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut MemmapResponse,
}

#[repr(C)]
struct MemmapResponse {
    revision: u64,
    entry_count: u64,
    entries: *mut *mut MemmapEntry,
}

#[repr(C)]
struct MemmapEntry {
    base: u64,
    length: u64,
    kind: u64,
}

#[repr(C)]
struct ExecutableAddressRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut ExecutableAddressResponse,
}

#[repr(C)]
struct ExecutableAddressResponse {
    revision: u64,
    physical_base: u64,
    virtual_base: u64,
}

#[repr(C)]
struct PagingModeRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut PagingModeResponse,
    mode: u64,
    max_mode: u64,
    min_mode: u64,
}

#[repr(C)]
struct PagingModeResponse {
    revision: u64,
    mode: u64,
}

#[repr(C)]
struct MpRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut MpResponse,
    flags: u64,
}

#[repr(C)]
struct MpResponse {
    revision: u64,
    flags: u32,
    bsp_lapic_id: u32,
    cpu_count: u64,
    cpus: *mut *mut MpInfo,
}

#[repr(C)]
#[allow(dead_code)]
pub(crate) struct MpInfo {
    pub processor_id: u32,
    pub lapic_id: u32,
    pub reserved: u64,
    pub goto_address: u64,
    pub extra_argument: u64,
}

#[repr(C)]
struct BootloaderInfoRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut BootloaderInfoResponse,
}

#[repr(C)]
struct BootloaderInfoResponse {
    revision: u64,
    name: *const u8,
    version: *const u8,
}

#[repr(C)]
struct ExecutableCmdlineRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut ExecutableCmdlineResponse,
}

#[repr(C)]
struct ExecutableCmdlineResponse {
    revision: u64,
    cmdline: *const u8,
}

#[repr(C)]
struct ModuleRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut ModuleResponse,
    internal_module_count: u64,
    internal_modules: *mut *mut InternalModule,
}

#[repr(C)]
struct ModuleResponse {
    revision: u64,
    module_count: u64,
    modules: *mut *mut LimineFile,
}

#[repr(C)]
struct LimineUuid {
    a: u32,
    b: u16,
    c: u16,
    d: [u8; 8],
}

#[repr(C)]
#[allow(dead_code)]
struct LimineFile {
    revision: u64,
    address: *mut u8,
    size: u64,
    path: *const u8,
    string: *const u8,
    media_type: u32,
    unused: u32,
    tftp_ipv4: [u8; 4],
    tftp_port: u32,
    partition_index: u32,
    mbr_disk_id: u32,
    gpt_disk_uuid: LimineUuid,
    gpt_part_uuid: LimineUuid,
    part_uuid: LimineUuid,
}

#[repr(C)]
#[allow(dead_code)]
struct InternalModule {
    path: *const u8,
    string: *const u8,
    flags: u64,
}

#[repr(C)]
struct FramebufferRequest {
    id: [u64; 4],
    revision: u64,
    response: *mut FramebufferResponse,
}

#[repr(C)]
struct FramebufferResponse {
    revision: u64,
    framebuffer_count: u64,
    framebuffers: *mut *mut LimineFramebuffer,
}

#[repr(C)]
#[allow(dead_code)]
struct LimineFramebuffer {
    address: *mut u8,
    width: u64,
    height: u64,
    pitch: u64,
    bpp: u16,
    memory_model: u8,
    red_mask_size: u8,
    red_mask_shift: u8,
    green_mask_size: u8,
    green_mask_shift: u8,
    blue_mask_size: u8,
    blue_mask_shift: u8,
    unused: [u8; 7],
    edid_size: u64,
    edid: *mut u8,
    mode_count: u64,
    modes: *mut *mut u8,
    upright_rotation: u64,
}

#[used]
#[link_section = ".limine_requests_start"]
static LIMINE_START: [u64; 4] = [
    0xf6b8_f4b3_9de7_d1ae,
    0xfab9_1a69_40fc_b9cf,
    0x785c_6ed0_15d3_e316,
    0x181e_920a_7852_b9d9,
];

#[used]
#[link_section = ".limine_requests"]
static mut LIMINE_BASE_REVISION_TAG: [u64; 3] = [
    0xf956_2b2d_5c95_a6c8,
    0x6a7b_3849_4453_6bdc,
    LIMINE_BASE_REVISION,
];

#[used]
#[link_section = ".limine_requests"]
static mut HHDM_REQUEST: HhdmRequest = HhdmRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x48dc_f1cb_8ad2_b852,
        0x6398_4e95_9a98_244b,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut MEMMAP_REQUEST: MemmapRequest = MemmapRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x67cf_3d9d_378a_806f,
        0xe304_acdf_c50c_3c62,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut EXECUTABLE_ADDRESS_REQUEST: ExecutableAddressRequest = ExecutableAddressRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x71ba_7686_3cc5_5f63,
        0xb264_4a48_c516_a487,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut PAGING_MODE_REQUEST: PagingModeRequest = PagingModeRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x95c1_a0ed_ab09_44cb,
        0xa4e5_cb38_42f7_488a,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
    mode: 0, // LIMINE_PAGING_MODE_X86_64_4LVL
    max_mode: 0,
    min_mode: 0,
};

#[used]
#[link_section = ".limine_requests"]
static mut MP_REQUEST: MpRequest = MpRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x95a6_7b81_9a1b_857e,
        0xa0b6_1b72_3b6a_73e0,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
    flags: 0,
};

#[used]
#[link_section = ".limine_requests"]
static mut BOOTLOADER_INFO_REQUEST: BootloaderInfoRequest = BootloaderInfoRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0xf550_38d8_e2a1_202f,
        0x2794_26fc_f5f5_9740,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut EXECUTABLE_CMDLINE_REQUEST: ExecutableCmdlineRequest = ExecutableCmdlineRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x4b16_1536_e598_651e,
        0xb390_ad4a_2f1f_303a,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut MODULE_REQUEST: ModuleRequest = ModuleRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x3e7e_2797_02be_32af,
        0xca1c_4f3b_d128_0cee,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
    internal_module_count: 0,
    internal_modules: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests"]
static mut FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest {
    id: [
        COMMON_MAGIC_0,
        COMMON_MAGIC_1,
        0x9d58_27dc_d881_dd75,
        0xa314_8604_f6fa_b11b,
    ],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[link_section = ".limine_requests_end"]
static LIMINE_END: [u64; 2] = [0xadc0_e053_1bb1_0d03, 0x9572_709f_3176_4c62];

global_asm!(
    r#"
    .section .text.entry
    .global _start
_start:
    lea rsp, [rip + boot_stack_top]
    xor rbp, rbp
    call kmain
1:
    hlt
    jmp 1b

    .section .bss
    .align 16
boot_stack:
    .skip 65536
boot_stack_top:
"#
);

extern "C" {
    static _kernel_start: u8;
    static _stext: u8;
    static _etext: u8;
    static _srodata: u8;
    static _erodata: u8;
    static _sdata: u8;
    static _edata: u8;
    static _sbss: u8;
    static _ebss: u8;
    static _kernel_end: u8;
}

macro_rules! sym {
    ($name:ident) => {
        core::ptr::addr_of!($name) as u64
    };
}

#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct MemmapRecord {
    pub(crate) base: u64,
    pub(crate) length: u64,
    pub(crate) kind: u64,
}

impl MemmapRecord {
    const EMPTY: Self = Self {
        base: 0,
        length: 0,
        kind: 0,
    };
}

struct BootInfo {
    memmap: [MemmapRecord; MAX_MEMMAP_ENTRIES],
    memmap_count: usize,
    limine_hhdm: u64,
    kernel_phys_base: u64,
    kernel_virt_base: u64,
    cpu_count: u64,
    bsp_lapic_id: u32,
    mp_flags: u32,
    mp_cpus: *mut *mut MpInfo,
    cmdline: [u8; 256],
    cmdline_len: usize,
    initramfs_phys: u64,
    initramfs_size: u64,
    fb_phys: u64,
    fb_width: u64,
    fb_height: u64,
    fb_pitch: u64,
    fb_bpp: u16,
    fb_red_size: u8,
    fb_red_shift: u8,
    fb_green_size: u8,
    fb_green_shift: u8,
    fb_blue_size: u8,
    fb_blue_shift: u8,
}

static BOOT_INFO: SyncUnsafeCell<BootInfo> = SyncUnsafeCell::new(BootInfo {
    memmap: [MemmapRecord::EMPTY; MAX_MEMMAP_ENTRIES],
    memmap_count: 0,
    limine_hhdm: 0,
    kernel_phys_base: 0,
    kernel_virt_base: 0,
    cpu_count: 0,
    bsp_lapic_id: 0,
    mp_flags: 0,
    mp_cpus: core::ptr::null_mut(),
    cmdline: [0; 256],
    cmdline_len: 0,
    initramfs_phys: 0,
    initramfs_size: 0,
    fb_phys: 0,
    fb_width: 0,
    fb_height: 0,
    fb_pitch: 0,
    fb_bpp: 0,
    fb_red_size: 0,
    fb_red_shift: 0,
    fb_green_size: 0,
    fb_green_shift: 0,
    fb_blue_size: 0,
    fb_blue_shift: 0,
});

static KERNEL_PHYS_BASE: AtomicU64 = AtomicU64::new(0);

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::println!("canq-x86: PANIC: {info}");
    cpu::halt()
}

fn stage(name: &str, start: u64) {
    let now = cpu::rdtsc();
    crate::println!(
        "canq-x86: stage {name}: tsc={now} delta={}",
        now.wrapping_sub(start)
    );
}

unsafe fn cstr(ptr: *const u8) -> &'static str {
    if ptr.is_null() {
        return "?";
    }
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    let bytes = core::slice::from_raw_parts(ptr, len);
    core::str::from_utf8(bytes).unwrap_or("?")
}

fn memmap_kind(kind: u64) -> &'static str {
    match kind {
        0 => "usable",
        1 => "reserved",
        2 => "acpi-reclaimable",
        3 => "acpi-nvs",
        4 => "bad-memory",
        5 => "bootloader-reclaimable",
        6 => "executable-and-modules",
        7 => "framebuffer",
        8 => "reserved-mapped",
        _ => "unknown",
    }
}

fn is_ram_kind(kind: u64) -> bool {
    matches!(kind, 0 | 2 | 3 | 5 | 6)
}

fn yes(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn parse_boot_args(bytes: &[u8]) {
    fn separator(byte: u8) -> bool {
        matches!(byte, 0 | b' ' | b'\t' | b'\n' | b'\r')
    }

    let mut trace = false;
    let mut trace_all = false;
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && separator(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !separator(bytes[i]) {
            i += 1;
        }
        let token = &bytes[start..i];
        if token == b"canq.trace" {
            trace = true;
        } else if token == b"canq.trace.all" {
            trace = true;
            trace_all = true;
        }
    }

    trace::set_enabled(trace);
    trace::set_all_probes(trace_all);
}

fn boot_info() -> &'static BootInfo {
    // Safety: written once during early boot before this is called.
    unsafe { &*BOOT_INFO.get() }
}

fn boot_info_mut() -> &'static mut BootInfo {
    // Safety: single boot CPU, interrupts disabled.
    unsafe { &mut *BOOT_INFO.get() }
}

/// The Limine initramfs module, mapped through the HHDM.
pub fn initramfs() -> Option<&'static [u8]> {
    let info = boot_info();
    if info.initramfs_size == 0 {
        return None;
    }
    let ptr = (HHDM_BASE + info.initramfs_phys) as *const u8;
    Some(unsafe { core::slice::from_raw_parts(ptr, info.initramfs_size as usize) })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Text,
    Rodata,
    Data,
}

#[derive(Clone, Copy)]
struct Section {
    start: u64,
    end: u64,
    kind: SectionKind,
}

fn kernel_sections() -> [Section; 4] {
    [
        Section {
            start: sym!(_stext),
            end: sym!(_etext),
            kind: SectionKind::Text,
        },
        Section {
            start: sym!(_srodata),
            end: sym!(_erodata),
            kind: SectionKind::Rodata,
        },
        Section {
            start: sym!(_sdata),
            end: sym!(_edata),
            kind: SectionKind::Data,
        },
        Section {
            start: sym!(_sbss),
            end: sym!(_ebss),
            kind: SectionKind::Data,
        },
    ]
}

fn section_flags(kind: SectionKind, through_hhdm: bool) -> u64 {
    match (kind, through_hhdm) {
        (SectionKind::Text, false) => PTE_PRESENT | PTE_GLOBAL,
        (SectionKind::Text, true) | (SectionKind::Rodata, _) => PTE_PRESENT | PTE_GLOBAL | PTE_NX,
        (SectionKind::Data, _) => PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX,
    }
}

fn map_hhdm(pt: &mut PageTableBuilder<'_>, entries: &[MemmapRecord]) -> u64 {
    let mut mapped = 0u64;
    for entry in entries {
        if !is_ram_kind(entry.kind) {
            continue;
        }
        let end_phys = entry
            .base
            .checked_add(entry.length)
            .unwrap_or_else(|| panic!("memory map entry overflow"));
        if end_phys > HHDM_SIZE {
            panic!(
                "RAM entry {:#x}..{:#x} exceeds the {:#x}-byte HHDM",
                entry.base, end_phys, HHDM_SIZE
            );
        }

        let start = align_up(entry.base, PAGE_SIZE);
        let end = align_down(end_phys, PAGE_SIZE);
        if start >= end {
            continue;
        }
        let flags = PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX;
        pt.map_range(HHDM_BASE + start, start, end - start, flags);
        mapped += end - start;
    }
    mapped
}

fn map_kernel_image(pt: &mut PageTableBuilder<'_>, phys_base: u64, sections: &[Section; 4]) {
    let image_start = sym!(_kernel_start);
    let image_end = sym!(_kernel_end);
    assert_eq!(image_start, KERNEL_BASE);

    let default_flags = PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX;
    pt.map_range(
        image_start,
        phys_base,
        image_end - image_start,
        default_flags,
    );

    // Re-protect the named sections.  The image mapping is executed directly,
    // so text must be RX and rodata R NX.
    for section in sections {
        let mut virt = section.start;
        let mut phys = phys_base + (section.start - image_start);
        let mut len = section.end - section.start;
        let flags = section_flags(section.kind, false);
        while len > 0 {
            pt.map_4k(virt, phys, flags);
            virt += PAGE_SIZE;
            phys += PAGE_SIZE;
            len -= PAGE_SIZE;
        }
    }
}

fn map_kernel_hhdm_alias(pt: &mut PageTableBuilder<'_>, phys_base: u64, sections: &[Section; 4]) {
    let image_start = sym!(_kernel_start);

    // The alias must never be executable, including for text, and must never
    // be writable for text/rodata.
    for section in sections {
        let offset = section.start - image_start;
        let mut virt = HHDM_BASE + phys_base + offset;
        let mut phys = phys_base + offset;
        let mut len = section.end - section.start;
        let flags = section_flags(section.kind, true);
        while len > 0 {
            pt.map_4k(virt, phys, flags);
            virt += PAGE_SIZE;
            phys += PAGE_SIZE;
            len -= PAGE_SIZE;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_mapping(
    label: &str,
    root: u64,
    hhdm: u64,
    virt: u64,
    expected_phys: u64,
    expected_write: bool,
    expected_exec: bool,
) {
    let result = unsafe { walk(root, virt, hhdm) }
        .unwrap_or_else(|| panic!("{label}: {virt:#x} is not mapped"));
    if result.phys != expected_phys {
        panic!(
            "{label}: {virt:#x} maps to {:#x}, expected {:#x}",
            result.phys, expected_phys
        );
    }
    let writable = result.flags & PTE_WRITE != 0;
    let executable = result.flags & PTE_NX == 0;
    if writable != expected_write || executable != expected_exec {
        panic!(
            "{label}: {virt:#x} flags {:#x} (write={}, exec={}), expected write={}, exec={}",
            result.flags, writable, executable, expected_write, expected_exec
        );
    }
    crate::println!(
        "canq-x86: map {label}: {virt:#x} -> {:#x} level={} flags={:#x} (w={}, x={})",
        result.phys,
        result.level,
        result.flags,
        yes(writable),
        yes(executable)
    );
}

fn verify_layout(root: u64, hhdm: u64, phys_base: u64) {
    let text = sym!(_stext);
    let rodata = sym!(_srodata);
    let data = sym!(_sdata);

    check_mapping(
        "kernel text",
        root,
        hhdm,
        text,
        phys_base + (text - KERNEL_BASE),
        false,
        true,
    );
    check_mapping(
        "kernel rodata",
        root,
        hhdm,
        rodata,
        phys_base + (rodata - KERNEL_BASE),
        false,
        false,
    );
    check_mapping(
        "kernel data",
        root,
        hhdm,
        data,
        phys_base + (data - KERNEL_BASE),
        true,
        false,
    );
    check_mapping(
        "hhdm text alias",
        root,
        hhdm,
        HHDM_BASE + phys_base + (text - KERNEL_BASE),
        phys_base + (text - KERNEL_BASE),
        false,
        false,
    );
    check_mapping(
        "hhdm rodata alias",
        root,
        hhdm,
        HHDM_BASE + phys_base + (rodata - KERNEL_BASE),
        phys_base + (rodata - KERNEL_BASE),
        false,
        false,
    );
    check_mapping(
        "hhdm data alias",
        root,
        hhdm,
        HHDM_BASE + phys_base + (data - KERNEL_BASE),
        phys_base + (data - KERNEL_BASE),
        true,
        false,
    );

    if unsafe { walk(root, 0, hhdm) }.is_some() {
        panic!("virtual address 0 is mapped");
    }
    if unsafe { walk(root, phys_base, hhdm) }.is_some() {
        panic!("identity map for kernel physical base {phys_base:#x} exists");
    }
    crate::println!("canq-x86: no identity map at 0 or {phys_base:#x}");
}

fn phys_to_virt(pa: u64) -> u64 {
    HHDM_BASE + pa
}

fn virt_to_phys(va: u64) -> Option<u64> {
    if va >= HHDM_BASE && va < HHDM_END {
        Some(va - HHDM_BASE)
    } else if va >= sym!(_kernel_start) && va < sym!(_kernel_end) {
        Some(KERNEL_PHYS_BASE.load(Ordering::Relaxed) + (va - sym!(_kernel_start)))
    } else {
        None
    }
}

fn layout_self_test() {
    assert_eq!(pml4_index(USER_TOP), 255);
    assert_eq!(pml4_index(HHDM_BASE), HHDM_PML4_START);
    assert_eq!(
        pml4_index(HHDM_END - 1),
        HHDM_PML4_START + HHDM_PML4_COUNT - 1
    );
    assert_eq!(pml4_index(HHDM_EXT_BASE), HHDM_EXT_PML4_START);
    assert_eq!(
        pml4_index(HHDM_EXT_BASE + (HHDM_EXT_PML4_COUNT as u64) * (1 << 39) - 1),
        HHDM_EXT_PML4_START + HHDM_EXT_PML4_COUNT - 1
    );
    assert_eq!(
        HHDM_EXT_BASE + (HHDM_EXT_PML4_COUNT as u64) * (1 << 39),
        VMALLOC_BASE
    );
    assert_eq!(pml4_index(VMALLOC_BASE), VMALLOC_PML4_START);
    assert_eq!(
        pml4_index(VMALLOC_END - 1),
        VMALLOC_PML4_START + VMALLOC_PML4_COUNT - 1
    );
    assert_eq!(pml4_index(PERCPU_BASE), PERCPU_PML4_INDEX);
    assert_eq!(pml4_index(PERCPU_BASE + PERCPU_SIZE - 1), PERCPU_PML4_INDEX);
    assert_eq!(pml4_index(KERNEL_BASE), KERNEL_PML4_INDEX);

    assert!(is_canonical(USER_TOP));
    assert!(is_canonical(HHDM_BASE));
    assert!(is_canonical(VMALLOC_BASE));
    assert!(is_canonical(PERCPU_BASE));
    assert!(is_canonical(KERNEL_BASE));
    assert!(!is_canonical(USER_TOP + 1));
    assert!(!is_canonical(HHDM_BASE - 1));
    assert!(!is_canonical(0x0000_8000_0000_0000));
    assert!(!is_canonical(0xffff_7fff_ffff_ffff));

    assert!(USER_TOP < HHDM_BASE);
    assert!(HHDM_END <= VMALLOC_BASE);
    assert!(VMALLOC_END <= PERCPU_BASE);
    assert!(PERCPU_BASE + PERCPU_SIZE <= KERNEL_BASE);
    assert_eq!(KERNEL_BASE.wrapping_add(KERNEL_IMAGE_SIZE), 0);
}

#[global_allocator]
static GLOBAL_ALLOCATOR: crate::slab_kernel::KernelAllocator =
    crate::slab_kernel::KernelAllocator;

#[alloc_error_handler]
fn alloc_error(layout: core::alloc::Layout) -> ! {
    panic!(
        "kernel allocation failed: size={} align={}",
        layout.size(),
        layout.align()
    );
}

struct X86Boot {
    start: u64,
    phys_base: u64,
    hhdm: u64,
    root: u64,
    lapic_phys: u64,
    cpu_count: u64,
    bsp_lapic_id: u32,
    mp_cpus: *mut *mut MpInfo,
    ap_count: usize,
    page_source: frames::PageSource,
}

impl X86Boot {
    const fn new() -> Self {
        Self {
            start: 0,
            phys_base: 0,
            hhdm: 0,
            root: 0,
            lapic_phys: 0,
            cpu_count: 0,
            bsp_lapic_id: 0,
            mp_cpus: core::ptr::null_mut(),
            ap_count: 0,
            page_source: frames::PageSource,
        }
    }
}

impl canq_common::boot::BootOps for X86Boot {
    fn info(&self) -> canq_common::boot::BootInfo {
        let info = boot_info();
        let mut boot = canq_common::boot::BootInfo::new("x86_64", 0, self.cpu_count as usize);
        if info.initramfs_size != 0 {
            boot = boot.with_initrd(info.initramfs_phys, info.initramfs_size);
        }
        boot
    }

    fn early(&mut self) {
        console::init();
        crate::println!();
        crate::println!("canq-x86: entered via Limine");
        unsafe {
            cpu::mask_pic();
            cpu::enable_sse();
        }
        let start = cpu::rdtsc();

        let base = unsafe { (*addr_of!(LIMINE_BASE_REVISION_TAG))[2] };
        if base != 0 {
            crate::println!("canq-x86: Limine base revision unsupported (tag={base})");
            cpu::halt();
        }
        stage("base revision", start);

        layout_self_test();
        crate::println!("canq-x86: layout self-test ok");
        stage("layout", start);

        let mut cmdline = [0u8; 256];
        let cmdline_len = unsafe {
            let response = (*addr_of!(EXECUTABLE_CMDLINE_REQUEST)).response;
            if response.is_null() || (*response).cmdline.is_null() {
                0
            } else {
                let src = (*response).cmdline;
                let mut len = 0;
                while len < cmdline.len() - 1 && *src.add(len) != 0 {
                    len += 1;
                }
                ptr::copy_nonoverlapping(src, cmdline.as_mut_ptr(), len);
                len
            }
        };
        let cmdline_bytes = &cmdline[..cmdline_len];
        parse_boot_args(cmdline_bytes);
        {
            let info = boot_info_mut();
            info.cmdline = cmdline;
            info.cmdline_len = cmdline_len;
        }
        if cmdline_len > 0 {
            crate::println!(
                "canq-x86: cmdline={}",
                core::str::from_utf8(cmdline_bytes).unwrap_or("?")
            );
        }
        trace::boot(trace::BOOT_START, 0, 0);
        stage("cmdline", start);

        let bootloader = unsafe {
            let boot = (*addr_of!(BOOTLOADER_INFO_REQUEST)).response;
            if boot.is_null() {
                None
            } else {
                Some((cstr((*boot).name), cstr((*boot).version)))
            }
        };
        if let Some((name, version)) = bootloader {
            crate::println!("canq-x86: bootloader {name} {version}");
        }

        let (phys_base, virt_base) = unsafe {
            let address = (*addr_of!(EXECUTABLE_ADDRESS_REQUEST)).response;
            if address.is_null() {
                crate::println!("canq-x86: executable address request missing");
                cpu::halt();
            }
            ((*address).physical_base, (*address).virtual_base)
        };
        crate::println!("canq-x86: executable physical={phys_base:#x} virtual={virt_base:#x}");
        if virt_base != KERNEL_BASE {
            crate::println!(
                "canq-x86: executable virtual base {virt_base:#x} != KERNEL_BASE {KERNEL_BASE:#x}"
            );
            cpu::halt();
        }
        KERNEL_PHYS_BASE.store(phys_base, Ordering::Relaxed);
        self.phys_base = phys_base;

        let limine_hhdm = unsafe {
            let hhdm = (*addr_of!(HHDM_REQUEST)).response;
            if hhdm.is_null() {
                crate::println!("canq-x86: HHDM request missing");
                cpu::halt();
            }
            (*hhdm).offset
        };
        crate::println!("canq-x86: Limine HHDM offset={limine_hhdm:#x}");
        self.hhdm = limine_hhdm;

        let paging_mode = unsafe {
            let paging = (*addr_of!(PAGING_MODE_REQUEST)).response;
            if paging.is_null() {
                crate::println!("canq-x86: paging mode request missing");
                cpu::halt();
            }
            (*paging).mode
        };
        crate::println!("canq-x86: paging mode={paging_mode}");
        if paging_mode != 0 {
            crate::println!("canq-x86: expected 4-level paging mode");
            cpu::halt();
        }

        let (cpu_count, bsp_lapic_id, mp_flags, mp_cpus) = unsafe {
            let mp = (*addr_of!(MP_REQUEST)).response;
            if mp.is_null() {
                crate::println!("canq-x86: MP request missing");
                cpu::halt();
            }
            ((*mp).cpu_count, (*mp).bsp_lapic_id, (*mp).flags, (*mp).cpus)
        };
        crate::println!("canq-x86: {cpu_count} CPUs, BSP LAPIC={bsp_lapic_id}");
        self.cpu_count = cpu_count;
        self.bsp_lapic_id = bsp_lapic_id;
        self.mp_cpus = mp_cpus;
        stage("requests", start);

        // Copy the memory map out of bootloader memory before it can be reused.
        let memmap_count = unsafe {
            let memmap = (*addr_of!(MEMMAP_REQUEST)).response;
            if memmap.is_null() {
                crate::println!("canq-x86: memory map request missing");
                cpu::halt();
            }
            let count = (*memmap).entry_count as usize;
            if count > MAX_MEMMAP_ENTRIES {
                crate::println!(
                    "canq-x86: memory map has {count} entries, bootinfo holds {MAX_MEMMAP_ENTRIES}"
                );
                cpu::halt();
            }
            let entries = (*memmap).entries;
            let info = boot_info_mut();
            for i in 0..count {
                let entry = *entries.add(i);
                info.memmap[i] = MemmapRecord {
                    base: (*entry).base,
                    length: (*entry).length,
                    kind: (*entry).kind,
                };
            }
            info.memmap_count = count;
            info.limine_hhdm = limine_hhdm;
            info.kernel_phys_base = phys_base;
            info.kernel_virt_base = virt_base;
            info.cpu_count = cpu_count;
            info.bsp_lapic_id = bsp_lapic_id;
            info.mp_flags = mp_flags;
            info.mp_cpus = mp_cpus;
            count
        };

        let (initramfs_phys, initramfs_size) = unsafe {
            let mut found = (0u64, 0u64);
            let response = (*addr_of!(MODULE_REQUEST)).response;
            if response.is_null() {
                crate::println!("canq-x86: no Limine modules");
            } else {
                let count = (*response).module_count as usize;
                for index in 0..count {
                    let file = *(*response).modules.add(index);
                    if file.is_null() {
                        continue;
                    }
                    let raw = (*file).address as u64;
                    let size = (*file).size;
                    let phys = if raw >= HHDM_BASE {
                        raw - HHDM_BASE
                    } else {
                        raw
                    };
                    let path = cstr((*file).path);
                    crate::println!(
                        "canq-x86: module {index} {path} addr={raw:#x} phys={phys:#x} size={size}"
                    );
                    if path.ends_with("initramfs.cpio") && found.1 == 0 {
                        found = (phys, size);
                    }
                }
            }
            let info = boot_info_mut();
            info.initramfs_phys = found.0;
            info.initramfs_size = found.1;
            found
        };
        if initramfs_size == 0 {
            crate::println!("canq-x86: no initramfs module loaded");
        } else {
            crate::println!("canq-x86: initramfs phys={initramfs_phys:#x} size={initramfs_size}");
        }

        let fb = unsafe {
            let response = (*addr_of!(FRAMEBUFFER_REQUEST)).response;
            if response.is_null() || (*response).framebuffer_count == 0 {
                None
            } else {
                let entry = *(*response).framebuffers;
                if entry.is_null() {
                    None
                } else {
                    let raw = (*entry).address as u64;
                    let phys = if raw >= HHDM_BASE {
                        raw - HHDM_BASE
                    } else {
                        raw
                    };
                    Some((
                        phys,
                        (*entry).width,
                        (*entry).height,
                        (*entry).pitch,
                        (*entry).bpp,
                        (*entry).red_mask_size,
                        (*entry).red_mask_shift,
                        (*entry).green_mask_size,
                        (*entry).green_mask_shift,
                        (*entry).blue_mask_size,
                        (*entry).blue_mask_shift,
                    ))
                }
            }
        };
        if let Some((phys, width, height, pitch, bpp, rs, rsh, gs, gsh, bs, bsh)) = fb {
            let info = boot_info_mut();
            info.fb_phys = phys;
            info.fb_width = width;
            info.fb_height = height;
            info.fb_pitch = pitch;
            info.fb_bpp = bpp;
            info.fb_red_size = rs;
            info.fb_red_shift = rsh;
            info.fb_green_size = gs;
            info.fb_green_shift = gsh;
            info.fb_blue_size = bs;
            info.fb_blue_shift = bsh;
            crate::println!(
                "canq-x86: framebuffer {}x{} pitch={} bpp={} phys={phys:#x} rgb={rs}/{gs}/{bs}",
                width,
                height,
                pitch,
                bpp
            );
        } else {
            crate::println!("canq-x86: no Limine framebuffer");
        }

        let info = boot_info();
        crate::println!("canq-x86: memory map: {memmap_count} entries (copied)");
        for entry in &info.memmap[..memmap_count] {
            let end = entry.base.wrapping_add(entry.length);
            crate::println!(
                "  {:#018x}-{:#018x} {:<24} {}",
                entry.base,
                end,
                memmap_kind(entry.kind),
                entry.length
            );
        }
        self.start = start;
        stage("bootinfo", start);
    }

    fn memory(&mut self) {
        let info = boot_info();
        let limine_hhdm = self.hhdm;
        let phys_base = self.phys_base;
        if !cpu::cpu_has_nx() {
            crate::println!("canq-x86: CPU does not support NX");
            cpu::halt();
        }
        let allow_1g = cpu::cpu_has_1g_pages();
        let has_smep = cpu::cpu_has_smep();
        let has_smap = cpu::cpu_has_smap();
        crate::println!(
            "canq-x86: cpu: NX=yes 1G={} SMEP={} SMAP={} SYSCALL={}",
            yes(allow_1g),
            yes(has_smep),
            yes(has_smap),
            yes(cpu::cpu_has_syscall())
        );

        let entries = &info.memmap[..info.memmap_count];
        frames::init(entries);
        if info.initramfs_size != 0 {
            frames::reserve_module(info.initramfs_phys, info.initramfs_size);
        }
        stage("frames", self.start);

        let mut pt = PageTableBuilder::new(limine_hhdm, &mut self.page_source, allow_1g);

        let hhdm_mapped = map_hhdm(&mut pt, entries);
        crate::println!("canq-x86: HHDM maps {hhdm_mapped:#x} bytes of RAM");
        trace::boot(
            trace::BOOT_FRAMES,
            hhdm_mapped,
            frames::free_frames() as u64,
        );

        let sections = kernel_sections();
        map_kernel_image(&mut pt, phys_base, &sections);
        map_kernel_hhdm_alias(&mut pt, phys_base, &sections);

        for index in VMALLOC_PML4_START..VMALLOC_PML4_START + VMALLOC_PML4_COUNT {
            pt.precreate_pdpt(index);
        }
        crate::println!(
            "canq-x86: pre-created {} VMALLOC PDPTs (PML4 {}-{})",
            VMALLOC_PML4_COUNT,
            VMALLOC_PML4_START,
            VMALLOC_PML4_START + VMALLOC_PML4_COUNT - 1
        );

        let lapic_phys = apic::phys_base();
        pt.map_4k(
            LAPIC_MMIO_BASE,
            lapic_phys,
            PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX | PTE_PCD | PTE_PWT,
        );
        crate::println!("canq-x86: LAPIC MMIO {lapic_phys:#x} -> {LAPIC_MMIO_BASE:#x}");

        let root = pt.root();
        let pages_1g = pt.pages_1g();
        let pages_2m = pt.pages_2m();
        let pages_4k = pt.pages_4k();
        self.root = root;
        self.lapic_phys = lapic_phys;

        for index in 0..KERNEL_PML4_START {
            assert!(
                pt.root_entry(index) == 0,
                "kernel PML4 user entry {index} is not empty"
            );
        }
        assert!(pt.root_entry(VMALLOC_PML4_START) & PTE_PRESENT != 0);
        assert!(pt.root_entry(PERCPU_PML4_INDEX) == 0);
        assert!(pt.root_entry(KERNEL_PML4_INDEX) & PTE_PRESENT != 0);
        drop(pt);
        let (free_frames, allocated_frames, reserved_frames) = frames::stats();

        crate::println!(
            "canq-x86: kernel PML4 phys={root:#x}, frames free={free_frames} allocated={allocated_frames} reserved={reserved_frames}, pages: 1G={pages_1g} 2M={pages_2m} 4K={pages_4k}"
        );
        crate::println!(
            "canq-x86: PML4 user half empty; VMALLOC and kernel image present; PERCPU unmapped"
        );
    }

    fn paging(&mut self) {
        let root = self.root;
        set_kernel_root(root);
        verify_layout(root, self.hhdm, self.phys_base);
        check_mapping(
            "lapic mmio",
            root,
            self.hhdm,
            LAPIC_MMIO_BASE,
            self.lapic_phys,
            true,
            false,
        );
        stage("page tables", self.start);
        trace::boot(trace::BOOT_PAGING, root, self.phys_base);
    }

    fn irq(&mut self) {
        unsafe {
            gdt::init();
            idt::init();
            gdt::load();
            gdt::load_tr(0);
            crate::user::setup_syscall_msrs();
            idt::load();
        }
        crate::println!("canq-x86: GDT/TSS/IDT loaded");
        canq_common::cpu::self_test::<cpu::X86Cpu>();
        stage("descriptors", self.start);
        trace::boot(trace::BOOT_IRQ, self.lapic_phys, self.bsp_lapic_id as u64);
    }

    fn smp(&mut self) {
        let root = self.root;
        let mp_cpus = self.mp_cpus;
        let cpu_count = self.cpu_count;
        let bsp_lapic_id = self.bsp_lapic_id;
        task::init();
        let ap_online = unsafe { smp::start_aps(mp_cpus, cpu_count, bsp_lapic_id) };
        let expected_aps = cpu_count.saturating_sub(1);
        crate::println!("canq-x86: SMP online {ap_online}/{expected_aps} APs");
        if ap_online < expected_aps {
            crate::println!("canq-x86: warning: not all APs came online");
        }
        self.ap_count = expected_aps as usize;
        stage("smp", self.start);
        trace::boot(trace::BOOT_SMP, ap_online, expected_aps);

        crate::println!("canq-x86: enabling NX/WP");
        unsafe {
            cpu::enable_nx_wp();
        }
        crate::println!("canq-x86: switching CR3");
        unsafe {
            cpu::switch_to_kernel_pml4(root);
        }
        let cr3 = unsafe { cpu::read_cr3() };
        crate::println!("canq-x86: CR3 switched to {cr3:#x}");
        if cr3 != root {
            panic!("CR3 readback {cr3:#x} != kernel PML4 {root:#x}");
        }
        let cr0 = unsafe { cpu::read_cr0() };
        let cr4 = unsafe { cpu::read_cr4() };
        let efer = unsafe { cpu::rdmsr(0xc000_0080) };
        crate::println!(
            "canq-x86: protections: CR0.WP={} EFER.NXE={} CR4.PGE={} SMEP={} SMAP={}",
            yes(cr0 & (1 << 16) != 0),
            yes(efer & (1 << 11) != 0),
            yes(cr4 & (1 << 7) != 0),
            yes(cr4 & (1 << 20) != 0),
            yes(cr4 & (1 << 21) != 0)
        );
        crate::println!(
            "canq-x86: SMP online {} APs after BSP CR3 switch",
            smp::online()
        );
        stage("cr3 switch", self.start);

        let bsp_percpu = percpu::get(0);
        unsafe {
            (*bsp_percpu).user_rsp = 0;
            (*bsp_percpu).kernel_rsp = percpu::bsp_kernel_stack_top();
            (*bsp_percpu).cpu_index = 0;
            (*bsp_percpu).lapic_id = bsp_lapic_id as u64;
            (*bsp_percpu).apic_base = LAPIC_MMIO_BASE;
            (*bsp_percpu).online = 1;
            (*bsp_percpu).ipi_count = 0;
            percpu::set_gs_base(bsp_percpu as u64);
            percpu::set_kernel_gs_base(0);
        }
        crate::println!("canq-x86: per-CPU 0 ready (GS base set)");
        trace::record(trace::SMP_ONLINE, 0, bsp_lapic_id as u64, 0);

        frames::self_test();
        unsafe {
            mm::self_test();
        }
        task::self_test();
        task::priority_self_test();
        assert!(slab_kernel::self_test(), "slab allocator self-test failed");
        assert!(
            slab_kernel::fallback_self_test(),
            "fallback allocator self-test failed"
        );
        assert!(
            slab_kernel::page_self_test(),
            "page reclaim self-test failed"
        );
        assert!(
            slab_kernel::large_self_test(),
            "large chunk allocator self-test failed"
        );
        assert!(
            slab_kernel::virtual_segment_self_test(),
            "virtual segment self-test failed"
        );
        assert!(
            slab_kernel::alloc_self_test(),
            "Box/Vec allocator self-test failed"
        );
        let segments = slab_kernel::segment_stats();
        crate::println!(
            "canq-x86: slab segments={} free_pages={} virtual_chunks={} virtual_bytes={} mapped_bytes={}",
            segments.segments,
            segments.free_pages,
            segments.virtual_chunks,
            segments.virtual_bytes,
            segments.virtual_mapped_bytes
        );
        let vmalloc = vmalloc::stats();
        crate::println!(
            "canq-x86: vmalloc total={} used={} free={} pending={} lost={}",
            vmalloc.total_bytes,
            vmalloc.used_bytes,
            vmalloc.free_bytes,
            vmalloc.pending_ranges,
            vmalloc.lost_pages
        );
    }

    fn devices(&mut self) {
        let root = self.root;
        let phys_base = self.phys_base;
        let lapic_phys = self.lapic_phys;
        let bsp_lapic_id = self.bsp_lapic_id;
        let ap_count = self.ap_count;
        let lapic_id = unsafe { apic::init_bsp() };
        if lapic_id as u32 != bsp_lapic_id {
            crate::println!("canq-x86: LAPIC id {lapic_id} != Limine BSP LAPIC {bsp_lapic_id}");
        }
        stage("lapic", self.start);

        cpu::interrupts_enable();
        let timer_ticks = apic::wait_ticks(3, 5_000_000_000);
        cpu::interrupts_disable();
        crate::println!("canq-x86: LAPIC timer observed {timer_ticks} ticks");
        if timer_ticks < 3 {
            panic!("LAPIC timer did not deliver interrupts");
        }
        stage("timer", self.start);

        task::preempt_self_test();

        if ap_count > 0 {
            task::ap_self_test(ap_count);
            task::migration_self_test(ap_count);
            task::running_migration_self_test(ap_count);
            tlb::self_test(ap_count);
        }
        if ap_count > 0 {
            let mut before = [0u64; percpu::MAX_CPUS];
            for i in 1..=ap_count {
                before[i] = unsafe { (*percpu::get(i)).ipi_count };
            }

            unsafe {
                apic::send_ipi_all_but_self(0xfe);
            }

            let ipi_start = cpu::rdtsc();
            let mut acked;
            loop {
                acked = 0;
                for i in 1..=ap_count {
                    if unsafe { (*percpu::get(i)).ipi_count } > before[i] {
                        acked += 1;
                    }
                }
                if acked == ap_count {
                    break;
                }
                if cpu::rdtsc().wrapping_sub(ipi_start) > 5_000_000_000 {
                    break;
                }
                core::hint::spin_loop();
            }

            crate::println!("canq-x86: IPI acknowledged by {acked}/{ap_count} APs");
            if acked < ap_count {
                crate::println!("canq-x86: warning: not all APs acknowledged the IPI");
            }
        }
        stage("ipi", self.start);

        let block_present = virtio_blk::init();
        if block_present {
            match virtio_blk::bump_boot_counter() {
                Some(counter) => crate::println!(
                    "canq-x86: virtio-blk {} MiB boot-counter={}",
                    virtio_blk::capacity_sectors() / 2048,
                    counter
                ),
                None => crate::println!(
                    "canq-x86: virtio-blk {} MiB boot-counter=unavailable",
                    virtio_blk::capacity_sectors() / 2048
                ),
            }
        } else {
            crate::println!("canq-x86: no virtio-blk device");
        }

        let ioapic_base = unsafe { vmalloc::ioremap(&mut self.page_source, IOAPIC_MMIO_PHYS, PAGE_SIZE) };
        crate::println!("canq-x86: IOAPIC ioremap {IOAPIC_MMIO_PHYS:#x} -> {ioapic_base:#x}");
        check_mapping(
            "ioapic ioremap",
            root,
            HHDM_BASE,
            ioapic_base,
            IOAPIC_MMIO_PHYS,
            true,
            false,
        );
        unsafe {
            ioapic::init(ioapic_base);
            apic::start_pit_irq();
            // QEMU/PC firmware maps ISA IRQ0 to GSI2 (the standard IRQ0
            // override), so the PIT is on IOAPIC pin 2.
            ioapic::route_irq(ioapic_base, 2, 33, bsp_lapic_id);
            ioapic::route_irq(ioapic_base, 1, 34, bsp_lapic_id);
            ioapic::route_irq(ioapic_base, 12, 35, bsp_lapic_id);
            ps2::init();
        }
        crate::irq::init();
        crate::irq::self_test();
        if virtio_blk::present() && !virtio_blk::enable_irq(ioapic_base, bsp_lapic_id) {
            crate::println!("canq-x86: virtio-blk irq unavailable; polling");
        }
        if virt_to_phys(ioapic_base).is_some() {
            panic!("virt_to_phys accepted a VMALLOC ioremap address");
        }

        cpu::interrupts_enable();
        let pit_observed = apic::wait_pit_ticks(3, 5_000_000_000);
        cpu::interrupts_disable();
        crate::println!("canq-x86: PIT IRQ0 observed {pit_observed} ticks");
        if pit_observed < 3 {
            crate::println!("canq-x86: warning: PIT IRQ0 did not fire");
        }
        stage("pit", self.start);
        trace::boot(trace::BOOT_DEVICES, ioapic_base, IOAPIC_MMIO_PHYS);
        let block: Option<&dyn canq_common::arch::BlockDevice> = if virtio_blk::present() {
            Some(&arch_traits::BLOCK)
        } else {
            None
        };
        arch_traits::bindings(&arch_traits::IoApic::new(ioapic_base), block);
        canq_common::arch::Console::write_bytes(
            &arch_traits::CONSOLE,
            b"canq-x86: arch console trait ok\n",
        );
        let input_refs: [&dyn canq_common::arch::InputDevice; 2] =
            [&arch_traits::INPUTS[0], &arch_traits::INPUTS[1]];
        let summary = canq_common::arch::summarize(&arch_traits::TIMER, block, &input_refs);
        if summary.block_sectors == 0 {
            crate::println!(
                "canq-x86: arch devices timer={}Hz block=none inputs={}",
                summary.timer_hz,
                summary.inputs
            );
        } else {
            crate::println!(
                "canq-x86: arch devices timer={}Hz block={}MiB inputs={}",
                summary.timer_hz,
                summary.block_sectors / 2048,
                summary.inputs
            );
        }

        // Use a VMALLOC stack with an unmapped guard page for the BSP's syscall
        // and user-interrupt path.
        const KERNEL_STACK_PAGES: usize = 32;
        let kernel_stack_top = unsafe { vmalloc::kernel_stack(&mut self.page_source, KERNEL_STACK_PAGES) };
        let kernel_stack_guard = kernel_stack_top - (KERNEL_STACK_PAGES as u64 + 1) * PAGE_SIZE;
        if unsafe { walk(root, kernel_stack_guard, HHDM_BASE) }.is_some() {
            panic!("kernel stack guard page is mapped");
        }
        let stack_leaf = unsafe { walk(root, kernel_stack_top - PAGE_SIZE, HHDM_BASE) }
            .unwrap_or_else(|| panic!("kernel stack top page is not mapped"));
        assert!(stack_leaf.flags & PTE_WRITE != 0);
        assert!(stack_leaf.flags & PTE_NX != 0);
        assert!(stack_leaf.flags & PTE_USER == 0);
        if virt_to_phys(kernel_stack_top - PAGE_SIZE).is_some() {
            panic!("virt_to_phys accepted a VMALLOC kernel stack address");
        }
        task::set_boot_stack(kernel_stack_top);
        crate::println!(
            "canq-x86: vmalloc kernel stack top={kernel_stack_top:#x} guard={kernel_stack_guard:#x} ({KERNEL_STACK_PAGES} pages)"
        );
        stage("vmalloc", self.start);

        // From here on the fixed HHDM base is authoritative.
        verify_layout(root, HHDM_BASE, phys_base);
        check_mapping(
            "lapic mmio",
            root,
            HHDM_BASE,
            LAPIC_MMIO_BASE,
            lapic_phys,
            true,
            false,
        );

        let text_va = sym!(_stext);
        let text_phys = phys_base + (text_va - KERNEL_BASE);
        let through_hhdm = unsafe { ptr::read_volatile((HHDM_BASE + text_phys) as *const u64) };
        let through_kernel = unsafe { ptr::read_volatile(text_va as *const u64) };
        if through_hhdm != through_kernel {
            panic!("HHDM alias of kernel text differs: {through_hhdm:#x} != {through_kernel:#x}");
        }
        crate::println!("canq-x86: HHDM alias of kernel text matches: {through_hhdm:#x}");

        let round_trip = virt_to_phys(phys_to_virt(text_phys));
        if round_trip != Some(text_phys) {
            panic!(
                "phys_to_virt/virt_to_phys round trip failed: {:#x} -> {:?}",
                text_phys, round_trip
            );
        }
        crate::println!(
            "canq-x86: phys_to_virt({text_phys:#x})={:#x}, round trip ok",
            phys_to_virt(text_phys)
        );
        stage("self test", self.start);

        crate::println!(
            "canq-x86: kernel PML4 active, no identity map, hhdm={HHDM_BASE:#x}, kernel={KERNEL_BASE:#x}"
        );
        unsafe {
            fb::init(&mut self.page_source);
        }
        vmalloc::enable_reclaim();
        stage("user setup", self.start);
    }

    fn scheduler(&mut self) -> ! {
        unsafe {
            user::run(&mut self.page_source, self.root);
        }
    }
}

#[no_mangle]
pub extern "C" fn kmain() -> ! {
    let mut boot = X86Boot::new();
    canq_common::boot::run(&mut boot)
}
