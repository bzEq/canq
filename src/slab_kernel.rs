//! Kernel binding for the slab allocator.
//!
//! Chunks are 64 KiB data pages inside 2 MiB segments.  Segment metadata
//! holds the chunk headers; empty chunks and empty segments return their
//! frames to the buddy allocator.  Address spaces and task structs are
//! recycled through the slab; dead tasks return their block after the
//! scheduler's deferred-free grace period.  The same slab backs the kernel's
//! `alloc` crate global allocator for Box/Vec users.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::IrqSpinLock;
use canq_common::segment::{SegmentAllocator, SegmentSource};
use canq_common::slab::{Backend, Slab};
use core::alloc::{GlobalAlloc, Layout};

/// Each class chunk is one 64 KiB data page from a 2 MiB segment.
const CHUNK_SIZE: usize = 64 * 1024;

struct Segments;

impl SegmentSource for Segments {
    fn alloc_segment(&mut self) -> Option<*mut u8> {
        crate::frames::alloc_segment()
    }

    fn free_segment(&mut self, base: *mut u8) {
        crate::frames::free_segment(base);
    }

    fn alloc_virtual_segment(&mut self) -> Option<*mut u8> {
        crate::vmalloc::alloc(
            canq_common::segment::SEGMENT_SIZE,
            canq_common::segment::SEGMENT_SIZE,
        )
    }

    fn free_virtual_segment(&mut self, base: *mut u8) {
        unsafe {
            crate::vmalloc::free(base, canq_common::segment::SEGMENT_SIZE);
        }
    }

    fn alloc_large(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        crate::vmalloc::alloc(size, align)
    }

    fn free_large(&mut self, data: *mut u8, size: usize) {
        unsafe { crate::vmalloc::free(data, size) }
    }
}

static SLAB: IrqSpinLock<Slab<SegmentAllocator<Segments>>> =
    IrqSpinLock::new(Slab::new(SegmentAllocator::new(Segments), CHUNK_SIZE));
static FAIL_NEXT_ALLOC: AtomicBool = AtomicBool::new(false);

/// Test hook: make the next fallible/global allocation return null.
pub fn inject_alloc_failure() {
    FAIL_NEXT_ALLOC.store(true, Ordering::Release);
}

pub fn alloc(size: usize, align: usize) -> *mut u8 {
    SLAB.lock().alloc(size, align)
}

/// Fallible kernel allocation for callers that can return `ENOMEM`.
pub fn try_alloc(size: usize, align: usize) -> Option<*mut u8> {
    if FAIL_NEXT_ALLOC.swap(false, Ordering::AcqRel) {
        return None;
    }
    SLAB.lock().try_alloc(size, align)
}

/// Return a block to its class or to the fallback free list.
pub fn free(p: *mut u8, size: usize, align: usize) {
    SLAB.lock().free(p, size, align);
}

/// Free cached fallback chunks when physical memory is low.
pub const LOW_WATERMARK_PAGES: usize = 16 * 1024;

/// Return cached fallback blocks to the frame allocator.
pub fn trim() {
    SLAB.lock().trim();
}

/// Allocate a frame, trimming cached slab chunks once before giving up.
/// Used by user-memory paths that can return `ENOMEM`.
pub fn alloc_frame_pressure() -> Option<crate::frame_alloc::PhysFrame> {
    match crate::frames::alloc_frame() {
        Some(frame) => Some(frame),
        None => {
            trim();
            crate::frames::alloc_frame()
        }
    }
}

/// Reclaim slab caches when free frames fall below the low watermark.
pub fn reclaim_if_low() -> bool {
    if crate::frames::stats().0 >= LOW_WATERMARK_PAGES {
        return false;
    }
    trim();
    true
}

/// GlobalAlloc adapter used by `extern crate alloc` (Box/Vec/String).
pub struct KernelAllocator;

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // GlobalAlloc may report failure with a null pointer; `try_reserve`
        // relies on that instead of panicking inside the allocator.
        try_alloc(layout.size().max(1), layout.align()).unwrap_or(core::ptr::null_mut())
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

/// Segment and virtual-chunk statistics from the slab backend.
pub fn segment_stats() -> canq_common::segment::SegmentStats {
    SLAB.lock().backend().stats()
}

/// Size of one size-class chunk.
pub fn chunk_size() -> usize {
    SLAB.lock().chunk_size()
}

/// Bytes held by live and cached slab chunks.
pub fn slab_bytes() -> usize {
    let slab = SLAB.lock();
    let mut bytes = 0;
    for bin in slab.stats() {
        bytes += bin.chunks * slab.chunk_size();
    }
    let fallback = slab.fallback_stats();
    bytes + fallback.used_bytes + fallback.free_bytes
}

/// Live blocks in the class used by `size`/`align`.
pub fn in_use_for(size: usize, align: usize) -> usize {
    let index = Slab::<SegmentAllocator<Segments>>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].in_use
}

/// Chunks backing the class used by `size`/`align`.
pub fn chunks_for(size: usize, align: usize) -> usize {
    let index = Slab::<SegmentAllocator<Segments>>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].chunks
}

/// Allocate one object from every size class, verify the per-class
/// accounting, then free them all.
pub fn self_test() -> bool {
    let before = stats();
    let mut ptrs = [core::ptr::null_mut(); canq_common::slab::CLASSES];
    let mut i = 0;
    while i < canq_common::slab::CLASSES {
        let size = Slab::<SegmentAllocator<Segments>>::block_size(i);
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
        let size = Slab::<SegmentAllocator<Segments>>::block_size(i);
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
/// their cached chunks reusable.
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

/// Verify that segment-backed chunks and trimmed fallback chunks return
/// their frames to the physical allocator.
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

/// Exercise the virtual-segment fallback through the real vmalloc path.
pub fn virtual_segment_self_test() -> bool {
    struct VirtualOnly;

    impl SegmentSource for VirtualOnly {
        fn alloc_segment(&mut self) -> Option<*mut u8> {
            None
        }

        fn free_segment(&mut self, _base: *mut u8) {
            panic!("virtual-only source must not free a physical segment");
        }

        fn alloc_virtual_segment(&mut self) -> Option<*mut u8> {
            crate::vmalloc::alloc(
                canq_common::segment::SEGMENT_SIZE,
                canq_common::segment::SEGMENT_SIZE,
            )
        }

        fn free_virtual_segment(&mut self, base: *mut u8) {
            unsafe { crate::vmalloc::free(base, canq_common::segment::SEGMENT_SIZE) }
        }
    }

    let mut a = SegmentAllocator::new(VirtualOnly);
    let chunk = a
        .alloc_chunk(canq_common::segment::PAGE_SIZE, 64)
        .expect("virtual segment");
    assert_eq!(a.stats().virtual_segments, 1);
    unsafe { chunk.data.write(0x5a) };
    a.free_chunk(chunk.header);
    let stats = a.stats();
    let ok = stats.segments == 0 && stats.virtual_segments == 0;
    crate::println!(
        "[slab] virtual segment self-test: {}",
        if ok { "ok" } else { "FAIL" }
    );
    ok
}

/// Exercise the alloc crate through the slab: Box, Vec growth and drop must
/// return every block to its class.
pub fn alloc_self_test() -> bool {
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    let before = stats();
    inject_alloc_failure();
    let mut probe: Vec<u8> = Vec::new();
    let oom_ok = probe.try_reserve(64).is_err();
    let value = Box::new(0x1234_5678_9abc_def0u64);
    let mut v = Vec::new();
    for i in 0..4096u32 {
        v.push(i);
    }
    let mut big = Vec::with_capacity(200 * 1024);
    big.push(1u8);
    let big_ok = big.capacity() >= 200 * 1024 && big[0] == 1;
    let ok = oom_ok
        && *value == 0x1234_5678_9abc_def0u64
        && v.len() == 4096
        && v[1234] == 1234
        && big_ok;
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
        "[slab] Box/Vec self-test: {} (in_use clean={} oom={})",
        if ok { "ok" } else { "FAIL" },
        clean,
        oom_ok
    );
    ok && clean
}

/// Exercise a chunk larger than one 2 MiB segment through VMALLOC.
pub fn large_self_test() -> bool {
    trim();
    let before = fallback_stats();
    let size = canq_common::segment::DATA_PAGES * canq_common::segment::PAGE_SIZE + 1;
    let p = alloc(size, 64);
    assert!(!p.is_null(), "large self-test allocation failed");
    unsafe {
        p.write(0x5a);
        p.add(size - 1).write(0xa5);
    }
    let filled = unsafe { p.read() == 0x5a && p.add(size - 1).read() == 0xa5 };
    free(p, size, 64);
    let cached = fallback_stats().free_bytes >= size;
    trim();
    let after = fallback_stats();
    let clean = after.free_blocks == before.free_blocks && after.free_bytes == before.free_bytes;
    let ok = filled && cached && clean;
    crate::println!(
        "[slab] large chunk self-test: {} (size={} cached={} clean={})",
        if ok { "ok" } else { "FAIL" },
        size,
        cached,
        clean
    );
    ok
}
