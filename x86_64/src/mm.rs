//! Minimal x86_64 address-space core: VMAs, fork-copy and COW faults.
//!
//! This is the first port of the platform-neutral address-space logic onto
//! the x86 page tables.  It intentionally handles 4 KiB user mappings only;
//! VFS, signals, ASIDs and TLB shootdowns arrive with the core kernel port.

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{HHDM_BASE, USER_TOP};
use crate::frames;
use crate::page_table::{
    copy_kernel_half, protect_4k, remap_4k, teardown_user, walk, zero_frame, FrameSource,
    PageTableBuilder, PAGE_SIZE, PTE_ADDR_MASK, PTE_COW, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITE,
};

pub const MAX_VMAS: usize = 8;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;

#[derive(Clone, Copy)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
}

impl Vma {
    const EMPTY: Self = Self {
        start: 0,
        end: 0,
        prot: 0,
    };
}

pub struct AddressSpace {
    pub root: u64,
    pub vmas: [Vma; MAX_VMAS],
    pub vma_count: usize,
}

impl AddressSpace {
    pub const EMPTY: Self = Self {
        root: 0,
        vmas: [Vma::EMPTY; MAX_VMAS],
        vma_count: 0,
    };

    pub fn add_vma(&mut self, start: u64, end: u64, prot: u32) {
        assert!(start < end, "empty VMA");
        assert!(end <= USER_TOP + 1, "VMA outside the user half");
        assert!(self.vma_count < MAX_VMAS, "too many VMAs");
        self.vmas[self.vma_count] = Vma { start, end, prot };
        self.vma_count += 1;
    }

    pub fn find(&self, va: u64) -> Option<&Vma> {
        self.vmas[..self.vma_count]
            .iter()
            .find(|vma| va >= vma.start && va < vma.end)
    }

    /// Map a user page into this address space.  The caller owns the VMA.
    pub unsafe fn map_page(&mut self, source: &mut dyn FrameSource, va: u64, pa: u64, flags: u64) {
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, self.root, false);
        pt.map_4k(va, pa, flags);
    }

    /// Copy the user half into `child`, write-protecting writable pages and
    /// setting the software COW bit in both address spaces.
    ///
    /// The parent root must not be active on a CPU while its PTEs are
    /// updated; the current callers build the address space before entry.
    pub unsafe fn fork_copy(
        &mut self,
        source: &mut dyn FrameSource,
        child: &mut AddressSpace,
    ) -> bool {
        assert!(child.root == 0, "fork_copy into a live address space");

        let child_root = source.alloc_frame();
        zero_frame(HHDM_BASE, child_root);
        copy_kernel_half(child_root, self.root, HHDM_BASE);

        *child = AddressSpace {
            root: child_root,
            vmas: self.vmas,
            vma_count: self.vma_count,
        };

        let mut child_pt = PageTableBuilder::from_root(HHDM_BASE, source, child_root, false);

        for vma in &self.vmas[..self.vma_count] {
            let mut va = vma.start;
            while va < vma.end {
                if let Some(mapping) = walk(self.root, va, HHDM_BASE) {
                    if mapping.level != 1 {
                        panic!("fork_copy: huge user page");
                    }
                    let pa = mapping.phys & PTE_ADDR_MASK;
                    let flags = mapping.flags;
                    let child_flags;

                    if flags & PTE_WRITE != 0 {
                        let cow_flags = (flags & !PTE_WRITE) | PTE_COW;
                        if protect_4k(self.root, va, HHDM_BASE, cow_flags).is_none() {
                            return false;
                        }
                        child_flags = cow_flags;
                    } else {
                        child_flags = flags;
                    }

                    frames::share_frame(pa).expect("fork_copy: share frame");
                    child_pt.map_4k(va, pa, child_flags);
                }
                va += PAGE_SIZE;
            }
        }

        true
    }

    /// Resolve a write fault on a COW page by copying it and making the
    /// current address space's leaf writable again.
    pub unsafe fn cow_fault(&mut self, va: u64) -> bool {
        let mapping = match walk(self.root, va, HHDM_BASE) {
            Some(mapping) => mapping,
            None => return false,
        };
        if mapping.level != 1 || mapping.flags & PTE_COW == 0 {
            return false;
        }

        let old_pa = mapping.phys & PTE_ADDR_MASK;
        let new_pa = match frames::alloc_frame() {
            Some(pa) => pa,
            None => return false,
        };

        ptr::copy_nonoverlapping(
            (HHDM_BASE + old_pa) as *const u8,
            (HHDM_BASE + new_pa) as *mut u8,
            PAGE_SIZE as usize,
        );

        let new_flags = (mapping.flags | PTE_WRITE) & !PTE_COW;
        if !remap_4k(self.root, va, HHDM_BASE, new_pa, new_flags) {
            let _ = frames::free_frame(new_pa);
            return false;
        }

        let _ = frames::free_frame(old_pa);
        crate::cpu::invlpg(va);
        COW_FAULTS.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Free all user leaves, page-table frames and the root.
    pub unsafe fn destroy(&mut self) {
        if self.root != 0 {
            teardown_user(self.root, HHDM_BASE);
            self.root = 0;
        }
        self.vma_count = 0;
    }
}

static COW_FAULTS: AtomicU64 = AtomicU64::new(0);

/// Store the current address space in this CPU's per-CPU block.
pub fn set_current(address_space: *mut AddressSpace) {
    let pc = unsafe { crate::percpu::current() };
    if !pc.is_null() {
        unsafe {
            (*pc).current_as = address_space as u64;
        }
    }
}

pub fn current() -> *mut AddressSpace {
    let pc = unsafe { crate::percpu::current() };
    if pc.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { (*pc).current_as as *mut AddressSpace }
}

pub fn cow_faults() -> u64 {
    COW_FAULTS.load(Ordering::Relaxed)
}

/// Page-fault entry for the IDT.  Returns true if the fault was resolved.
pub fn page_fault(va: u64, error: u64, _rip: u64) -> bool {
    // Present + write + user: a write to a read-only present user page.
    if error & 0x7 != 0x7 {
        return false;
    }
    let address_space = current();
    if address_space.is_null() {
        return false;
    }
    let address_space = unsafe { &mut *address_space };
    let vma = match address_space.find(va) {
        Some(vma) => vma,
        None => return false,
    };
    if vma.prot & PROT_WRITE == 0 {
        return false;
    }
    unsafe { address_space.cow_fault(va) }
}

/// Kernel COW isolation test: fork a single data page, fault in the parent,
/// and verify that the child still sees the original frame.
pub unsafe fn self_test() {
    let before = frames::stats();
    let mut source = frames::PageSource;
    let test_va = 0x0000_0000_0100_0000u64; // 16 MiB, inside the user half

    let mut parent = AddressSpace::EMPTY;
    let mut child = AddressSpace::EMPTY;

    parent.root = source.alloc_frame();
    zero_frame(HHDM_BASE, parent.root);
    copy_kernel_half(parent.root, crate::page_table::kernel_root(), HHDM_BASE);
    parent.add_vma(test_va, test_va + PAGE_SIZE, PROT_READ | PROT_WRITE);

    let data = frames::alloc_frame().expect("mm self-test: data frame");
    zero_frame(HHDM_BASE, data);
    ptr::write_bytes((HHDM_BASE + data) as *mut u8, 0x5a, PAGE_SIZE as usize);
    parent.map_page(
        &mut source,
        test_va,
        data,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );

    assert!(
        parent.fork_copy(&mut source, &mut child),
        "mm self-test: fork_copy failed"
    );

    let p = walk(parent.root, test_va, HHDM_BASE).expect("parent PTE");
    let c = walk(child.root, test_va, HHDM_BASE).expect("child PTE");
    assert_eq!(p.phys & PTE_ADDR_MASK, data);
    assert_eq!(c.phys & PTE_ADDR_MASK, data);
    assert!(p.flags & PTE_COW != 0 && p.flags & PTE_WRITE == 0);
    assert!(c.flags & PTE_COW != 0 && c.flags & PTE_WRITE == 0);
    assert_eq!(frames::refs(data), 2);

    assert!(parent.cow_fault(test_va), "mm self-test: cow_fault failed");

    let p2 = walk(parent.root, test_va, HHDM_BASE).expect("parent PTE after COW");
    let c2 = walk(child.root, test_va, HHDM_BASE).expect("child PTE after COW");
    let new_pa = p2.phys & PTE_ADDR_MASK;
    assert_ne!(new_pa, data);
    assert!(p2.flags & PTE_WRITE != 0 && p2.flags & PTE_COW == 0);
    assert_eq!(c2.phys & PTE_ADDR_MASK, data);
    assert!(c2.flags & PTE_COW != 0);
    assert_eq!(frames::refs(data), 1);
    assert_eq!(frames::refs(new_pa), 1);

    assert_eq!(ptr::read_volatile((HHDM_BASE + new_pa) as *const u8), 0x5a);
    ptr::write_volatile((HHDM_BASE + new_pa) as *mut u8, 0x77);
    assert_eq!(ptr::read_volatile((HHDM_BASE + data) as *const u8), 0x5a);

    parent.destroy();
    child.destroy();
    assert_eq!(frames::stats(), before, "mm self-test leaked frames");

    crate::println!("canq-x86: mm COW self-test ok: old={data:#x} new={new_pa:#x} refs=1/1");
}
