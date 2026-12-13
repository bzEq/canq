//! Size-class slab allocator core.
//!
//! Kernel objects are rounded up to a power-of-two block class.  Each class
//! keeps an intrusive free list in the free blocks themselves; a class grows
//! by requesting a chunk from its backing allocator.  The core has no kernel
//! dependencies so the verifier can include this exact source.
//!
//! Callers must pass the same `size` and `align` to [`Slab::free`] that they
//! passed to [`Slab::alloc`].  Allocations that do not fit a class, or need
//! more than 64-byte alignment, fall back to the backend and are not
//! reclaimable through this slab.

use core::mem::size_of;
use core::ptr;

/// Smallest block class.  Every block can hold a free-list pointer.
pub const MIN_BLOCK: usize = 32;
/// Largest block class; larger objects use the backend directly.
pub const MAX_BLOCK: usize = 128 * 1024;
/// Power-of-two classes from 32 bytes through 128 KiB.
pub const CLASSES: usize = 13;
/// Chunk alignment covers every object alignment the slab handles.
const CHUNK_ALIGN: usize = 64;

pub trait Backend {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> *mut u8;
}

#[derive(Clone, Copy)]
struct Bin {
    free: *mut u8,
    in_use: usize,
    chunks: usize,
}

const EMPTY_BIN: Bin = Bin {
    free: ptr::null_mut(),
    in_use: 0,
    chunks: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinStats {
    pub block_size: usize,
    pub in_use: usize,
    pub free: usize,
    pub chunks: usize,
}

pub struct Slab<B: Backend> {
    backend: B,
    chunk_size: usize,
    bins: [Bin; CLASSES],
}

// Free-list pointers are ordinary kernel heap addresses; a Slab may move
// between CPUs, but the owning lock serializes every access.
unsafe impl<B: Backend + Send> Send for Slab<B> {}

impl<B: Backend> Slab<B> {
    pub const fn new(backend: B, chunk_size: usize) -> Self {
        Self {
            backend,
            chunk_size,
            bins: [EMPTY_BIN; CLASSES],
        }
    }

    /// Return the class index for `size`/`align`, or `None` for a fallback
    /// allocation.
    pub fn class_for(size: usize, align: usize) -> Option<usize> {
        if !align.is_power_of_two() || align > CHUNK_ALIGN {
            return None;
        }
        let need = size.max(size_of::<*mut u8>()).max(align);
        if need > MAX_BLOCK {
            return None;
        }
        let block = need.next_power_of_two().max(MIN_BLOCK);
        let index = block.trailing_zeros() - MIN_BLOCK.trailing_zeros();
        debug_assert!((index as usize) < CLASSES);
        Some(index as usize)
    }

    pub fn block_size(index: usize) -> usize {
        MIN_BLOCK << index
    }

    /// Allocate one object.  The returned memory is uninitialized.
    pub fn alloc(&mut self, size: usize, align: usize) -> *mut u8 {
        let Some(index) = Self::class_for(size, align) else {
            return self.backend.alloc_chunk(size.max(1), align);
        };
        let block = Self::block_size(index);
        let bin = &mut self.bins[index];

        if !bin.free.is_null() {
            let p = bin.free;
            // SAFETY: a free block stores the next free block in its first
            // word, and block_size >= size_of::<*mut u8>().
            bin.free = unsafe { *(p as *mut *mut u8) };
            bin.in_use += 1;
            return p;
        }

        let chunk_size = self.chunk_size.max(block);
        let chunk = self.backend.alloc_chunk(chunk_size, CHUNK_ALIGN);
        assert!(!chunk.is_null(), "slab backing allocation failed");
        bin.chunks += 1;

        let count = chunk_size / block;
        let mut i = 1;
        while i < count {
            // SAFETY: the backing chunk is at least count * block bytes and
            // every block is large enough for the free-list pointer.
            let p = unsafe { chunk.add(i * block) };
            unsafe { *(p as *mut *mut u8) = bin.free };
            bin.free = p;
            i += 1;
        }
        bin.in_use += 1;
        chunk
    }

    /// Return an object allocated by [`Slab::alloc`] with the same size and
    /// alignment.  Fallback allocations are ignored.
    pub fn free(&mut self, p: *mut u8, size: usize, align: usize) {
        let Some(index) = Self::class_for(size, align) else {
            return;
        };
        assert!(!p.is_null(), "slab free of null");
        let block = Self::block_size(index);
        debug_assert_eq!(p as usize % block, 0, "slab free of unaligned block");
        let bin = &mut self.bins[index];
        assert!(bin.in_use > 0, "slab double free");
        // SAFETY: `p` is a block from this class and is no longer referenced
        // by its owner; the first word holds the next free block.
        unsafe { *(p as *mut *mut u8) = bin.free };
        bin.free = p;
        bin.in_use -= 1;
    }

    /// Number of live allocations in one class (Kani helper).
    #[cfg(kani)]
    pub fn in_use(&self, index: usize) -> usize {
        self.bins[index].in_use
    }

    /// Snapshot per-class usage.  Counting the free list is O(objects), so
    /// this is intended for debug/self-test paths.
    pub fn stats(&self) -> [BinStats; CLASSES] {
        let mut out = [BinStats {
            block_size: 0,
            in_use: 0,
            free: 0,
            chunks: 0,
        }; CLASSES];
        let mut i = 0;
        while i < CLASSES {
            let bin = self.bins[i];
            let mut free = 0;
            let mut p = bin.free;
            while !p.is_null() {
                free += 1;
                // SAFETY: every free block stores the next free block.
                p = unsafe { *(p as *mut *mut u8) };
            }
            out[i] = BinStats {
                block_size: Self::block_size(i),
                in_use: bin.in_use,
                free,
                chunks: bin.chunks,
            };
            i += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(4096))]
    struct Bump {
        data: [u8; 256 * 1024],
        used: usize,
    }

    impl Backend for Bump {
        fn alloc_chunk(&mut self, size: usize, align: usize) -> *mut u8 {
            let base = self.data.as_mut_ptr() as usize;
            let start = (base + self.used + align - 1) & !(align - 1);
            let end = start + size;
            assert!(end <= base + self.data.len());
            self.used = end - base;
            start as *mut u8
        }
    }

    fn slab() -> Slab<Bump> {
        Slab::new(
            Bump {
                data: [0; 256 * 1024],
                used: 0,
            },
            1024,
        )
    }

    #[test]
    fn classes_cover_power_of_two_blocks() {
        assert_eq!(Slab::<Bump>::class_for(1, 8), Some(0));
        assert_eq!(Slab::<Bump>::class_for(32, 8), Some(0));
        assert_eq!(Slab::<Bump>::class_for(33, 8), Some(1));
        assert_eq!(Slab::<Bump>::class_for(MAX_BLOCK, 8), Some(CLASSES - 1));
        assert_eq!(Slab::<Bump>::class_for(MAX_BLOCK + 1, 8), None);
        assert_eq!(Slab::<Bump>::class_for(64, 128), None);
    }

    #[test]
    fn alloc_write_free_reuses_block() {
        let mut s = slab();
        let class = Slab::<Bump>::class_for(100, 8).unwrap();
        let p = s.alloc(100, 8);
        assert!(!p.is_null());
        unsafe { p.write(0x5a) };
        assert_eq!(s.stats()[class].in_use, 1);
        s.free(p, 100, 8);
        assert_eq!(s.stats()[class].in_use, 0);
        let q = s.alloc(100, 8);
        assert_eq!(p, q);
        s.free(q, 100, 8);
    }

    #[test]
    fn large_fallback_bypasses_bins() {
        let mut s = slab();
        let p = s.alloc(MAX_BLOCK + 1, 8);
        assert!(!p.is_null());
        s.free(p, MAX_BLOCK + 1, 8);
        assert_eq!(s.stats().iter().map(|b| b.in_use).sum::<usize>(), 0);
    }
}
