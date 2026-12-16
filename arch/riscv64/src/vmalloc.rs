//! VMALLOC space for large kernel heap chunks and virtual segments.
//!
//! Sv39 keeps a 1 GiB window in the high canonical half.  The window is one
//! top-level (VPN2) table, created before any user address space so every
//! process shares later mappings.  Freed virtual ranges are quarantined
//! until a scheduler-context reclaim pass has flushed their TLB entries;
//! only then are they returned to the free list.  Physical frames are
//! released immediately.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use canq_common::va::{VaRange, VaSpace, VA_PAGE};

use crate::paging;
use crate::paging_core::{PteFlags, PAGE_SIZE};
use crate::sync::IrqSpinLock;

pub const VMALLOC_BASE: usize = 0xffff_ffc0_0000_0000;
pub const VMALLOC_SIZE: usize = 1024 * 1024 * 1024;
pub const VMALLOC_END: usize = VMALLOC_BASE + VMALLOC_SIZE;

const VMALLOC_RANGES: usize = 512;
const PENDING_RANGES: usize = 512;
const RECLAIM_BATCH: usize = 16;

const FIRST_FREE: usize = VMALLOC_BASE + PAGE_SIZE;
const _: () = assert!(VMALLOC_SIZE <= 1 << 30);
const _: () = assert!(((VMALLOC_BASE >> 30) & 0x1ff) != crate::mm::USER_ROOT_INDEX);
const _: () = assert!(VA_PAGE == PAGE_SIZE);

type Space = VaSpace<VMALLOC_BASE, VMALLOC_END, VMALLOC_RANGES>;

struct State {
    space: Space,
    pending: [VaRange; PENDING_RANGES],
    pending_len: usize,
    dropped_pages: usize,
}

impl State {
    const fn new() -> Self {
        Self {
            space: Space::new_at(FIRST_FREE),
            pending: [VaRange::EMPTY; PENDING_RANGES],
            pending_len: 0,
            dropped_pages: 0,
        }
    }

    fn defer(&mut self, range: VaRange) {
        if self.pending_len < self.pending.len() {
            self.pending[self.pending_len] = range;
            self.pending_len += 1;
        } else {
            self.dropped_pages += range.pages;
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
static PENDING_FLUSHES: AtomicUsize = AtomicUsize::new(0);
static RECLAIM_ENABLED: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Create the shared VMALLOC top-level table before user address spaces are
/// cloned.  The mapped guard page is never reused and keeps the table alive.
pub fn init_root() {
    let frame = crate::frames::alloc_frame().expect("VMALLOC guard frame");
    paging::map_page(VMALLOC_BASE, frame.address(), PteFlags::kernel_rw())
        .expect("map VMALLOC guard");
    paging::flush_page(VMALLOC_BASE);
}

/// Map `size` bytes of fresh frames into VMALLOC and return a pointer whose
/// address is aligned to `align`.  One extra writable header page lies
/// directly below the returned pointer for the slab chunk metadata.
pub fn alloc(size: usize, align: usize) -> Option<*mut u8> {
    if size == 0 {
        return None;
    }
    let align = align.max(PAGE_SIZE);
    assert!(align.is_power_of_two(), "VMALLOC alignment");
    let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;

    let mut state = STATE.lock();
    let header = state.space.alloc_prefix(pages, align)?;
    let total = pages + 1;
    let mut mapped = 0;
    while mapped < total {
        let va = header + mapped * PAGE_SIZE;
        let Some(frame) = crate::frames::alloc_frame() else {
            unsafe { rollback(header, mapped) };
            state.space.free(header, total);
            return None;
        };
        if paging::map_page(va, frame.address(), PteFlags::kernel_rw()).is_err() {
            let _ = crate::frames::free_frame(frame);
            unsafe { rollback(header, mapped) };
            state.space.free(header, total);
            return None;
        }
        paging::flush_page(va);
        mapped += 1;
    }
    Some((header + PAGE_SIZE) as *mut u8)
}

/// Unmap and free a range returned by [`alloc`].
///
/// # Safety
/// The range must have been allocated with the same `size`, and no CPU may
/// access it afterwards.  The caller must run in the kernel address space.
pub unsafe fn free(data: *mut u8, size: usize) {
    if size == 0 {
        return;
    }
    let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
    let header = data as usize - PAGE_SIZE;
    let total = pages + 1;

    let mut state = STATE.lock();
    let mut i = 0;
    while i < total {
        let va = header + i * PAGE_SIZE;
        let pa = paging::unmap_page_local(va).expect("VMALLOC free of unmapped page");
        crate::frames::free_frame(crate::frame_alloc::PhysFrame::from_address(pa))
            .expect("VMALLOC free frame");
        i += 1;
    }

    let mut region = header & !(2 * 1024 * 1024 - 1);
    let end = header + total * PAGE_SIZE;
    while region < end {
        paging::prune_empty_page_table(region);
        region += 2 * 1024 * 1024;
    }

    state.defer(VaRange {
        start: header,
        pages: total,
    });
}

unsafe fn rollback(header: usize, mapped: usize) {
    let mut i = 0;
    while i < mapped {
        let va = header + i * PAGE_SIZE;
        if let Ok(pa) = paging::unmap_page_local(va) {
            let _ = crate::frames::free_frame(crate::frame_alloc::PhysFrame::from_address(pa));
        }
        i += 1;
    }
}

/// Flush quarantined ranges and return them to the free list.  Called from
/// scheduler/idle context with IRQs enabled; it must not run while the slab
/// lock is held.
pub fn reclaim_delayed() {
    if !RECLAIM_ENABLED.load(Ordering::Acquire) || !crate::cpu::irqs_enabled() {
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
        IN_FLIGHT.fetch_add(n, Ordering::AcqRel);
        let mut i = 0;
        while i < n {
            paging::flush_kernel_range(batch[i].start, batch[i].pages);
            i += 1;
        }
        let mut state = STATE.lock();
        i = 0;
        while i < n {
            state.space.free(batch[i].start, batch[i].pages);
            i += 1;
        }
        drop(state);
        PENDING_FLUSHES.fetch_add(n, Ordering::Relaxed);
        IN_FLIGHT.fetch_sub(n, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmallocStats {
    pub total_bytes: usize,
    pub free_bytes: usize,
    pub used_bytes: usize,
    pub pending_ranges: usize,
    pub in_flight: usize,
    pub lost_pages: usize,
    pub flushes: usize,
    pub free_ranges: usize,
}

/// Allow deferred flushing after boot self-tests have finished.
pub fn enable_reclaim() {
    RECLAIM_ENABLED.store(true, Ordering::Release);
}

pub fn stats() -> VmallocStats {
    let state = STATE.lock();
    let free_pages = state.space.free_pages();
    let total_pages = VMALLOC_SIZE / PAGE_SIZE;
    VmallocStats {
        total_bytes: VMALLOC_SIZE,
        free_bytes: free_pages * PAGE_SIZE,
        used_bytes: (total_pages - free_pages) * PAGE_SIZE,
        pending_ranges: state.pending_len,
        in_flight: IN_FLIGHT.load(Ordering::Acquire),
        lost_pages: state.space.lost_pages() + state.dropped_pages,
        flushes: PENDING_FLUSHES.load(Ordering::Relaxed),
        free_ranges: state.space.free_ranges(),
    }
}

/// Exercise VA reuse and the deferred-flush path from task context.
pub fn lifecycle_self_test() -> bool {
    let size = canq_common::segment::DATA_PAGES * canq_common::segment::PAGE_SIZE + 1;
    let before = stats();
    let mut cycle = 0;
    while cycle < 8 {
        let p = crate::slab_kernel::alloc(size, 64);
        assert!(!p.is_null(), "vmalloc lifecycle allocation failed");
        unsafe {
            p.write(cycle as u8);
            p.add(size - 1).write(!(cycle as u8));
        }
        crate::slab_kernel::free(p, size, 64);
        crate::slab_kernel::trim();
        reclaim_delayed();
        cycle += 1;
    }
    let mut spins = 0;
    loop {
        let s = stats();
        if s.pending_ranges == 0 && s.in_flight == 0 {
            break;
        }
        assert!(spins < 1_000_000, "VMALLOC reclaim did not drain");
        spins += 1;
        crate::sched::yield_now();
    }
    let after = stats();
    let ok = after.pending_ranges == 0 && after.in_flight == 0
        && after.free_bytes >= before.free_bytes
        && after.used_bytes <= before.used_bytes + size;
    crate::println!(
        "[vmalloc] lifecycle self-test: {} (used={}->{} free={}->{} pending={} lost={} flushes={})",
        if ok { "ok" } else { "FAIL" },
        before.used_bytes,
        after.used_bytes,
        before.free_bytes,
        after.free_bytes,
        after.pending_ranges,
        after.lost_pages,
        after.flushes
    );
    ok
}

/// Boot-time sanity check that the window is canonical and disjoint from the
/// identity-mapped RAM used by this port.
pub fn self_test() {
    assert!(crate::paging_core::is_canonical(VMALLOC_BASE));
    assert!(crate::paging_core::is_canonical(VMALLOC_END - 1));
    assert!(VMALLOC_BASE > crate::frames::MEMORY_END);
    assert_eq!(VMALLOC_BASE % PAGE_SIZE, 0);
    assert_eq!(
        (VMALLOC_BASE >> 30) & 0x1ff,
        ((VMALLOC_END - 1) >> 30) & 0x1ff,
        "VMALLOC must stay inside one shared Sv39 top-level entry"
    );
    let stats = stats();
    assert_eq!(stats.total_bytes, VMALLOC_SIZE);
    assert!(stats.free_bytes <= stats.total_bytes);
}
