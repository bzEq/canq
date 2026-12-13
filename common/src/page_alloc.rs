//! Page-backed chunks for the kernel slab.
//!
//! `PageSource` supplies physically contiguous, page-aligned runs that the
//! kernel can access directly (identity map on RISC-V, HHDM on x86).
//! `PageBackend` adapts those runs to [`crate::slab::Backend`].  Requests
//! with alignment above one page reserve an extra alignment window and keep
//! a hidden header before the returned pointer, so the complete run can be
//! released later; smaller alignments use the page-aligned base directly.

use core::mem::size_of;

use crate::slab::Backend;

pub const PAGE_SIZE: usize = 4096;

pub trait PageSource {
    /// Allocate `pages` contiguous, page-aligned pages.
    fn alloc_pages(&mut self, pages: usize) -> Option<*mut u8>;
    /// Release a run returned by [`PageSource::alloc_pages`].
    fn free_pages(&mut self, ptr: *mut u8, pages: usize);
}

// Kept immediately before the returned pointer when over-alignment forces
// the usable address away from the start of the run.
#[repr(C)]
struct AlignedHeader {
    base: *mut u8,
    pages: usize,
}

pub struct PageBackend<S> {
    source: S,
}

impl<S> PageBackend<S> {
    pub const fn new(source: S) -> Self {
        Self { source }
    }
}

fn align_up(value: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (value + align - 1) & !(align - 1)
}

fn pages_for(size: usize) -> usize {
    (size + PAGE_SIZE - 1) / PAGE_SIZE
}

impl<S: PageSource> Backend for PageBackend<S> {
    fn alloc_chunk(&mut self, size: usize, align: usize) -> *mut u8 {
        let size = size.max(1);
        assert!(align.is_power_of_two(), "page chunk alignment");
        if align <= PAGE_SIZE {
            let ptr = self.source.alloc_pages(pages_for(size));
            if let Some(ptr) = ptr {
                debug_assert_eq!(ptr as usize % PAGE_SIZE, 0, "page source alignment");
            }
            return ptr.unwrap_or(core::ptr::null_mut());
        }

        let header = size_of::<AlignedHeader>();
        let total = size
            .checked_add(align)
            .and_then(|value| value.checked_add(header))
            .expect("page chunk size overflow");
        let pages = pages_for(total);
        let Some(base) = self.source.alloc_pages(pages) else {
            return core::ptr::null_mut();
        };
        debug_assert_eq!(base as usize % PAGE_SIZE, 0, "page source alignment");

        let ptr = align_up(base as usize + header, align) as *mut u8;
        let hidden = unsafe { ptr.sub(header) as *mut AlignedHeader };
        unsafe {
            (*hidden).base = base;
            (*hidden).pages = pages;
        }
        debug_assert!(
            ptr as usize + size <= base as usize + pages * PAGE_SIZE,
            "aligned page chunk does not fit"
        );
        ptr
    }

    fn free_chunk(&mut self, ptr: *mut u8, size: usize, align: usize) {
        assert!(!ptr.is_null(), "free null page chunk");
        let size = size.max(1);
        if align <= PAGE_SIZE {
            self.source.free_pages(ptr, pages_for(size));
            return;
        }

        let hidden = unsafe { ptr.sub(size_of::<AlignedHeader>()) as *const AlignedHeader };
        let base = unsafe { (*hidden).base };
        let pages = unsafe { (*hidden).pages };
        self.source.free_pages(base, pages);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(4096))]
    struct Arena([u8; 64 * 1024]);

    struct Mock {
        arena: Arena,
        used: usize,
        frees: usize,
        last_pages: usize,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                arena: Arena([0; 64 * 1024]),
                used: 0,
                frees: 0,
                last_pages: 0,
            }
        }
    }

    impl PageSource for Mock {
        fn alloc_pages(&mut self, pages: usize) -> Option<*mut u8> {
            let start = self.used;
            let end = start + pages * PAGE_SIZE;
            if end > self.arena.0.len() {
                return None;
            }
            self.used = end;
            Some(unsafe { self.arena.0.as_mut_ptr().add(start) })
        }

        fn free_pages(&mut self, _ptr: *mut u8, pages: usize) {
            self.frees += 1;
            self.last_pages = pages;
        }
    }

    #[test]
    fn page_aligned_request_uses_source_directly() {
        let mut backend = PageBackend::new(Mock::new());
        let ptr = backend.alloc_chunk(100, 8);
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % PAGE_SIZE, 0);
        backend.free_chunk(ptr, 100, 8);
        assert_eq!(backend.source.frees, 1);
        assert_eq!(backend.source.last_pages, 1);
    }

    #[test]
    fn over_aligned_request_returns_aligned_pointer_and_frees_base() {
        let mut backend = PageBackend::new(Mock::new());
        let ptr = backend.alloc_chunk(128, 8192);
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % 8192, 0);
        let hidden = unsafe { ptr.sub(size_of::<AlignedHeader>()) as *const AlignedHeader };
        let base = unsafe { (*hidden).base };
        let pages = unsafe { (*hidden).pages };
        assert_eq!(base as usize % PAGE_SIZE, 0);
        assert_eq!(pages, 3); // 128 bytes + 8192 alignment + 16-byte header
        backend.free_chunk(ptr, 128, 8192);
        assert_eq!(backend.source.frees, 1);
        assert_eq!(backend.source.last_pages, 3);
    }

    #[test]
    fn exhaustion_returns_null() {
        let mut backend = PageBackend::new(Mock::new());
        assert!(!backend.alloc_chunk(64 * 1024, 64).is_null());
        assert!(backend.alloc_chunk(1, 64).is_null());
    }
}
