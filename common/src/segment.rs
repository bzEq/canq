//! 2 MiB page segments for the kernel slab.
//!
//! A segment starts with a metadata page followed by 31 data pages of 64 KiB.
//! Chunk headers live in the metadata page, so the data pages are exactly the
//! slab chunk size and can be returned to the buddy allocator as whole
//! segments when every data page is free.

use core::mem::size_of;
use core::ptr;

use crate::slab::{Backend, Chunk, ChunkHeader};

pub const PAGE_SIZE: usize = 64 * 1024;
pub const SEGMENT_SIZE: usize = 2 * 1024 * 1024;
pub const SEGMENT_PAGES: usize = SEGMENT_SIZE / PAGE_SIZE;
pub const DATA_PAGES: usize = SEGMENT_PAGES - 1;

const FREE: u8 = 0;
const USED: u8 = 1;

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
    pages: [PageMeta; SEGMENT_PAGES],
}

const _: () = assert!(size_of::<SegmentHeader>() <= PAGE_SIZE);

pub trait SegmentSource {
    /// Allocate one 2 MiB, 2 MiB-aligned segment.
    fn alloc_segment(&mut self) -> Option<*mut u8>;
    /// Release a segment returned by [`SegmentSource::alloc_segment`].
    fn free_segment(&mut self, base: *mut u8);
}

pub struct SegmentAllocator<S> {
    source: S,
    segments: *mut SegmentHeader,
}

// The allocator is protected by the slab's IRQ-safe lock.
unsafe impl<S: Send> Send for SegmentAllocator<S> {}

impl<S> SegmentAllocator<S> {
    pub const fn new(source: S) -> Self {
        Self {
            source,
            segments: ptr::null_mut(),
        }
    }
}

impl<S: SegmentSource> SegmentAllocator<S> {
    fn new_segment(&mut self) -> Option<*mut SegmentHeader> {
        let base = self.source.alloc_segment()?;
        assert!(
            base as usize % SEGMENT_SIZE == 0,
            "segment source returned an unaligned segment"
        );
        let header = base as *mut SegmentHeader;
        unsafe {
            (*header).next = self.segments;
            (*header).free_pages = DATA_PAGES;
            let mut slot = 0;
            while slot < SEGMENT_PAGES {
                let page = &mut (*header).pages[slot];
                page.header.next = ptr::null_mut();
                page.header.data = base.add(slot * PAGE_SIZE);
                page.header.size = PAGE_SIZE;
                page.header.in_use = 0;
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
        if align > PAGE_SIZE || size == 0 {
            return None;
        }
        let run = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        if run == 0 || run > DATA_PAGES {
            return None;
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
            self.source.free_segment(segment as *mut u8);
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
        assert_eq!(chunk.header as usize % size_of::<ChunkHeader>(), 0);
        a.free_chunk(chunk.header);
        assert_eq!(a.source.frees, 1);
    }

    #[test]
    fn rejects_multi_segment_run() {
        let mut a = SegmentAllocator::new(Mock::new());
        assert!(a.alloc_chunk(DATA_PAGES * PAGE_SIZE + 1, 64).is_none());
    }
}
