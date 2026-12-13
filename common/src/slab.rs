//! Size-class slab allocator core.
//!
//! Kernel objects are rounded up to a power-of-two block class.  Each class
//! keeps an intrusive free list in the free blocks themselves; a class grows
//! by requesting a chunk from its backing allocator.  Empty chunks are
//! returned to the backend, so a segment/page backend can release the frames.
//! The core has no kernel dependencies so the verifier can include this exact
//! source.
//!
//! Callers must pass the same `size` and `align` to [`Slab::free`] that they
//! passed to [`Slab::alloc`].  Allocations that do not fit a class, or need
//! more than 64-byte alignment, use a fallback free list.  Fallback chunks
//! are reused whole at any power-of-two alignment; a `trim()` releases them
//! to the backend.  The backend owns one metadata record per chunk, so the
//! slab never splits or coalesces a cached chunk.

use core::mem::size_of;
use core::ptr;

/// Smallest block class.  Every block can hold a free-list pointer.
pub const MIN_BLOCK: usize = 32;
/// Largest block class; larger objects use the fallback path.
pub const MAX_BLOCK: usize = 64 * 1024;
/// Power-of-two classes from 32 bytes through 64 KiB.
pub const CLASSES: usize = 12;
/// Free fallback bytes kept after a free before older chunks are trimmed.
pub const FALLBACK_CACHE_LIMIT: usize = 4 * 1024 * 1024;
/// Chunk alignment covers every object alignment the slab handles.
const CHUNK_ALIGN: usize = 64;
/// Fallback blocks are page-granular so they can be returned as whole pages.
const SLAB_PAGE: usize = 4096;

pub struct Chunk {
    pub data: *mut u8,
    pub header: *mut ChunkHeader,
}

/// Chunk metadata lives in the backing segment, never in the block area.
#[repr(C)]
pub struct ChunkHeader {
    pub next: *mut ChunkHeader,
    pub data: *mut u8,
    pub size: usize,
    pub in_use: usize,
    /// Backend kind: [`CHUNK_SEGMENT`] or [`CHUNK_VIRTUAL`].
    pub kind: u8,
}

/// A chunk carved from a 2 MiB segment.
pub const CHUNK_SEGMENT: u8 = 0;
/// A chunk backed by a contiguous virtual mapping.
pub const CHUNK_VIRTUAL: u8 = 1;

pub trait Backend {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> Option<Chunk>;
    /// Release a chunk returned by [`Backend::alloc_chunk`].
    fn free_chunk(&mut self, header: *mut ChunkHeader);
}

#[derive(Clone, Copy)]
struct Bin {
    free: *mut u8,
    in_use: usize,
    chunks: *mut ChunkHeader,
    chunk_count: usize,
}

const EMPTY_BIN: Bin = Bin {
    free: ptr::null_mut(),
    in_use: 0,
    chunks: ptr::null_mut(),
    chunk_count: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinStats {
    pub block_size: usize,
    pub in_use: usize,
    pub free: usize,
    pub chunks: usize,
}

#[repr(C)]
struct FallbackHeader {
    next: *mut FallbackHeader,
    /// Total visible block size; for cached blocks this is a multiple of
    /// `SLAB_PAGE`.
    size: usize,
    /// Metadata for the backing chunk/run.
    chunk: *mut ChunkHeader,
}

const FALLBACK_LINK: usize = size_of::<*mut FallbackHeader>();
const FALLBACK_OVERHEAD: usize = size_of::<FallbackHeader>() + FALLBACK_LINK;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FallbackStats {
    pub used_blocks: usize,
    pub used_bytes: usize,
    pub free_blocks: usize,
    pub free_bytes: usize,
}

pub struct Slab<B: Backend> {
    backend: B,
    chunk_size: usize,
    bins: [Bin; CLASSES],
    fallback: *mut FallbackHeader,
    fallback_used_blocks: usize,
    fallback_used_bytes: usize,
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
            fallback: ptr::null_mut(),
            fallback_used_blocks: 0,
            fallback_used_bytes: 0,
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
        self.try_alloc(size, align)
            .expect("slab allocation failed")
    }

    /// Fallible variant of [`Slab::alloc`], for callers that can propagate
    /// memory pressure instead of panicking.
    pub fn try_alloc(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        assert!(
            align.is_power_of_two(),
            "slab alignment must be a power of two"
        );
        let Some(index) = Self::class_for(size, align) else {
            return self.alloc_fallback(size.max(1), align);
        };
        let block = Self::block_size(index);
        {
            let bin = &mut self.bins[index];
            if !bin.free.is_null() {
                let p = bin.free;
                // SAFETY: a free block stores the next free block in its
                // first word, and block_size >= size_of::<*mut u8>().
                bin.free = unsafe { *(p as *mut *mut u8) };
                let chunk = Self::chunk_for(bin, p);
                unsafe { (*chunk).in_use += 1 };
                bin.in_use += 1;
                return Some(p);
            }
        }

        let chunk_size = self.chunk_size.max(block);
        let mut chunk = self.backend.alloc_chunk(chunk_size, CHUNK_ALIGN);
        if chunk.is_none() {
            // Cached fallback chunks can supply the contiguous run that the
            // segment allocator could not find.
            self.trim_fallback();
            chunk = self.backend.alloc_chunk(chunk_size, CHUNK_ALIGN);
        }
        let chunk = chunk?;
        let header = chunk.header;
        let bin = &mut self.bins[index];
        unsafe {
            (*header).next = bin.chunks;
            (*header).data = chunk.data;
            (*header).size = chunk_size;
            (*header).in_use = 1;
        }
        bin.chunks = header;
        bin.chunk_count += 1;

        let count = chunk_size / block;
        assert!(count > 0, "slab chunk has no blocks");
        let mut i = 1;
        while i < count {
            // SAFETY: blocks live in the chunk data and each one is large
            // enough for the free-list word.
            let p = unsafe { chunk.data.add(i * block) };
            unsafe { *(p as *mut *mut u8) = bin.free };
            bin.free = p;
            i += 1;
        }
        bin.in_use += 1;
        Some(chunk.data)
    }

    /// Return an object allocated by [`Slab::alloc`] with the same size and
    /// alignment.  The last block in a size-class chunk releases the whole
    /// chunk; cached fallback blocks stay on the fallback free list until
    /// [`Slab::trim`].
    pub fn free(&mut self, p: *mut u8, size: usize, align: usize) {
        let Some(index) = Self::class_for(size, align) else {
            self.free_fallback(p, size.max(1));
            return;
        };
        assert!(!p.is_null(), "slab free of null");
        let block = Self::block_size(index);
        debug_assert_eq!(
            p as usize % CHUNK_ALIGN.min(block),
            0,
            "slab free of unaligned block"
        );
        let bin = &mut self.bins[index];
        assert!(bin.in_use > 0, "slab double free");
        let chunk = Self::chunk_for(bin, p);
        unsafe {
            assert!((*chunk).in_use > 0, "slab chunk accounting");
            (*chunk).in_use -= 1;
        }
        bin.in_use -= 1;

        if unsafe { (*chunk).in_use } != 0 {
            // SAFETY: `p` is a block from this class and is no longer
            // referenced by its owner; the first word holds the next free
            // block.
            unsafe { *(p as *mut *mut u8) = bin.free };
            bin.free = p;
            return;
        }

        Self::unlink_chunk(bin, chunk);
        Self::filter_chunk_blocks(bin, chunk);
        let header = chunk;
        drop(bin);
        self.backend.free_chunk(header);
    }

    /// Release cached fallback blocks to the backend.  Size-class chunks are
    /// already released as soon as their last block is freed.
    pub fn trim(&mut self) {
        self.trim_fallback();
    }

    fn chunk_for(bin: &Bin, p: *mut u8) -> *mut ChunkHeader {
        let addr = p as usize;
        let mut chunk = bin.chunks;
        while !chunk.is_null() {
            let start = unsafe { (*chunk).data } as usize;
            let end = start + unsafe { (*chunk).size };
            if addr >= start && addr < end {
                return chunk;
            }
            chunk = unsafe { (*chunk).next };
        }
        panic!("slab block outside chunk");
    }

    fn unlink_chunk(bin: &mut Bin, chunk: *mut ChunkHeader) {
        let mut prev: *mut ChunkHeader = ptr::null_mut();
        let mut cur = bin.chunks;
        while !cur.is_null() && cur != chunk {
            prev = cur;
            cur = unsafe { (*cur).next };
        }
        assert!(!cur.is_null(), "slab chunk not linked");
        let next = unsafe { (*chunk).next };
        if prev.is_null() {
            bin.chunks = next;
        } else {
            unsafe { (*prev).next = next };
        }
        bin.chunk_count -= 1;
    }

    /// Drop every free block belonging to `chunk` from the bin free list.
    fn filter_chunk_blocks(bin: &mut Bin, chunk: *mut ChunkHeader) {
        let start = unsafe { (*chunk).data } as usize;
        let end = start + unsafe { (*chunk).size };
        let mut cur = bin.free;
        let mut head: *mut u8 = ptr::null_mut();
        while !cur.is_null() {
            let next = unsafe { *(cur as *mut *mut u8) };
            let addr = cur as usize;
            if addr < start || addr >= end {
                unsafe { *(cur as *mut *mut u8) = head };
                head = cur;
            }
            cur = next;
        }
        bin.free = head;
    }

    fn align_up(value: usize, align: usize) -> usize {
        debug_assert!(align.is_power_of_two());
        (value + align - 1) & !(align - 1)
    }

    /// Allocate a block outside the size classes.  Cached chunks are kept in
    /// address order and reused whole; the backend owns their metadata.
    fn alloc_fallback(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        let mut prev: *mut FallbackHeader = ptr::null_mut();
        let mut cur = self.fallback;
        while !cur.is_null() {
            let header = cur as usize;
            let data = Self::align_up(
                header
                    .checked_add(FALLBACK_OVERHEAD)
                    .expect("fallback overflow"),
                align,
            );
            let end = data.checked_add(size).expect("fallback overflow");
            let block_size = unsafe { (*cur).size };
            let block_end = header.checked_add(block_size).expect("fallback overflow");

            if end <= block_end {
                let next = unsafe { (*cur).next };
                if prev.is_null() {
                    self.fallback = next;
                } else {
                    unsafe { (*prev).next = next };
                }

                unsafe {
                    *((data - FALLBACK_LINK) as *mut *mut FallbackHeader) = cur;
                }
                self.fallback_used_blocks += 1;
                self.fallback_used_bytes = self
                    .fallback_used_bytes
                    .checked_add(size)
                    .expect("fallback stats overflow");
                return Some(data as *mut u8);
            }

            prev = cur;
            cur = unsafe { (*cur).next };
        }

        // A chunk starts page-aligned, so the data offset lies in
        // `FALLBACK_OVERHEAD..align + FALLBACK_OVERHEAD` for any alignment.
        let total = Self::align_up(
            align
                .checked_add(FALLBACK_OVERHEAD)
                .and_then(|v| v.checked_add(size))
                .expect("fallback overflow"),
            SLAB_PAGE,
        );
        // The backend only needs page alignment; the fallback header aligns
        // the visible block itself, so over-aligned requests stay cacheable.
        let chunk = self.alloc_fallback_chunk(total, SLAB_PAGE.max(size_of::<usize>()))?;
        let header = chunk.data as *mut FallbackHeader;
        let data = Self::align_up(
            (header as usize)
                .checked_add(FALLBACK_OVERHEAD)
                .expect("fallback overflow"),
            align,
        );
        unsafe {
            (*header).next = ptr::null_mut();
            (*header).size = total;
            (*header).chunk = chunk.header;
            *((data - FALLBACK_LINK) as *mut *mut FallbackHeader) = header;
        }
        self.fallback_used_blocks += 1;
        self.fallback_used_bytes = self
            .fallback_used_bytes
            .checked_add(size)
            .expect("fallback stats overflow");
        Some(data as *mut u8)
    }

    fn alloc_fallback_chunk(&mut self, total: usize, align: usize) -> Option<Chunk> {
        let chunk = self.backend.alloc_chunk(total, align);
        if chunk.is_some() {
            return chunk;
        }
        // Free cached fallback chunks first; they are the best candidate for
        // making a contiguous run available again.
        self.trim_fallback();
        self.backend.alloc_chunk(total, align)
    }

    /// Insert a cached fallback chunk in address order.  Chunks are not
    /// split or merged because their metadata is owned by the backend.
    fn insert_fallback(&mut self, block: *mut FallbackHeader) {
        let addr = block as usize;
        let mut prev: *mut FallbackHeader = ptr::null_mut();
        let mut cur = self.fallback;
        while !cur.is_null() && (cur as usize) < addr {
            prev = cur;
            cur = unsafe { (*cur).next };
        }
        assert!(cur as usize != addr, "slab fallback double free");

        unsafe { (*block).next = cur };
        if prev.is_null() {
            self.fallback = block;
        } else {
            unsafe { (*prev).next = block };
        }
    }

    fn free_fallback(&mut self, p: *mut u8, size: usize) {
        assert!(!p.is_null(), "slab free of null");
        let header = unsafe { *((p.sub(FALLBACK_LINK)) as *mut *mut FallbackHeader) };
        assert!(!header.is_null(), "slab fallback header missing");
        debug_assert!(p as usize >= header as usize + FALLBACK_OVERHEAD);
        debug_assert!(
            p as usize + size <= header as usize + unsafe { (*header).size },
            "slab fallback free size mismatch"
        );
        assert!(self.fallback_used_blocks > 0, "slab fallback double free");
        assert!(
            self.fallback_used_bytes >= size,
            "slab fallback free size mismatch"
        );
        self.fallback_used_blocks -= 1;
        self.fallback_used_bytes -= size;

        self.insert_fallback(header);
        self.trim_fallback_excess();
    }

    fn trim_fallback(&mut self) {
        let mut cur = self.fallback;
        self.fallback = ptr::null_mut();
        while !cur.is_null() {
            let next = unsafe { (*cur).next };
            self.backend.free_chunk(unsafe { (*cur).chunk });
            cur = next;
        }
    }

    /// Drop cached chunks from the front until the cache is under its
    /// watermark.  The list is address-ordered; this is a coarse eviction
    /// policy, not LRU.
    fn trim_fallback_excess(&mut self) {
        let mut bytes = self.fallback_stats().free_bytes;
        while bytes > FALLBACK_CACHE_LIMIT && !self.fallback.is_null() {
            let cur = self.fallback;
            self.fallback = unsafe { (*cur).next };
            let freed = unsafe { (*cur).size };
            self.backend.free_chunk(unsafe { (*cur).chunk });
            bytes = bytes.saturating_sub(freed);
        }
    }

    /// Snapshot fallback usage and free-list shape.
    pub fn fallback_stats(&self) -> FallbackStats {
        let mut free_blocks: usize = 0;
        let mut free_bytes: usize = 0;
        let mut cur = self.fallback;
        while !cur.is_null() {
            free_blocks += 1;
            free_bytes = free_bytes
                .checked_add(unsafe { (*cur).size })
                .expect("fallback stats overflow");
            cur = unsafe { (*cur).next };
        }
        FallbackStats {
            used_blocks: self.fallback_used_blocks,
            used_bytes: self.fallback_used_bytes,
            free_blocks,
            free_bytes,
        }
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
                chunks: bin.chunk_count,
            };
            i += 1;
        }
        out
    }

    /// Size of one size-class chunk requested from the backend.
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Backend statistics, for procfs and self-tests.
    pub fn backend(&self) -> &B {
        &self.backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bump {
        data: Vec<u8>,
        base: usize,
        used: usize,
        headers: Vec<ChunkHeader>,
        frees: usize,
        freed_ptr: usize,
    }

    impl Backend for Bump {
        fn alloc_chunk(&mut self, size: usize, align: usize) -> Option<Chunk> {
            let start = (self.base + self.used + align - 1) & !(align - 1);
            let end = start + size;
            let data_end = self.data.as_ptr() as usize + self.data.len();
            if end > data_end {
                return None;
            }
            self.used = end - self.base;

            let len = self.headers.len();
            let header = unsafe { self.headers.as_mut_ptr().add(len) };
            unsafe {
                header.write(ChunkHeader {
                    next: ptr::null_mut(),
                    data: start as *mut u8,
                    size,
                    in_use: 0,
                    kind: CHUNK_SEGMENT,
                });
                self.headers.set_len(len + 1);
            }
            Some(Chunk {
                data: start as *mut u8,
                header,
            })
        }

        fn free_chunk(&mut self, header: *mut ChunkHeader) {
            self.frees += 1;
            self.freed_ptr = unsafe { (*header).data as usize };
        }
    }

    fn slab_with(arena: usize) -> Slab<Bump> {
        let mut data = vec![0; arena + 4096];
        let raw = data.as_mut_ptr() as usize;
        let base = (raw + 63) & !63;
        Slab::new(
            Bump {
                data,
                base,
                used: 0,
                headers: Vec::with_capacity(4096),
                frees: 0,
                freed_ptr: 0,
            },
            1024,
        )
    }

    fn slab() -> Slab<Bump> {
        slab_with(512 * 1024)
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
        let keep = s.alloc(100, 8);
        assert!(!p.is_null());
        unsafe { p.write(0x5a) };
        assert_eq!(s.stats()[class].in_use, 2);
        s.free(p, 100, 8);
        assert_eq!(s.stats()[class].in_use, 1);
        let q = s.alloc(100, 8);
        assert_eq!(p, q);
        s.free(q, 100, 8);
        s.free(keep, 100, 8);
        assert_eq!(s.stats()[class].in_use, 0);
        assert_eq!(s.stats()[class].chunks, 0);
    }

    #[test]
    fn empty_chunk_is_released_and_kept_chunk_is_not() {
        let mut s = slab();
        let class = Slab::<Bump>::class_for(100, 8).unwrap();
        let p = s.alloc(100, 8);
        let q = s.alloc(100, 8);
        assert_eq!(s.stats()[class].chunks, 1);
        s.free(p, 100, 8);
        assert_eq!(s.stats()[class].chunks, 1);
        s.free(q, 100, 8);
        assert_eq!(s.stats()[class].chunks, 0);
        assert_eq!(s.backend.frees, 1);
        assert_eq!(s.backend.freed_ptr, p as usize);
    }

    #[test]
    fn large_fallback_bypasses_bins() {
        let mut s = slab();
        let p = s.alloc(MAX_BLOCK + 1, 8);
        assert!(!p.is_null());
        s.free(p, MAX_BLOCK + 1, 8);
        assert_eq!(s.stats().iter().map(|b| b.in_use).sum::<usize>(), 0);
        let stats = s.fallback_stats();
        assert_eq!(stats.used_blocks, 0);
        assert_eq!(stats.free_blocks, 1);
        assert_eq!(s.backend.frees, 0);
        s.trim();
        assert_eq!(s.fallback_stats().free_blocks, 0);
        assert_eq!(s.backend.frees, 1);
    }

    #[test]
    fn fallback_reuses_whole_chunks() {
        let mut s = slab();
        let size = MAX_BLOCK + 1;
        let a = s.alloc(size, 8);
        let b = s.alloc(size, 8);
        assert!(!a.is_null() && !b.is_null());
        assert_eq!(s.fallback_stats().used_blocks, 2);

        s.free(a, size, 8);
        s.free(b, size, 8);
        let stats = s.fallback_stats();
        assert_eq!(stats.used_blocks, 0);
        assert_eq!(stats.free_blocks, 2);
        assert!(stats.free_bytes >= 2 * size);

        let c = s.alloc(size, 8);
        assert_eq!(c, a);
        s.free(c, size, 8);
    }

    #[test]
    fn fallback_reuses_over_aligned_block() {
        let mut s = slab();
        let p = s.alloc(128, 4096);
        assert!(!p.is_null());
        assert_eq!(p as usize % 4096, 0);
        unsafe { p.write(0x7f) };
        s.free(p, 128, 4096);

        let q = s.alloc(128, 4096);
        assert_eq!(q, p);
        assert_eq!(unsafe { q.read() }, 0x7f);
        s.free(q, 128, 4096);
        assert_eq!(s.fallback_stats().used_blocks, 0);
    }

    #[test]
    fn fallback_over_page_alignment_is_cached() {
        let mut s = slab();
        let p = s.alloc(128, 8192);
        assert!(!p.is_null());
        assert_eq!(p as usize % 8192, 0);
        unsafe { p.write(0x3c) };
        s.free(p, 128, 8192);
        assert_eq!(s.fallback_stats().free_blocks, 1);
        assert_eq!(s.backend.frees, 0);

        let q = s.alloc(128, 8192);
        assert_eq!(q, p);
        assert_eq!(unsafe { q.read() }, 0x3c);
        s.free(q, 128, 8192);
        s.trim();
        assert_eq!(s.backend.frees, 1);
    }

    #[test]
    fn fallback_repeated_alloc_free_is_stable() {
        let mut s = slab();
        let size = MAX_BLOCK + 1;
        let first = s.alloc(size, 8);
        s.free(first, size, 8);
        let baseline = s.fallback_stats();

        let mut i = 0;
        while i < 16 {
            let p = s.alloc(size, 8);
            assert_eq!(p, first);
            s.free(p, size, 8);
            i += 1;
        }

        let stats = s.fallback_stats();
        assert_eq!(stats.used_blocks, 0);
        assert_eq!(stats.free_blocks, baseline.free_blocks);
        assert_eq!(stats.free_bytes, baseline.free_bytes);
    }

    #[test]
    fn fallback_cache_stays_under_watermark() {
        let mut s = slab_with(12 * 1024 * 1024);
        let size = 2 * 1024 * 1024;
        let mut ptrs = [core::ptr::null_mut(); 4];
        for p in ptrs.iter_mut() {
            *p = s.alloc(size, 8);
            assert!(!p.is_null());
        }
        for p in ptrs {
            s.free(p, size, 8);
        }
        let stats = s.fallback_stats();
        assert!(stats.free_bytes <= FALLBACK_CACHE_LIMIT);
        s.trim();
        assert_eq!(s.fallback_stats().free_blocks, 0);
    }

    #[test]
    fn random_mixed_alloc_free_is_consistent() {
        let mut s = slab();
        let mut live: [Option<(*mut u8, usize, usize, u8)>; 32] = [None; 32];
        let aligns = [8usize, 64, 4096, 8192];
        let mut seed = 0x5eed_1234_abcd_ef01u64;
        let mut op = 0;
        while op < 2000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let slot = (seed as usize) % live.len();
            if live[slot].is_none() {
                let size = match (seed >> 8) % 4 {
                    0 => 1 + ((seed >> 16) as usize % 64),
                    1 => 1 + ((seed >> 16) as usize % 4096),
                    2 => MAX_BLOCK + 1 + ((seed >> 16) as usize % 4096),
                    _ => 32 * 1024 + ((seed >> 16) as usize % (32 * 1024)),
                };
                let align = aligns[((seed >> 24) as usize) % aligns.len()];
                if let Some(p) = s.try_alloc(size, align) {
                    let tag = op as u8;
                    unsafe {
                        p.write(tag);
                        if size > 1 {
                            p.add(size - 1).write(!tag);
                        }
                    }
                    let start = p as usize;
                    let end = start + size;
                    let mut j = 0;
                    while j < live.len() {
                        if j != slot {
                            if let Some((q, qsize, _, _)) = live[j] {
                                let qstart = q as usize;
                                let qend = qstart + qsize;
                                if start < qend && qstart < end {
                                    panic!(
                                        "overlap op={op} slot={slot} size={size} align={align} p={p:?} with slot={j} q={q:?} qsize={qsize}"
                                    );
                                }
                            }
                        }
                        j += 1;
                    }
                    live[slot] = Some((p, size, align, tag));
                }
            } else if let Some((p, size, align, tag)) = live[slot].take() {
                unsafe {
                    assert_eq!(p.read(), tag, "live slab block was overwritten");
                    if size > 1 {
                        assert_eq!(p.add(size - 1).read(), !tag, "live slab tail was overwritten");
                    }
                }
                s.free(p, size, align);
            }
            let mut j = 0;
            while j < live.len() {
                if let Some((q, qsize, qalign, qtag)) = live[j] {
                    unsafe {
                        if q.read() != qtag
                            || (qsize > 1 && q.add(qsize - 1).read() != !qtag)
                        {
                            panic!(
                                "corruption after op={op} slot={j} q={q:?} qsize={qsize} qalign={qalign} qtag={qtag}"
                            );
                        }
                    }
                }
                j += 1;
            }
            op += 1;
        }

        for entry in live.iter_mut() {
            if let Some((p, size, align, tag)) = entry.take() {
                unsafe {
                    assert_eq!(p.read(), tag);
                    if size > 1 {
                        assert_eq!(p.add(size - 1).read(), !tag);
                    }
                }
                s.free(p, size, align);
            }
        }
        s.trim();
        assert_eq!(s.stats().iter().map(|bin| bin.in_use).sum::<usize>(), 0);
        assert_eq!(s.fallback_stats().used_blocks, 0);
        assert_eq!(s.fallback_stats().free_blocks, 0);
    }

    #[test]
    fn try_alloc_reports_backend_exhaustion() {
        let mut s = slab();
        let p = s.try_alloc(600 * 1024, 8);
        assert!(p.is_none());
        assert_eq!(s.fallback_stats().free_blocks, 0);
        // A failed attempt must leave the allocator usable.
        let q = s.try_alloc(64, 8).expect("small allocation after failure");
        s.free(q, 64, 8);
    }

    #[test]
    #[should_panic(expected = "slab fallback double free")]
    fn fallback_double_free_panics() {
        let mut s = slab();
        let p = s.alloc(MAX_BLOCK + 1, 8);
        s.free(p, MAX_BLOCK + 1, 8);
        s.free(p, MAX_BLOCK + 1, 8);
    }
}
