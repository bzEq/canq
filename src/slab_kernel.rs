//! Kernel binding for the slab allocator.
//!
//! Chunks come from the boot heap (`alloc::alloc_bytes`).  Address spaces and
//! task structs are recycled through the slab; dead tasks return their block
//! after the scheduler's deferred-free grace period.

use crate::alloc;
use crate::slab::{Backend, Slab};
use crate::sync::IrqSpinLock;

/// Backing chunks are 64 KiB.  Small classes get many blocks per chunk; the
/// largest class gets one block per chunk.
const CHUNK_SIZE: usize = 64 * 1024;

struct BumpBackend;

impl Backend for BumpBackend {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> *mut u8 {
        alloc::alloc_bytes(size.max(1), align)
    }
}

static SLAB: IrqSpinLock<Slab<BumpBackend>> =
    IrqSpinLock::new(Slab::new(BumpBackend, CHUNK_SIZE));

pub fn alloc(size: usize, align: usize) -> *mut u8 {
    SLAB.lock().alloc(size, align)
}

pub fn free(p: *mut u8, size: usize, align: usize) {
    SLAB.lock().free(p, size, align);
}

/// Per-class usage, for self-tests and future procfs reporting.
pub fn stats() -> [crate::slab::BinStats; crate::slab::CLASSES] {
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
    let mut ptrs = [core::ptr::null_mut(); crate::slab::CLASSES];
    let mut i = 0;
    while i < crate::slab::CLASSES {
        let size = Slab::<BumpBackend>::block_size(i);
        ptrs[i] = alloc(size, 8);
        assert!(!ptrs[i].is_null(), "slab self-test allocation failed");
        i += 1;
    }

    let mid = stats();
    let mut ok = true;
    i = 0;
    while i < crate::slab::CLASSES {
        if mid[i].in_use != before[i].in_use + 1 {
            ok = false;
        }
        i += 1;
    }

    i = 0;
    while i < crate::slab::CLASSES {
        let size = Slab::<BumpBackend>::block_size(i);
        free(ptrs[i], size, 8);
        i += 1;
    }
    let after = stats();
    i = 0;
    while i < crate::slab::CLASSES {
        if after[i].in_use != before[i].in_use {
            ok = false;
        }
        i += 1;
    }

    crate::println!("[slab] classes={} self-test: {}", crate::slab::CLASSES, if ok { "ok" } else { "FAIL" });
    ok
}
