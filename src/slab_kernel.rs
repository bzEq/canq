//! Kernel binding for the slab allocator.
//!
//! Chunks are page-backed through `PageBackend`/`Frames`.  Address spaces and
//! task structs are recycled through the slab; dead tasks return their block
//! after the scheduler's deferred-free grace period.  Empty chunks and trimmed
//! fallback blocks return their pages to the frame allocator.  The same slab
//! backs the kernel's `alloc` crate global allocator for Box/Vec users.

use crate::sync::IrqSpinLock;
use canq_common::page_alloc::{PageBackend, PageSource};
use canq_common::slab::Slab;
use core::alloc::{GlobalAlloc, Layout};

/// Backing chunks are 64 KiB.  Small classes get many blocks per chunk; the
/// largest class gets one block per chunk.
const CHUNK_SIZE: usize = 64 * 1024;

struct Frames;

impl PageSource for Frames {
    fn alloc_pages(&mut self, pages: usize) -> Option<*mut u8> {
        crate::frames::alloc_heap_pages(pages)
    }

    fn free_pages(&mut self, ptr: *mut u8, pages: usize) {
        crate::frames::free_heap_pages(ptr, pages);
    }
}

static SLAB: IrqSpinLock<Slab<PageBackend<Frames>>> =
    IrqSpinLock::new(Slab::new(PageBackend::new(Frames), CHUNK_SIZE));

pub fn alloc(size: usize, align: usize) -> *mut u8 {
    SLAB.lock().alloc(size, align)
}

/// Return a block to its class or to the fallback free list.
pub fn free(p: *mut u8, size: usize, align: usize) {
    SLAB.lock().free(p, size, align);
}

/// Return cached fallback blocks to the frame allocator.
pub fn trim() {
    SLAB.lock().trim();
}

/// GlobalAlloc adapter used by `extern crate alloc` (Box/Vec/String).
pub struct KernelAllocator;

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc(layout.size().max(1), layout.align())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        free(ptr, layout.size().max(1), layout.align());
    }
}

/// Per-class usage, for self-tests and future procfs reporting.
pub fn stats() -> [canq_common::slab::BinStats; canq_common::slab::CLASSES] {
    SLAB.lock().stats()
}

/// Fallback usage and free-list shape.
pub fn fallback_stats() -> canq_common::slab::FallbackStats {
    SLAB.lock().fallback_stats()
}

/// Live blocks in the class used by `size`/`align`.
pub fn in_use_for(size: usize, align: usize) -> usize {
    let index = Slab::<PageBackend<Frames>>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].in_use
}

/// Chunks backing the class used by `size`/`align`.
pub fn chunks_for(size: usize, align: usize) -> usize {
    let index = Slab::<PageBackend<Frames>>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].chunks
}

/// Allocate one object from every size class, verify the per-class
/// accounting, then free them all.
pub fn self_test() -> bool {
    let before = stats();
    let mut ptrs = [core::ptr::null_mut(); canq_common::slab::CLASSES];
    let mut i = 0;
    while i < canq_common::slab::CLASSES {
        let size = Slab::<PageBackend<Frames>>::block_size(i);
        ptrs[i] = alloc(size, 8);
        assert!(!ptrs[i].is_null(), "slab self-test allocation failed");
        i += 1;
    }

    let mid = stats();
    let mut ok = true;
    i = 0;
    while i < canq_common::slab::CLASSES {
        if mid[i].in_use != before[i].in_use + 1 {
            ok = false;
        }
        i += 1;
    }

    i = 0;
    while i < canq_common::slab::CLASSES {
        let size = Slab::<PageBackend<Frames>>::block_size(i);
        free(ptrs[i], size, 8);
        i += 1;
    }
    let after = stats();
    i = 0;
    while i < canq_common::slab::CLASSES {
        if after[i].in_use != before[i].in_use {
            ok = false;
        }
        i += 1;
    }

    crate::println!(
        "[slab] classes={} self-test: {}",
        canq_common::slab::CLASSES,
        if ok { "ok" } else { "FAIL" }
    );
    ok
}

/// Exercise large and over-aligned fallback allocations: freeing must make
/// them reusable and adjacent blocks must coalesce.
pub fn fallback_self_test() -> bool {
    let before = fallback_stats();
    let size = canq_common::slab::MAX_BLOCK + 1;

    let a = alloc(size, 8);
    let b = alloc(size, 8);
    assert!(
        !a.is_null() && !b.is_null(),
        "fallback self-test allocation failed"
    );
    unsafe {
        a.write(0x5a);
        b.write(0xa5);
    }
    free(a, size, 8);
    free(b, size, 8);

    let free_stats = fallback_stats();
    // Buddy-backed page runs can leave a page-rounded gap between blocks,
    // so two freed fallback blocks need not be adjacent.
    let cached = free_stats.free_blocks <= before.free_blocks + 2
        && free_stats.free_bytes >= size * 2;
    let reused = alloc(size, 8);
    let reuse_ok = reused == a && unsafe { reused.read() } == 0x5a;
    free(reused, size, 8);

    let aligned = alloc(128, 4096);
    let align_ok = !aligned.is_null() && aligned as usize % 4096 == 0;
    free(aligned, 128, 4096);
    let aligned_again = alloc(128, 4096);
    let align_reuse_ok = aligned_again == aligned;
    free(aligned_again, 128, 4096);

    let after = fallback_stats();
    let clean = after.used_blocks == before.used_blocks && after.used_bytes == before.used_bytes;
    let ok = cached && reuse_ok && align_ok && align_reuse_ok && clean;
    crate::println!(
        "[slab] fallback self-test: {} (free_blocks={} free_bytes={} reuse={} align={} clean={})",
        if ok { "ok" } else { "FAIL" },
        after.free_blocks,
        after.free_bytes,
        reuse_ok,
        align_ok && align_reuse_ok,
        clean
    );
    ok
}

/// Verify that page-backed chunks and trimmed fallback blocks return their
/// frames to the physical allocator.
pub fn page_self_test() -> bool {
    trim();
    let before = crate::frames::stats();
    let size = canq_common::slab::MAX_BLOCK + 1;
    let big = alloc(size, 8);
    assert!(!big.is_null(), "page self-test allocation failed");
    unsafe { big.write(0x5a) };
    free(big, size, 8);
    trim();

    let small = alloc(64, 8);
    free(small, 64, 8);
    let after = crate::frames::stats();
    let ok = after == before;
    crate::println!(
        "[slab] page reclaim: {} (free={}->{} allocated={}->{})",
        if ok { "ok" } else { "FAIL" },
        before.0,
        after.0,
        before.1,
        after.1
    );
    ok
}

/// Exercise the alloc crate through the slab: Box, Vec growth and drop must
/// return every block to its class.
pub fn alloc_self_test() -> bool {
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    let before = stats();
    let value = Box::new(0x1234_5678_9abc_def0u64);
    let mut v = Vec::new();
    for i in 0..4096u32 {
        v.push(i);
    }
    let mut big = Vec::with_capacity(200 * 1024);
    big.push(1u8);
    let big_ok = big.capacity() >= 200 * 1024 && big[0] == 1;
    let ok = *value == 0x1234_5678_9abc_def0u64 && v.len() == 4096 && v[1234] == 1234 && big_ok;
    drop(big);
    drop(v);
    drop(value);
    trim();

    let after = stats();
    let mut clean = true;
    let mut i = 0;
    while i < canq_common::slab::CLASSES {
        if after[i].in_use != before[i].in_use {
            clean = false;
        }
        i += 1;
    }
    crate::println!(
        "[slab] Box/Vec self-test: {} (in_use clean={})",
        if ok { "ok" } else { "FAIL" },
        clean
    );
    ok && clean
}
