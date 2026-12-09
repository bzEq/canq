//! Bring-up VMALLOC allocator: `ioremap` and guard-page kernel stacks.
//!
//! The first 1 MiB of VMALLOC is reserved for early fixed MMIO mappings
//! (LAPIC/IOAPIC bring-up), so the bump allocator starts above it.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::addr::{HHDM_BASE, VMALLOC_BASE, VMALLOC_END};
use crate::page_table::{
    zero_frame, FrameSource, PageTableBuilder, PAGE_SIZE, PTE_GLOBAL, PTE_NX, PTE_PCD, PTE_PRESENT,
    PTE_PWT, PTE_WRITE,
};

const VMALLOC_FIRST_FREE: u64 = VMALLOC_BASE + 0x10_0000;

static VMALLOC_NEXT: AtomicU64 = AtomicU64::new(VMALLOC_FIRST_FREE);

fn alloc_pages(pages: usize) -> u64 {
    assert!(pages > 0, "zero-page VMALLOC allocation");
    let size = (pages as u64) * PAGE_SIZE;
    let start = VMALLOC_NEXT.fetch_add(size, Ordering::SeqCst);
    let end = start
        .checked_add(size)
        .unwrap_or_else(|| panic!("VMALLOC address overflow"));
    if end > VMALLOC_END {
        panic!("VMALLOC exhausted");
    }
    start
}

/// Reserve `pages` contiguous, currently unmapped, page-aligned VMALLOC
/// virtual addresses.  The bump allocator never reuses them.
pub fn alloc_va(pages: usize) -> u64 {
    alloc_pages(pages)
}

/// Map device pages with UC attributes and return the VMALLOC address.
///
/// # Safety
/// `phys` must be page-aligned and the caller must know the device layout.
pub unsafe fn ioremap(source: &mut dyn FrameSource, phys: u64, len: u64) -> u64 {
    assert!(
        phys & (PAGE_SIZE - 1) == 0,
        "unaligned ioremap physical base"
    );
    assert!(len > 0, "empty ioremap");
    let pages = ((len + PAGE_SIZE - 1) / PAGE_SIZE) as usize;
    let virt = alloc_pages(pages);
    let root = crate::page_table::kernel_root();

    let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);
    for i in 0..pages {
        pt.map_4k(
            virt + i as u64 * PAGE_SIZE,
            phys + i as u64 * PAGE_SIZE,
            PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX | PTE_PCD | PTE_PWT,
        );
    }
    virt
}

/// Allocate `pages` stack pages plus one guard page at the bottom and return
/// the (page-aligned) stack top.  The guard page stays unmapped.
///
/// # Safety
/// The kernel root must be the active address space.
pub unsafe fn kernel_stack(source: &mut dyn FrameSource, pages: usize) -> u64 {
    const MAX_STACK_PAGES: usize = 64;
    assert!(
        pages > 0 && pages <= MAX_STACK_PAGES,
        "bad kernel stack size"
    );

    let guard = alloc_pages(pages + 1);
    let mut stack_frames = [0u64; MAX_STACK_PAGES];
    for frame in stack_frames.iter_mut().take(pages) {
        let phys = crate::frames::alloc_frame().expect("out of frames for kernel stack");
        zero_frame(HHDM_BASE, phys);
        *frame = phys;
    }

    let root = crate::page_table::kernel_root();
    let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);
    for i in 0..pages {
        pt.map_4k(
            guard + (i as u64 + 1) * PAGE_SIZE,
            stack_frames[i],
            PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX,
        );
    }

    guard + (pages as u64 + 1) * PAGE_SIZE
}

/// Unmap and free a stack returned by [`kernel_stack`].
///
/// The guard page was never mapped.  Page-table frames are retained for now;
/// the VMALLOC bump allocator does not reuse the address range.
///
/// # Safety
/// The stack must have been allocated by [`kernel_stack`] with the same
/// `pages`, no CPU may be using it, and the kernel root must be active.
pub unsafe fn kernel_stack_free(top: u64, pages: usize) {
    const MAX_STACK_PAGES: usize = 64;
    assert!(
        pages > 0 && pages <= MAX_STACK_PAGES,
        "bad kernel stack size"
    );
    assert!(top & (PAGE_SIZE - 1) == 0, "unaligned kernel stack top");

    let guard = top - (pages as u64 + 1) * PAGE_SIZE;
    for i in 0..pages {
        let virt = guard + (i as u64 + 1) * PAGE_SIZE;
        let phys = crate::page_table::unmap_4k(crate::page_table::kernel_root(), virt, HHDM_BASE)
            .unwrap_or_else(|| panic!("kernel stack page is not mapped"));
        crate::frames::free_frame(phys).expect("free kernel stack frame");
        if let Some(frame) =
            crate::page_table::prune_empty_pt(crate::page_table::kernel_root(), virt, HHDM_BASE)
        {
            crate::frames::free_frame(frame).expect("free empty stack page table");
        }
    }
}
