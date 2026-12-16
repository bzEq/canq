//! VMALLOC allocator: `ioremap`, guard-page kernel stacks and large kernel
//! heap chunks.
//!
//! The first 1 MiB is reserved for early fixed MMIO mappings, so recoverable
//! allocations start above it.  Freed ranges are quarantined until a
//! scheduler/idle reclaim pass has invalidated their TLB entries; physical
//! frames are released when the range is unmapped.

use core::sync::atomic::{AtomicBool, Ordering};

use canq_common::va::{VaRange, VaSpace};

use crate::addr::{HHDM_BASE, VMALLOC_BASE, VMALLOC_END};
use crate::page_table::{
    zero_frame, FrameSource, PageTableBuilder, PAGE_SIZE, PTE_GLOBAL, PTE_NX, PTE_PCD, PTE_PRESENT,
    PTE_PWT, PTE_WRITE,
};
use crate::sync::IrqSpinLock;

const VMALLOC_FIRST_FREE: u64 = VMALLOC_BASE + 0x10_0000;
const VMALLOC_RANGES: usize = 512;
const PENDING_RANGES: usize = 512;
const RECLAIM_BATCH: usize = 16;

const VMALLOC_START_USIZE: usize = VMALLOC_BASE as usize;
const VMALLOC_END_USIZE: usize = VMALLOC_END as usize;
type Space = VaSpace<VMALLOC_START_USIZE, VMALLOC_END_USIZE, VMALLOC_RANGES>;

struct State {
    space: Space,
    pending: [VaRange; PENDING_RANGES],
    pending_len: usize,
}

impl State {
    const fn new() -> Self {
        Self {
            space: Space::new_at(VMALLOC_FIRST_FREE as usize),
            pending: [VaRange::EMPTY; PENDING_RANGES],
            pending_len: 0,
        }
    }

    fn defer(&mut self, range: VaRange) {
        if self.pending_len < self.pending.len() {
            self.pending[self.pending_len] = range;
            self.pending_len += 1;
        }
    }

    fn take(&mut self, out: &mut [VaRange]) -> usize {
        let n = core::cmp::min(self.pending_len, out.len());
        let mut i = 0;
        while i < n {
            out[i] = self.pending[i];
            i += 1;
        }
        let mut j = n;
        while j < self.pending_len {
            self.pending[j - n] = self.pending[j];
            j += 1;
        }
        self.pending_len -= n;
        n
    }
}

static STATE: IrqSpinLock<State> = IrqSpinLock::new(State::new());
static RECLAIM_ENABLED: AtomicBool = AtomicBool::new(false);

fn alloc_pages(pages: usize) -> u64 {
    assert!(pages > 0, "zero-page VMALLOC allocation");
    let mut state = STATE.lock();
    state
        .space
        .alloc(pages, PAGE_SIZE as usize)
        .unwrap_or_else(|| panic!("VMALLOC exhausted"))
        as u64
}

/// Reserve `pages` contiguous, currently unmapped, page-aligned VMALLOC
/// virtual addresses.
pub fn alloc_va(pages: usize) -> u64 {
    alloc_pages(pages)
}

fn kernel_flags() -> u64 {
    PTE_PRESENT | PTE_WRITE | PTE_GLOBAL | PTE_NX
}

/// Map `size` bytes of fresh frames into VMALLOC and return a pointer whose
/// address is aligned to `align`.  One extra writable header page lies
/// directly below the returned pointer for the slab chunk metadata.
///
/// # Safety
/// The caller must not free the result while any CPU can still access it.
pub unsafe fn alloc_large(
    source: &mut dyn FrameSource,
    size: usize,
    align: usize,
) -> Option<*mut u8> {
    if size == 0 {
        return None;
    }
    let pages = (size + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
    let align = align.max(PAGE_SIZE as usize);
    let mut state = STATE.lock();
    let header = state.space.alloc_prefix(pages, align)? as u64;
    let data = header + PAGE_SIZE;
    let root = crate::page_table::kernel_root();
    let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);
    let total = pages + 1;
    let mut mapped = 0;
    while mapped < total {
        let va = header + mapped as u64 * PAGE_SIZE;
        let phys = match crate::frames::alloc_frame() {
            Some(phys) => phys,
            None => {
                rollback(header, root, mapped as u64);
                state.space.free(header as usize, total);
                return None;
            }
        };
        pt.map_4k(va, phys, kernel_flags());
        core::arch::asm!("invlpg [{}]", in(reg) va, options(nostack));
        mapped += 1;
    }
    Some(data as *mut u8)
}

unsafe fn rollback(header: u64, root: u64, pages: u64) {
    let mut i = 0;
    while i < pages {
        let va = header + i * PAGE_SIZE;
        if let Some(phys) = crate::page_table::unmap_4k(root, va, HHDM_BASE) {
            crate::frames::free_frame(phys).expect("free rollback frame");
        }
        core::arch::asm!("invlpg [{}]", in(reg) va, options(nostack));
        i += 1;
    }
}

fn prune_range(header: u64, pages: usize) {
    let mut region = header & !(0x20_0000 - 1);
    let end = header + pages as u64 * PAGE_SIZE;
    while region < end {
        if let Some(frame) = unsafe {
            crate::page_table::prune_empty_pt(
                crate::page_table::kernel_root(),
                region,
                HHDM_BASE,
            )
        } {
            crate::frames::free_frame(frame).expect("free empty VMALLOC page table");
        }
        region += 0x20_0000;
    }
}

fn defer_range(start: u64, pages: usize) {
    let mut state = STATE.lock();
    state.defer(VaRange {
        start: start as usize,
        pages,
    });
}

/// Unmap and free a range returned by [`alloc_large`].
///
/// # Safety
/// The range must have been allocated with the same `size`, and no CPU may
/// access it afterwards.
pub unsafe fn free_large(data: *mut u8, size: usize) {
    if size == 0 {
        return;
    }
    let pages = (size + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
    let header = data as u64 - PAGE_SIZE;
    let total = pages + 1;
    rollback(header, crate::page_table::kernel_root(), total as u64);
    prune_range(header, total);
    defer_range(header, total);
}

/// Flush quarantined VMALLOC ranges and return their virtual addresses to the
/// free list.  Called from idle/scheduler context.
pub fn reclaim_delayed() {
    if !RECLAIM_ENABLED.load(Ordering::Acquire) {
        return;
    }
    loop {
        let mut batch = [VaRange::EMPTY; RECLAIM_BATCH];
        let n = {
            let mut state = STATE.lock();
            state.take(&mut batch)
        };
        if n == 0 {
            break;
        }
        let mut i = 0;
        while i < n {
            crate::tlb::invalidate_range(batch[i].start as u64, batch[i].pages);
            i += 1;
        }
        let mut state = STATE.lock();
        i = 0;
        while i < n {
            state.space.free(batch[i].start, batch[i].pages);
            i += 1;
        }
    }
}

/// Allow deferred flushing after boot self-tests have finished.
pub fn enable_reclaim() {
    RECLAIM_ENABLED.store(true, Ordering::Release);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmallocStats {
    pub total_bytes: usize,
    pub free_bytes: usize,
    pub used_bytes: usize,
    pub pending_ranges: usize,
    pub lost_pages: usize,
}

pub fn stats() -> VmallocStats {
    let state = STATE.lock();
    let free_pages = state.space.free_pages();
    let total_pages = ((VMALLOC_END - VMALLOC_BASE) / PAGE_SIZE) as usize;
    VmallocStats {
        total_bytes: (VMALLOC_END - VMALLOC_BASE) as usize,
        free_bytes: free_pages * PAGE_SIZE as usize,
        used_bytes: (total_pages - free_pages) * PAGE_SIZE as usize,
        pending_ranges: state.pending_len,
        lost_pages: state.space.lost_pages(),
    }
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
    defer_range(guard, pages + 1);
}
