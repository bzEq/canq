//! x86_64 virtual address-space constants from `docs/vm-layout.md`.

pub const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;

pub const HHDM_BASE: u64 = 0xffff_8000_0000_0000;
pub const HHDM_SIZE: u64 = 8 * 1024 * 1024 * 1024 * 1024;
pub const HHDM_END: u64 = HHDM_BASE + HHDM_SIZE;
pub const HHDM_EXT_BASE: u64 = 0xffff_8800_0000_0000;

pub const VMALLOC_BASE: u64 = 0xffff_9000_0000_0000;
pub const VMALLOC_SIZE: u64 = 16 * 1024 * 1024 * 1024 * 1024;
pub const VMALLOC_END: u64 = VMALLOC_BASE + VMALLOC_SIZE;

pub const PERCPU_BASE: u64 = 0xffff_fe00_0000_0000;
pub const PERCPU_SIZE: u64 = 512 * 1024 * 1024 * 1024;

pub const KERNEL_BASE: u64 = 0xffff_ffff_8000_0000;
pub const KERNEL_IMAGE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

pub const USER_CODE_BASE: u64 = 0x0000_0000_0040_0000;
pub const USER_DATA_BASE: u64 = 0x0000_0000_0060_0000;
pub const USER_REPORT_BASE: u64 = 0x0000_0000_0060_1000;
pub const USER_STACK_TOP: u64 = 0x0000_7fff_ffff_0000;
/// Anonymous mappings grow up from 4 GiB; the heap window starts at 8 GiB.
pub const USER_PIE_BASE: u64 = 0x0000_0000_1000_0000;
pub const USER_INTERP_BASE: u64 = 0x0000_0000_4000_0000;
pub const USER_MMAP_BASE: u64 = 0x0000_0001_0000_0000;
pub const USER_MMAP_LIMIT: u64 = 0x0000_0003_0000_0000;
pub const USER_BRK_BASE: u64 = 0x0000_0002_0000_0000;
pub const USER_BRK_LIMIT: u64 = USER_BRK_BASE + 512 * 1024 * 1024;

// First VMALLOC pages, used for the local APIC and IOAPIC MMIO windows during
// bring-up.
pub const LAPIC_MMIO_BASE: u64 = VMALLOC_BASE;
pub const LAPIC_MMIO_PHYS: u64 = 0xfee0_0000;
pub const IOAPIC_MMIO_PHYS: u64 = 0xfec0_0000;

pub const HHDM_PML4_START: usize = 256;
pub const HHDM_PML4_COUNT: usize = 16;
pub const HHDM_EXT_PML4_START: usize = 272;
pub const HHDM_EXT_PML4_COUNT: usize = 16;

pub const VMALLOC_PML4_START: usize = 288;
pub const VMALLOC_PML4_COUNT: usize = 32;

pub const PERCPU_PML4_INDEX: usize = 508;
pub const KERNEL_PML4_INDEX: usize = 511;
pub const KERNEL_PML4_START: usize = 256;

#[inline]
pub const fn is_canonical(va: u64) -> bool {
    // 4-level paging: sign-extend bit 47 and compare with bits 63:47.
    ((((va << 16) as i64) >> 16) as u64) == va
}

#[inline]
pub const fn pml4_index(va: u64) -> usize {
    ((va >> 39) & 0x1ff) as usize
}

#[inline]
pub const fn pdpt_index(va: u64) -> usize {
    ((va >> 30) & 0x1ff) as usize
}

#[inline]
pub const fn pd_index(va: u64) -> usize {
    ((va >> 21) & 0x1ff) as usize
}

#[inline]
pub const fn pt_index(va: u64) -> usize {
    ((va >> 12) & 0x1ff) as usize
}
