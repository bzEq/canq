//! 2 MiB page segments for the kernel slab.
//!
//! A segment starts with a metadata page followed by 31 data pages of 64 KiB.
//! Chunk headers live in the metadata page, so the data pages are exactly the
//! slab chunk size and can be returned to the buddy allocator as whole
//! segments when every data page is free.

use core::mem::size_of;
use core::ptr;

use crate::slab::{Backend, Chunk, ChunkHeader, CHUNK_SEGMENT, CHUNK_VIRTUAL};

pub const PAGE_SIZE: usize = 64 * 1024;
pub const SEGMENT_SIZE: usize = 2 * 1024 * 1024;
pub const SEGMENT_PAGES: usize = SEGMENT_SIZE / PAGE_SIZE;
pub const DATA_PAGES: usize = SEGMENT_PAGES - 1;

const FREE: u8 = 0;
const USED: u8 = 1;
/// Hardware page reserved directly below a virtual chunk for its metadata.
pub const VIRTUAL_HEADER_SIZE: usize = 4096;

#[repr(C)]
struct PageMeta {
    header: ChunkHeader,
    state: u8,
    slot: u8,
    run: u8,
    owner: *mut SegmentHeader,
}

#[repr(C)]
struct SegmentHeader {
    next: *mut SegmentHeader,
    free_pages: usize,
    virtual_segment: bool,
    pages: [PageMeta; SEGMENT_PAGES],
}

const _: () = assert!(size_of::<SegmentHeader>() <= PAGE_SIZE);

pub trait SegmentSource {
    /// Allocate one 2 MiB, 2 MiB-aligned segment.
    fn alloc_segment(&mut self) -> Option<*mut u8>;
    /// Release a segment returned by [`SegmentSource::alloc_segment`].
    fn free_segment(&mut self, base: *mut u8);

    /// Allocate a virtually contiguous 2 MiB segment when physical
    /// allocation has failed because of fragmentation.  The default reports
    /// virtual segments unsupported.
    fn alloc_virtual_segment(&mut self) -> Option<*mut u8> {
        None
    }

    /// Release a segment returned by [`SegmentSource::alloc_virtual_segment`].
    fn free_virtual_segment(&mut self, base: *mut u8) {
        let _ = base;
        panic!("segment source cannot free a virtual segment");
    }

    /// Allocate a contiguous virtual range of `size` bytes at `align`, with
    /// one writable header page directly below the returned data pointer.
    ///
    /// The default implementation reports large allocations unsupported.
    fn alloc_large(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        let _ = (size, align);
        None
    }

    /// Release a range returned by [`SegmentSource::alloc_large`].
    fn free_large(&mut self, data: *mut u8, size: usize) {
        let _ = (data, size);
        panic!("segment source cannot free a virtual chunk");
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentStats {
    /// Segments currently owning at least one live chunk.
    pub segments: usize,
    /// Of those, segments backed by a virtual mapping.
    pub virtual_segments: usize,
    /// Free 64 KiB data pages across those segments.
    pub free_pages: usize,
    /// Live chunks backed by a virtual mapping.
    pub virtual_chunks: usize,
    /// Requested bytes for live virtual chunks.
    pub virtual_bytes: usize,
    /// Page-rounded bytes mapped for those chunks, including header pages.
    pub virtual_mapped_bytes: usize,
}

pub struct SegmentAllocator<S> {
    source: S,
    segments: *mut SegmentHeader,
    virtual_chunks: usize,
    virtual_bytes: usize,
    virtual_mapped_bytes: usize,
}

// The allocator is protected by the slab's IRQ-safe lock.
unsafe impl<S: Send> Send for SegmentAllocator<S> {}

impl<S> SegmentAllocator<S> {
    pub const fn new(source: S) -> Self {
        Self {
            source,
            segments: ptr::null_mut(),
            virtual_chunks: 0,
            virtual_bytes: 0,
            virtual_mapped_bytes: 0,
        }
    }

    /// Snapshot segment and virtual-chunk usage.
    pub fn stats(&self) -> SegmentStats {
        let mut stats = SegmentStats {
            virtual_chunks: self.virtual_chunks,
            virtual_bytes: self.virtual_bytes,
            virtual_mapped_bytes: self.virtual_mapped_bytes,
            ..SegmentStats::default()
        };
        let mut segment = self.segments;
        while !segment.is_null() {
            stats.segments += 1;
            if unsafe { (*segment).virtual_segment } {
                stats.virtual_segments += 1;
            }
            stats.free_pages += unsafe { (*segment).free_pages };
            segment = unsafe { (*segment).next };
        }
        stats
    }
}

impl<S: SegmentSource> SegmentAllocator<S> {
    fn new_segment(&mut self) -> Option<*mut SegmentHeader> {
        let (base, virtual_segment) = match self.source.alloc_segment() {
            Some(base) => (base, false),
            None => (self.source.alloc_virtual_segment()?, true),
        };
        assert!(
            base as usize % SEGMENT_SIZE == 0,
            "segment source returned an unaligned segment"
        );
        let header = base as *mut SegmentHeader;
        unsafe {
            (*header).next = self.segments;
            (*header).free_pages = DATA_PAGES;
            (*header).virtual_segment = virtual_segment;
            let mut slot = 0;
            while slot < SEGMENT_PAGES {
                let page = &mut (*header).pages[slot];
                page.header.next = ptr::null_mut();
                page.header.data = base.add(slot * PAGE_SIZE);
                page.header.size = PAGE_SIZE;
                page.header.in_use = 0;
                page.header.kind = crate::slab::CHUNK_SEGMENT;
                page.state = if slot == 0 { USED } else { FREE };
                page.slot = slot as u8;
                page.run = 0;
                page.owner = header;
                slot += 1;
            }
        }
        self.segments = header;
        Some(header)
    }

    fn virtual_mapped(size: usize) -> usize {
        let data = (size + VIRTUAL_HEADER_SIZE - 1) & !(VIRTUAL_HEADER_SIZE - 1);
        data + VIRTUAL_HEADER_SIZE
    }

    fn alloc_virtual_chunk(&mut self, size: usize, align: usize) -> Option<Chunk> {
        let data = self.source.alloc_large(size, align)?;
        let addr = data as usize;
        assert!(
            addr % VIRTUAL_HEADER_SIZE == 0 && addr % align == 0,
            "large source returned an unaligned chunk"
        );
        let header = unsafe { data.sub(VIRTUAL_HEADER_SIZE) } as *mut ChunkHeader;
        unsafe {
            header.write(ChunkHeader {
                next: ptr::null_mut(),
                data,
                size,
                in_use: 0,
                kind: CHUNK_VIRTUAL,
            });
        }
        self.virtual_chunks += 1;
        self.virtual_bytes += size;
        self.virtual_mapped_bytes += Self::virtual_mapped(size);
        Some(Chunk { data, header })
    }

    fn find_run(&mut self, run: usize) -> Option<*mut PageMeta> {
        let mut segment = self.segments;
        while !segment.is_null() {
            if unsafe { (*segment).free_pages } >= run {
                let mut slot = 1;
                while slot + run <= SEGMENT_PAGES {
                    let first = unsafe { &(*segment).pages[slot] };
                    if first.state == FREE {
                        let mut i = 0;
                        let mut free = true;
                        while i < run {
                            if unsafe { (*segment).pages[slot + i].state } != FREE {
                                free = false;
                                break;
                            }
                            i += 1;
                        }
                        if free {
                            unsafe {
                                (*segment).free_pages -= run;
                                let mut i = 0;
                                while i < run {
                                    (*segment).pages[slot + i].state = USED;
                                    i += 1;
                                }
                                (*segment).pages[slot].run = run as u8;
                            }
                            return Some(unsafe { &mut (*segment).pages[slot] });
                        }
                    }
                    slot += 1;
                }
            }
            segment = unsafe { (*segment).next };
        }
        if let Some(segment) = self.new_segment() {
            // A fresh segment still needs the bookkeeping for its first run.
            unsafe {
                (*segment).free_pages -= run;
                let mut i = 0;
                while i < run {
                    (*segment).pages[1 + i].state = USED;
                    i += 1;
                }
                (*segment).pages[1].run = run as u8;
            }
            return Some(unsafe { &mut (*segment).pages[1] });
        }
        None
    }
}

impl<S: SegmentSource> Backend for SegmentAllocator<S> {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> Option<Chunk> {
        if size == 0 {
            return None;
        }
        let run = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        if run > DATA_PAGES || align > PAGE_SIZE {
            return self.alloc_virtual_chunk(size, align);
        }
        let page = self.find_run(run)?;
        let data = unsafe { (*page).header.data };
        unsafe {
            (*page).header.size = size;
            (*page).header.in_use = 0;
        }
        Some(Chunk {
            data,
            header: page as *mut PageMeta as *mut ChunkHeader,
        })
    }

    fn free_chunk(&mut self, header: *mut ChunkHeader) {
        assert!(!header.is_null(), "free null segment chunk");
        let kind = unsafe { (*header).kind };
        if kind == CHUNK_VIRTUAL {
            let data = unsafe { (*header).data };
            let size = unsafe { (*header).size };
            self.source.free_large(data, size);
            assert!(self.virtual_chunks > 0 && self.virtual_bytes >= size);
            self.virtual_chunks -= 1;
            self.virtual_bytes -= size;
            self.virtual_mapped_bytes -= Self::virtual_mapped(size);
            return;
        }
        assert_eq!(kind, CHUNK_SEGMENT, "unknown chunk kind");
        let page = header as *mut PageMeta;
        let segment = unsafe { (*page).owner };
        let slot = unsafe { (*page).slot as usize };
        let run = unsafe { (*page).run as usize };
        assert!(run > 0, "segment chunk without a run");
        assert!(slot > 0 && slot + run <= SEGMENT_PAGES);

        unsafe {
            let mut i = 0;
            while i < run {
                (*segment).pages[slot + i].state = FREE;
                (*segment).pages[slot + i].run = 0;
                i += 1;
            }
            (*segment).free_pages += run;
        }

        if unsafe { (*segment).free_pages } == DATA_PAGES {
            let mut prev: *mut SegmentHeader = ptr::null_mut();
            let mut cur = self.segments;
            while !cur.is_null() && cur != segment {
                prev = cur;
                cur = unsafe { (*cur).next };
            }
            assert!(!cur.is_null(), "segment not linked");
            let next = unsafe { (*segment).next };
            if prev.is_null() {
                self.segments = next;
            } else {
                unsafe { (*prev).next = next };
            }
            if unsafe { (*segment).virtual_segment } {
                self.source.free_virtual_segment(segment as *mut u8);
            } else {
                self.source.free_segment(segment as *mut u8);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mock {
        data: Vec<u8>,
        base: usize,
        frees: usize,
    }

    impl Mock {
        fn new() -> Self {
            let mut data = vec![0; 2 * SEGMENT_SIZE];
            let raw = data.as_mut_ptr() as usize;
            let base = (raw + SEGMENT_SIZE - 1) & !(SEGMENT_SIZE - 1);
            Self { data, base, frees: 0 }
        }
    }

    impl SegmentSource for Mock {
        fn alloc_segment(&mut self) -> Option<*mut u8> {
            let _ = &self.data;
            Some(self.base as *mut u8)
        }

        fn free_segment(&mut self, _base: *mut u8) {
            self.frees += 1;
        }
    }

    #[test]
    fn allocates_pages_and_releases_empty_segment() {
        let mut a = SegmentAllocator::new(Mock::new());
        let chunk = a.alloc_chunk(PAGE_SIZE, 64).expect("page");
        assert_eq!(chunk.data as usize % PAGE_SIZE, 0);
        assert_eq!(
            chunk.header as usize % core::mem::align_of::<ChunkHeader>(),
            0
        );
        a.free_chunk(chunk.header);
        assert_eq!(a.source.frees, 1);
    }

    #[test]
    fn fragmented_physical_source_falls_back_to_virtual_segment() {
        struct VirtualSegments {
            data: Vec<u8>,
            base: usize,
            virtual_frees: usize,
        }

        impl VirtualSegments {
            fn new() -> Self {
                let mut data = vec![0; SEGMENT_SIZE + SEGMENT_SIZE];
                let raw = data.as_mut_ptr() as usize;
                let base = (raw + SEGMENT_SIZE - 1) & !(SEGMENT_SIZE - 1);
                Self {
                    data,
                    base,
                    virtual_frees: 0,
                }
            }
        }

        impl SegmentSource for VirtualSegments {
            fn alloc_segment(&mut self) -> Option<*mut u8> {
                None
            }

            fn free_segment(&mut self, _base: *mut u8) {
                panic!("physical segment must not be freed");
            }

            fn alloc_virtual_segment(&mut self) -> Option<*mut u8> {
                let _ = &self.data;
                Some(self.base as *mut u8)
            }

            fn free_virtual_segment(&mut self, base: *mut u8) {
                assert_eq!(base as usize, self.base);
                self.virtual_frees += 1;
            }
        }

        let mut a = SegmentAllocator::new(VirtualSegments::new());
        let chunk = a.alloc_chunk(PAGE_SIZE, 64).expect("virtual segment chunk");
        assert_eq!(a.stats().segments, 1);
        assert_eq!(a.stats().virtual_segments, 1);
        assert_eq!(chunk.data as usize, a.source.base + PAGE_SIZE);
        a.free_chunk(chunk.header);
        assert_eq!(a.stats().segments, 0);
        assert_eq!(a.stats().virtual_segments, 0);
        assert_eq!(a.source.virtual_frees, 1);
    }

    #[test]
    fn oversized_chunks_use_virtual_source() {
        struct VirtualMock {
            data: Vec<u8>,
            base: usize,
            freed: Vec<(usize, usize)>,
        }

        impl VirtualMock {
            fn new() -> Self {
                let size = DATA_PAGES * PAGE_SIZE + 4 * PAGE_SIZE;
                let mut data = vec![0; size];
                let raw = data.as_mut_ptr() as usize;
                let base = (raw + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
                Self {
                    data,
                    base,
                    freed: Vec::new(),
                }
            }
        }

        impl SegmentSource for VirtualMock {
            fn alloc_segment(&mut self) -> Option<*mut u8> {
                None
            }

            fn free_segment(&mut self, _base: *mut u8) {
                panic!("oversized chunk must not use a segment");
            }

            fn alloc_large(&mut self, size: usize, align: usize) -> Option<*mut u8> {
                let _ = &self.data;
                let data = (self.base + PAGE_SIZE + align - 1) & !(align - 1);
                assert!(data + size <= self.data.as_ptr() as usize + self.data.len());
                Some(data as *mut u8)
            }

            fn free_large(&mut self, data: *mut u8, size: usize) {
                self.freed.push((data as usize, size));
            }
        }

        let mut a = SegmentAllocator::new(VirtualMock::new());
        let size = DATA_PAGES * PAGE_SIZE + 1;
        let chunk = a.alloc_chunk(size, 64).expect("virtual chunk");
        assert_eq!(
            chunk.header as usize + VIRTUAL_HEADER_SIZE,
            chunk.data as usize,
            "virtual chunk header page"
        );
        assert_eq!(unsafe { (*chunk.header).kind }, CHUNK_VIRTUAL);
        assert_eq!(unsafe { (*chunk.header).size }, size);
        assert_eq!(a.stats().virtual_chunks, 1);
        assert_eq!(a.stats().virtual_bytes, size);
        assert_eq!(
            a.stats().virtual_mapped_bytes,
            VIRTUAL_HEADER_SIZE + VIRTUAL_HEADER_SIZE
                * ((size + VIRTUAL_HEADER_SIZE - 1) / VIRTUAL_HEADER_SIZE)
        );
        unsafe {
            chunk.data.write(0x5a);
            chunk.data.add(size - 1).write(0xa5);
        }
        a.free_chunk(chunk.header);
        assert_eq!(a.source.freed, [(chunk.data as usize, size)]);
        assert_eq!(a.stats().virtual_chunks, 0);
        assert_eq!(a.stats().virtual_bytes, 0);
        assert_eq!(a.stats().virtual_mapped_bytes, 0);
    }

    #[test]
    fn random_chunks_match_source_model() {
        struct MultiMock {
            data: Vec<u8>,
            base: usize,
            used: [bool; 4],
            frees: usize,
        }

        impl MultiMock {
            fn new() -> Self {
                let mut data = vec![0; 5 * SEGMENT_SIZE];
                let raw = data.as_mut_ptr() as usize;
                let base = (raw + SEGMENT_SIZE - 1) & !(SEGMENT_SIZE - 1);
                Self {
                    data,
                    base,
                    used: [false; 4],
                    frees: 0,
                }
            }
        }

        impl SegmentSource for MultiMock {
            fn alloc_segment(&mut self) -> Option<*mut u8> {
                let _ = &self.data;
                let mut i = 0;
                while i < self.used.len() {
                    if !self.used[i] {
                        self.used[i] = true;
                        return Some((self.base + i * SEGMENT_SIZE) as *mut u8);
                    }
                    i += 1;
                }
                None
            }

            fn free_segment(&mut self, base: *mut u8) {
                let index = (base as usize - self.base) / SEGMENT_SIZE;
                assert!(self.used[index]);
                self.used[index] = false;
                self.frees += 1;
            }
        }

        let mut a = SegmentAllocator::new(MultiMock::new());
        let mut chunks: Vec<(*mut ChunkHeader, usize)> = Vec::new();
        let mut seed = 0x0bad_f00d_dead_beefu64;
        let mut op = 0;
        while op < 300 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            if seed & 1 == 0 || chunks.is_empty() {
                let run = 1 + ((seed >> 8) as usize % DATA_PAGES);
                if let Some(chunk) = a.alloc_chunk(run * PAGE_SIZE, 64) {
                    let start = chunk.data as usize;
                    let end = start + run * PAGE_SIZE;
                    for (header, old_run) in &chunks {
                        let old_data = unsafe { (**header).data } as usize;
                        let old_end = old_data + *old_run * PAGE_SIZE;
                        assert!(end <= old_data || start >= old_end, "overlapping segment run");
                    }
                    chunks.push((chunk.header, run));
                }
            } else {
                let index = (seed as usize) % chunks.len();
                let (header, run) = chunks.swap_remove(index);
                let _ = run;
                a.free_chunk(header);
            }
            op += 1;
        }
        while let Some((header, _run)) = chunks.pop() {
            a.free_chunk(header);
        }
        assert!(a.source.used.iter().all(|used| !used));
        assert!(a.source.frees > 0);
    }

    #[test]
    fn rejects_multi_segment_run() {
        let mut a = SegmentAllocator::new(Mock::new());
        assert!(a.alloc_chunk(DATA_PAGES * PAGE_SIZE + 1, 64).is_none());
    }
}
