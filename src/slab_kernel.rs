//! Kernel binding for the slab allocator.
//!
//! Chunks come from the boot heap (`heap::alloc_bytes`).  Address spaces and
//! task structs are recycled through the slab; dead tasks return their block
//! after the scheduler's deferred-free grace period.  The same slab backs the
//! kernel's `alloc` crate global allocator for Box/Vec users.

use crate::heap;
use crate::sync::IrqSpinLock;
use canq_common::slab::{Backend, Slab};
use core::alloc::{GlobalAlloc, Layout};

/// Backing chunks are 64 KiB.  Small classes get many blocks per chunk; the
/// largest class gets one block per chunk.
const CHUNK_SIZE: usize = 64 * 1024;

struct BumpBackend;

impl Backend for BumpBackend {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> *mut u8 {
        heap::alloc_bytes(size.max(1), align)
    }
}

static SLAB: IrqSpinLock<Slab<BumpBackend>> =
    IrqSpinLock::new(Slab::new(BumpBackend, CHUNK_SIZE));

pub fn alloc(size: usize, align: usize) -> *mut u8 {
    SLAB.lock().alloc(size, align)
}

/// Return a block to its class.  Fallback allocations (huge or
/// over-aligned) are ignored because the bump heap cannot reclaim them.
pub fn free(p: *mut u8, size: usize, align: usize) {
    SLAB.lock().free(p, size, align);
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

/// Live blocks in the class used by `size`/`align`.
pub fn in_use_for(size: usize, align: usize) -> usize {
    let index = Slab::<BumpBackend>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].in_use
}

/// Chunks backing the class used by `size`/`align`.
pub fn chunks_for(size: usize, align: usize) -> usize {
    let index = Slab::<BumpBackend>::class_for(size, align).expect("slab class");
    SLAB.lock().stats()[index].chunks
}

/// Allocate one object from every size class, verify the per-class
/// accounting, then free them all.
pub fn self_test() -> bool {
    let before = stats();
    let mut ptrs = [core::ptr::null_mut(); canq_common::slab::CLASSES];
    let mut i = 0;
    while i < canq_common::slab::CLASSES {
        let size = Slab::<BumpBackend>::block_size(i);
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
        let size = Slab::<BumpBackend>::block_size(i);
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

    crate::println!("[slab] classes={} self-test: {}", canq_common::slab::CLASSES, if ok { "ok" } else { "FAIL" });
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
    let ok = *value == 0x1234_5678_9abc_def0u64 && v.len() == 4096 && v[1234] == 1234;
    drop(v);
    drop(value);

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
