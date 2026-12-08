//! Early x86_64 page-table construction.
//!
//! The boot path builds the final kernel PML4 through the bootloader HHDM
//! before switching CR3.  All physical access in this module therefore takes
//! an explicit direct-map offset.

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{pd_index, pdpt_index, pml4_index, pt_index};

pub const PAGE_SIZE: u64 = 4096;
pub const PAGE_2M: u64 = 2 * 1024 * 1024;
pub const PAGE_1G: u64 = 1024 * 1024 * 1024;

pub const PTE_PRESENT: u64 = 1 << 0;
pub const PTE_WRITE: u64 = 1 << 1;
pub const PTE_USER: u64 = 1 << 2;
pub const PTE_PWT: u64 = 1 << 3;
pub const PTE_PCD: u64 = 1 << 4;
#[allow(dead_code)]
pub const PTE_ACCESSED: u64 = 1 << 5;
#[allow(dead_code)]
pub const PTE_DIRTY: u64 = 1 << 6;
pub const PTE_HUGE: u64 = 1 << 7;
pub const PTE_GLOBAL: u64 = 1 << 8;
/// Software-only copy-on-write marker for a read-only user leaf.
pub const PTE_COW: u64 = 1 << 9;
pub const PTE_NX: u64 = 1 << 63;

pub const PTE_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

static KERNEL_ROOT: AtomicU64 = AtomicU64::new(0);

pub fn set_kernel_root(root: u64) {
    KERNEL_ROOT.store(root, Ordering::Relaxed);
}

pub fn kernel_root() -> u64 {
    KERNEL_ROOT.load(Ordering::Relaxed)
}

#[inline]
pub const fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

#[inline]
pub const fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

/// Source of zeroed-on-demand 4 KiB frames for page tables.
///
/// The kernel uses the physical frame allocator; Kani/tests can provide a
/// mock implementation.
pub trait FrameSource {
    fn alloc_frame(&mut self) -> u64;
}

/// # Safety
/// `hhdm + phys` must be a valid, writable mapping of a full page.
pub unsafe fn zero_frame(hhdm: u64, phys: u64) {
    ptr::write_bytes((hhdm + phys) as *mut u8, 0, PAGE_SIZE as usize);
}

pub struct PageTableBuilder<'a> {
    hhdm: u64,
    alloc: &'a mut dyn FrameSource,
    root: u64,
    allow_1g: bool,
    pages_1g: u64,
    pages_2m: u64,
    pages_4k: u64,
}

impl<'a> PageTableBuilder<'a> {
    pub fn new(hhdm: u64, alloc: &'a mut dyn FrameSource, allow_1g: bool) -> Self {
        let root = alloc.alloc_frame();
        // Safety: the allocator only hands out frames covered by the boot HHDM.
        unsafe { zero_frame(hhdm, root) };
        Self::from_root(hhdm, alloc, root, allow_1g)
    }

    pub fn from_root(hhdm: u64, alloc: &'a mut dyn FrameSource, root: u64, allow_1g: bool) -> Self {
        assert!(root & (PAGE_SIZE - 1) == 0, "unaligned PML4");
        Self {
            hhdm,
            alloc,
            root,
            allow_1g,
            pages_1g: 0,
            pages_2m: 0,
            pages_4k: 0,
        }
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    pub fn pages_1g(&self) -> u64 {
        self.pages_1g
    }

    pub fn pages_2m(&self) -> u64 {
        self.pages_2m
    }

    pub fn pages_4k(&self) -> u64 {
        self.pages_4k
    }

    pub fn root_entry(&self, index: usize) -> u64 {
        self.read(self.root, index)
    }

    fn read(&self, table: u64, index: usize) -> u64 {
        // Safety: `table` is a page-table frame mapped by the boot HHDM.
        unsafe { ptr::read_volatile((self.hhdm + table + index as u64 * 8) as *const u64) }
    }

    fn write(&mut self, table: u64, index: usize, value: u64) {
        // Safety: `table` is a page-table frame mapped by the boot HHDM.
        unsafe { ptr::write_volatile((self.hhdm + table + index as u64 * 8) as *mut u64, value) }
    }

    fn alloc_table(&mut self) -> u64 {
        let frame = self.alloc.alloc_frame();
        // Safety: the allocator only hands out frames covered by the boot HHDM.
        unsafe { zero_frame(self.hhdm, frame) };
        frame
    }

    /// Allocate a zeroed 4 KiB data frame through this builder's source.
    /// This keeps page-table and leaf allocation on the same `FrameSource`.
    pub fn alloc_zeroed_frame(&mut self) -> u64 {
        self.alloc_table()
    }

    fn table_flags(user: bool) -> u64 {
        let mut flags = PTE_PRESENT | PTE_WRITE;
        if user {
            flags |= PTE_USER;
        }
        flags
    }

    fn ensure_table(&mut self, table: u64, index: usize, user: bool) -> u64 {
        let entry = self.read(table, index);
        if entry & PTE_PRESENT != 0 {
            if entry & PTE_HUGE != 0 {
                panic!("huge page where a page table was expected");
            }
            entry & PTE_ADDR_MASK
        } else {
            let next = self.alloc_table();
            self.write(table, index, next | Self::table_flags(user));
            next
        }
    }

    /// Map one 4 KiB page.  Splits larger leaves when a more specific
    /// protection is requested for part of an existing large mapping.
    pub fn map_4k(&mut self, virt: u64, phys: u64, flags: u64) {
        assert!(virt & (PAGE_SIZE - 1) == 0, "unaligned virtual address");
        assert!(phys & (PAGE_SIZE - 1) == 0, "unaligned physical address");
        assert!(flags & PTE_HUGE == 0, "huge bit in 4 KiB leaf");

        let user = flags & PTE_USER != 0;
        let i4 = pml4_index(virt);
        let i3 = pdpt_index(virt);
        let i2 = pd_index(virt);
        let i1 = pt_index(virt);

        let pdpt = self.ensure_table(self.root, i4, user);
        if self.read(pdpt, i3) & PTE_HUGE != 0 {
            self.split_1g(pdpt, i3, user);
        }
        let pd = self.ensure_table(pdpt, i3, user);
        if self.read(pd, i2) & PTE_HUGE != 0 {
            self.split_2m(pd, i2, user);
        }
        let pt = self.ensure_table(pd, i2, user);

        let leaf = (phys & PTE_ADDR_MASK) | (flags & !PTE_ADDR_MASK) | PTE_PRESENT;
        self.write(pt, i1, leaf);
        self.pages_4k += 1;
    }

    /// Map one 2 MiB page.
    pub fn map_2m(&mut self, virt: u64, phys: u64, flags: u64) {
        assert!(virt & (PAGE_2M - 1) == 0, "unaligned virtual address");
        assert!(phys & (PAGE_2M - 1) == 0, "unaligned physical address");
        assert!(flags & PTE_HUGE == 0, "huge bit in caller flags");

        let user = flags & PTE_USER != 0;
        let i4 = pml4_index(virt);
        let i3 = pdpt_index(virt);
        let i2 = pd_index(virt);

        let pdpt = self.ensure_table(self.root, i4, user);
        if self.read(pdpt, i3) & PTE_HUGE != 0 {
            self.split_1g(pdpt, i3, user);
        }
        let pd = self.ensure_table(pdpt, i3, user);
        let old = self.read(pd, i2);
        if old & PTE_PRESENT != 0 && old & PTE_HUGE == 0 {
            panic!("cannot replace a 4 KiB page table with a 2 MiB leaf");
        }

        let leaf = (phys & PTE_ADDR_MASK) | flags | PTE_PRESENT | PTE_HUGE;
        self.write(pd, i2, leaf);
        self.pages_2m += 1;
    }

    /// Map one 1 GiB page.
    pub fn map_1g(&mut self, virt: u64, phys: u64, flags: u64) {
        assert!(virt & (PAGE_1G - 1) == 0, "unaligned virtual address");
        assert!(phys & (PAGE_1G - 1) == 0, "unaligned physical address");
        assert!(flags & PTE_HUGE == 0, "huge bit in caller flags");

        let user = flags & PTE_USER != 0;
        let i4 = pml4_index(virt);
        let i3 = pdpt_index(virt);

        let pdpt = self.ensure_table(self.root, i4, user);
        let old = self.read(pdpt, i3);
        if old & PTE_PRESENT != 0 {
            panic!("PDPT slot already populated before 1 GiB leaf");
        }

        let leaf = (phys & PTE_ADDR_MASK) | flags | PTE_PRESENT | PTE_HUGE;
        self.write(pdpt, i3, leaf);
        self.pages_1g += 1;
    }

    /// Map `len` bytes using the largest leaves supported by the CPU and
    /// permitted by virtual/physical alignment.
    pub fn map_range(&mut self, mut virt: u64, mut phys: u64, mut len: u64, flags: u64) {
        if len == 0 {
            return;
        }
        assert!(
            virt.checked_add(len).is_some() && phys.checked_add(len).is_some(),
            "mapping range overflow"
        );
        assert!(
            virt & (PAGE_SIZE - 1) == 0 && phys & (PAGE_SIZE - 1) == 0,
            "unaligned mapping range"
        );

        while len > 0 {
            if self.allow_1g
                && virt & (PAGE_1G - 1) == 0
                && phys & (PAGE_1G - 1) == 0
                && len >= PAGE_1G
            {
                self.map_1g(virt, phys, flags);
                virt += PAGE_1G;
                phys += PAGE_1G;
                len -= PAGE_1G;
            } else if virt & (PAGE_2M - 1) == 0 && phys & (PAGE_2M - 1) == 0 && len >= PAGE_2M {
                self.map_2m(virt, phys, flags);
                virt += PAGE_2M;
                phys += PAGE_2M;
                len -= PAGE_2M;
            } else {
                self.map_4k(virt, phys, flags);
                virt += PAGE_SIZE;
                phys += PAGE_SIZE;
                len -= PAGE_SIZE;
            }
        }
    }

    fn split_1g(&mut self, pdpt: u64, index: usize, user: bool) {
        let old = self.read(pdpt, index);
        assert!(old & PTE_PRESENT != 0 && old & PTE_HUGE != 0);

        let base = old & PTE_ADDR_MASK;
        let flags = old & !(PTE_ADDR_MASK | PTE_HUGE);
        let pd = self.alloc_table();

        for i in 0..512 {
            let leaf = (base + i as u64 * PAGE_2M) | flags | PTE_HUGE;
            self.write(pd, i, leaf);
        }
        self.write(pdpt, index, pd | Self::table_flags(user));
    }

    fn split_2m(&mut self, pd: u64, index: usize, user: bool) {
        let old = self.read(pd, index);
        assert!(old & PTE_PRESENT != 0 && old & PTE_HUGE != 0);

        let base = old & PTE_ADDR_MASK;
        let flags = old & !(PTE_ADDR_MASK | PTE_HUGE);
        let pt = self.alloc_table();

        for i in 0..512 {
            let leaf = (base + i as u64 * PAGE_SIZE) | flags;
            self.write(pt, i, leaf);
        }
        self.write(pd, index, pt | Self::table_flags(user));
    }

    /// Allocate an empty PDPT for a VMALLOC PML4 slot.  The slot is shared
    /// by every future user PML4 through the kernel PML4 copy.
    pub fn precreate_pdpt(&mut self, index: usize) {
        assert!(index < 512);
        assert!(self.read(self.root, index) & PTE_PRESENT == 0);
        let table = self.alloc_table();
        self.write(self.root, index, table | PTE_PRESENT | PTE_WRITE);
    }
}

#[derive(Clone, Copy)]
pub struct WalkResult {
    pub phys: u64,
    pub flags: u64,
    /// 3 = 1 GiB, 2 = 2 MiB, 1 = 4 KiB.
    pub level: u8,
}

/// Copy PML4 entries 256..511 from the kernel root into a user root.
///
/// # Safety
/// Both roots must be mapped by `hhdm`; the destination root must have an
/// empty upper half.
pub unsafe fn copy_kernel_half(dst_root: u64, src_root: u64, hhdm: u64) {
    let dst = (hhdm + dst_root) as *mut u64;
    let src = (hhdm + src_root) as *const u64;
    for index in 256..512 {
        ptr::write_volatile(dst.add(index), ptr::read_volatile(src.add(index)));
    }
}

/// Walk a 4-level page table without modifying it.
///
/// # Safety
/// `root` and every table reachable from it must be mapped by `hhdm`.
pub unsafe fn walk(root: u64, virt: u64, hhdm: u64) -> Option<WalkResult> {
    let read = |table: u64, index: usize| -> u64 {
        ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
    };

    let pml4e = read(root, pml4_index(virt));
    if pml4e & PTE_PRESENT == 0 {
        return None;
    }
    let pdpt = pml4e & PTE_ADDR_MASK;

    let pdpte = read(pdpt, pdpt_index(virt));
    if pdpte & PTE_PRESENT == 0 {
        return None;
    }
    if pdpte & PTE_HUGE != 0 {
        return Some(WalkResult {
            phys: (pdpte & PTE_ADDR_MASK) + (virt & (PAGE_1G - 1)),
            flags: pdpte,
            level: 3,
        });
    }
    let pd = pdpte & PTE_ADDR_MASK;

    let pde = read(pd, pd_index(virt));
    if pde & PTE_PRESENT == 0 {
        return None;
    }
    if pde & PTE_HUGE != 0 {
        return Some(WalkResult {
            phys: (pde & PTE_ADDR_MASK) + (virt & (PAGE_2M - 1)),
            flags: pde,
            level: 2,
        });
    }
    let pt = pde & PTE_ADDR_MASK;

    let pte = read(pt, pt_index(virt));
    if pte & PTE_PRESENT == 0 {
        return None;
    }
    Some(WalkResult {
        phys: (pte & PTE_ADDR_MASK) + (virt & (PAGE_SIZE - 1)),
        flags: pte,
        level: 1,
    })
}

/// Update the flags of an existing 4 KiB leaf in place, preserving its
/// physical address.  Returns the old PTE on success.
pub fn protect_4k(root: u64, virt: u64, hhdm: u64, flags: u64) -> Option<u64> {
    assert!(virt & (PAGE_SIZE - 1) == 0, "unaligned protect address");
    assert!(flags & PTE_HUGE == 0, "huge bit in 4 KiB protect");

    unsafe {
        let read = |table: u64, index: usize| -> u64 {
            ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
        };
        let write = |table: u64, index: usize, value: u64| {
            ptr::write_volatile((hhdm + table + index as u64 * 8) as *mut u64, value);
        };

        let pml4e = read(root, pml4_index(virt));
        if pml4e & PTE_PRESENT == 0 {
            return None;
        }
        let pdpt = pml4e & PTE_ADDR_MASK;

        let pdpte = read(pdpt, pdpt_index(virt));
        if pdpte & PTE_PRESENT == 0 || pdpte & PTE_HUGE != 0 {
            return None;
        }
        let pd = pdpte & PTE_ADDR_MASK;

        let pde = read(pd, pd_index(virt));
        if pde & PTE_PRESENT == 0 || pde & PTE_HUGE != 0 {
            return None;
        }
        let pt = pde & PTE_ADDR_MASK;

        let index = pt_index(virt);
        let old = read(pt, index);
        if old & PTE_PRESENT == 0 {
            return None;
        }
        let new = (old & PTE_ADDR_MASK) | (flags & !PTE_ADDR_MASK) | PTE_PRESENT;
        write(pt, index, new);
        Some(old)
    }
}

/// Update the physical address and flags of an existing 4 KiB leaf.
///
/// # Safety
/// The page tables must be mapped by `hhdm`.
pub unsafe fn remap_4k(root: u64, virt: u64, hhdm: u64, phys: u64, flags: u64) -> bool {
    assert!(virt & (PAGE_SIZE - 1) == 0, "unaligned remap address");
    assert!(phys & (PAGE_SIZE - 1) == 0, "unaligned remap frame");
    assert!(flags & PTE_HUGE == 0, "huge bit in 4 KiB remap");

    let read = |table: u64, index: usize| -> u64 {
        ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
    };
    let write = |table: u64, index: usize, value: u64| {
        ptr::write_volatile((hhdm + table + index as u64 * 8) as *mut u64, value);
    };

    let pml4e = read(root, pml4_index(virt));
    if pml4e & PTE_PRESENT == 0 {
        return false;
    }
    let pdpt = pml4e & PTE_ADDR_MASK;

    let pdpte = read(pdpt, pdpt_index(virt));
    if pdpte & PTE_PRESENT == 0 || pdpte & PTE_HUGE != 0 {
        return false;
    }
    let pd = pdpte & PTE_ADDR_MASK;

    let pde = read(pd, pd_index(virt));
    if pde & PTE_PRESENT == 0 || pde & PTE_HUGE != 0 {
        return false;
    }
    let pt = pde & PTE_ADDR_MASK;

    let index = pt_index(virt);
    let old = read(pt, index);
    if old & PTE_PRESENT == 0 {
        return false;
    }
    write(
        pt,
        index,
        (phys & PTE_ADDR_MASK) | (flags & !PTE_ADDR_MASK) | PTE_PRESENT,
    );
    true
}

/// Clear an existing 4 KiB leaf and return its physical address.
///
/// # Safety
/// The page tables must be mapped by `hhdm`.
pub unsafe fn unmap_4k(root: u64, virt: u64, hhdm: u64) -> Option<u64> {
    assert!(virt & (PAGE_SIZE - 1) == 0, "unaligned unmap address");

    let read = |table: u64, index: usize| -> u64 {
        ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
    };
    let write = |table: u64, index: usize, value: u64| {
        ptr::write_volatile((hhdm + table + index as u64 * 8) as *mut u64, value);
    };

    let pml4e = read(root, pml4_index(virt));
    if pml4e & PTE_PRESENT == 0 {
        return None;
    }
    let pdpt = pml4e & PTE_ADDR_MASK;

    let pdpte = read(pdpt, pdpt_index(virt));
    if pdpte & PTE_PRESENT == 0 || pdpte & PTE_HUGE != 0 {
        return None;
    }
    let pd = pdpte & PTE_ADDR_MASK;

    let pde = read(pd, pd_index(virt));
    if pde & PTE_PRESENT == 0 || pde & PTE_HUGE != 0 {
        return None;
    }
    let pt = pde & PTE_ADDR_MASK;

    let index = pt_index(virt);
    let old = read(pt, index);
    if old & PTE_PRESENT == 0 {
        return None;
    }
    write(pt, index, 0);
    crate::cpu::invlpg(virt);
    Some(old & PTE_ADDR_MASK)
}

/// Clear an empty page table for `virt` and return its frame.
///
/// # Safety
/// The page tables must be mapped by `hhdm`; the caller must own `virt`.
pub unsafe fn prune_empty_pt(root: u64, virt: u64, hhdm: u64) -> Option<u64> {
    let read = |table: u64, index: usize| -> u64 {
        ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
    };
    let write = |table: u64, index: usize, value: u64| {
        ptr::write_volatile((hhdm + table + index as u64 * 8) as *mut u64, value);
    };

    let pml4e = read(root, pml4_index(virt));
    if pml4e & PTE_PRESENT == 0 {
        return None;
    }
    let pdpt = pml4e & PTE_ADDR_MASK;
    let pdpte = read(pdpt, pdpt_index(virt));
    if pdpte & PTE_PRESENT == 0 || pdpte & PTE_HUGE != 0 {
        return None;
    }
    let pd = pdpte & PTE_ADDR_MASK;
    let pde = read(pd, pd_index(virt));
    if pde & PTE_PRESENT == 0 || pde & PTE_HUGE != 0 {
        return None;
    }
    let pt = pde & PTE_ADDR_MASK;
    for index in 0..512 {
        if read(pt, index) & PTE_PRESENT != 0 {
            return None;
        }
    }
    write(pd, pd_index(virt), 0);
    crate::cpu::invlpg(virt);
    Some(pt)
}

/// Free all user-half leaves and page-table frames, then the PML4 root.
///
/// # Safety
/// The page tables must be mapped by `hhdm`, no CPU may be using this root,
/// and every user leaf must be a 4 KiB frame.
pub unsafe fn teardown_user(root: u64, hhdm: u64) {
    let read = |table: u64, index: usize| -> u64 {
        ptr::read_volatile((hhdm + table + index as u64 * 8) as *const u64)
    };

    for i4 in 0..256 {
        let pml4e = read(root, i4);
        if pml4e & PTE_PRESENT == 0 {
            continue;
        }
        let pdpt = pml4e & PTE_ADDR_MASK;

        for i3 in 0..512 {
            let pdpte = read(pdpt, i3);
            if pdpte & PTE_PRESENT == 0 {
                continue;
            }
            if pdpte & PTE_HUGE != 0 {
                panic!("1 GiB user page in address-space teardown");
            }
            let pd = pdpte & PTE_ADDR_MASK;

            for i2 in 0..512 {
                let pde = read(pd, i2);
                if pde & PTE_PRESENT == 0 {
                    continue;
                }
                if pde & PTE_HUGE != 0 {
                    panic!("2 MiB user page in address-space teardown");
                }
                let pt = pde & PTE_ADDR_MASK;

                for i1 in 0..512 {
                    let pte = read(pt, i1);
                    if pte & PTE_PRESENT == 0 {
                        continue;
                    }
                    let pa = pte & PTE_ADDR_MASK;
                    let _ = crate::frames::free_frame(pa);
                }
                crate::frames::free_frame(pt).expect("teardown: PT free");
            }
            crate::frames::free_frame(pd).expect("teardown: PD free");
        }
        crate::frames::free_frame(pdpt).expect("teardown: PDPT free");
    }

    crate::frames::free_frame(root).expect("teardown: PML4 free");
}
