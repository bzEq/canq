//! Fixed-capacity virtual-address range allocator.
//!
//! VMALLOC windows are small and page-granular, so a sorted free list with
//! coalescing is enough: allocation is first-fit from the list, then a bump
//! cursor for untouched space.  The range array is fixed so the allocator
//! never depends on the kernel heap from inside the heap itself.
//!
//! `alloc_prefix` reserves one extra page below an aligned data pointer; the
//! VMALLOC users keep chunk metadata in that page.

pub const VA_PAGE: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaRange {
    pub start: usize,
    pub pages: usize,
}

impl VaRange {
    pub const EMPTY: Self = Self { start: 0, pages: 0 };

    pub fn end(self) -> Option<usize> {
        self.start.checked_add(self.pages.checked_mul(VA_PAGE)?)
    }
}

pub struct VaSpace<const BASE: usize, const END: usize, const N: usize> {
    free: [VaRange; N],
    free_len: usize,
    next: usize,
    lost_pages: usize,
}

impl<const BASE: usize, const END: usize, const N: usize> VaSpace<BASE, END, N> {
    pub const fn new() -> Self {
        Self::new_at(BASE)
    }

    pub const fn new_at(next: usize) -> Self {
        Self {
            free: [VaRange::EMPTY; N],
            free_len: 0,
            next,
            lost_pages: 0,
        }
    }

    pub fn free_pages(&self) -> usize {
        let mut pages = self.next.saturating_sub(BASE) / VA_PAGE;
        pages = (END - BASE) / VA_PAGE - pages;
        let mut i = 0;
        while i < self.free_len {
            pages += self.free[i].pages;
            i += 1;
        }
        pages.saturating_sub(self.lost_pages)
    }

    pub fn lost_pages(&self) -> usize {
        self.lost_pages
    }

    pub fn free_ranges(&self) -> usize {
        self.free_len
    }

    fn add_free_pages(&mut self, start: usize, pages: usize) -> bool {
        if pages == 0 {
            return true;
        }
        if start < BASE || start.checked_add(pages * VA_PAGE).is_none_or(|end| end > END) {
            self.lost_pages += pages;
            return false;
        }
        let mut pos = 0;
        while pos < self.free_len && self.free[pos].start < start {
            pos += 1;
        }

        if pos > 0 {
            let prev = self.free[pos - 1];
            if let Some(end) = prev.end() {
                if end > start {
                    self.lost_pages += pages;
                    return false;
                }
            }
        }

        let mut new_start = start;
        if pos > 0 {
            if let Some(end) = self.free[pos - 1].end() {
                if end == start {
                    pos -= 1;
                    new_start = self.free[pos].start;
                    self.remove_at(pos);
                }
            }
        }

        let mut new_pages = pages + (start - new_start) / VA_PAGE;
        if pos < self.free_len {
            let next = self.free[pos];
            let end = new_start + new_pages * VA_PAGE;
            if end > next.start {
                self.lost_pages += pages;
                return false;
            }
            if end == next.start {
                new_pages += next.pages;
                self.remove_at(pos);
            }
        }

        if self.free_len == N {
            self.lost_pages += pages;
            return false;
        }
        let mut i = self.free_len;
        while i > pos {
            self.free[i] = self.free[i - 1];
            i -= 1;
        }
        self.free[pos] = VaRange {
            start: new_start,
            pages: new_pages,
        };
        self.free_len += 1;
        true
    }

    fn remove_at(&mut self, index: usize) {
        let mut i = index;
        while i + 1 < self.free_len {
            self.free[i] = self.free[i + 1];
            i += 1;
        }
        self.free_len -= 1;
    }

    fn align_up(value: usize, align: usize) -> Option<usize> {
        value.checked_add(align - 1).map(|v| v & !(align - 1))
    }

    fn take_range(&mut self, index: usize, start: usize, end: usize) -> usize {
        let range = self.free[index];
        let range_end = range.end().expect("VA range overflow");
        self.remove_at(index);
        if start > range.start {
            self.add_free_pages(range.start, (start - range.start) / VA_PAGE);
        }
        if end < range_end {
            self.add_free_pages(end, (range_end - end) / VA_PAGE);
        }
        start
    }

    /// Allocate `pages` pages at `align` bytes and return the page-aligned
    /// start.
    pub fn alloc(&mut self, pages: usize, align: usize) -> Option<usize> {
        if pages == 0 || !align.is_power_of_two() || align < VA_PAGE {
            return None;
        }
        let size = pages.checked_mul(VA_PAGE)?;
        let mut i = 0;
        while i < self.free_len {
            let range = self.free[i];
            let range_end = range.end()?;
            let start = Self::align_up(range.start, align)?;
            let end = start.checked_add(size)?;
            if end <= range_end {
                // A split needs at most two replacement ranges and we just
                // freed one slot, so this always fits.
                return Some(self.take_range(i, start, end));
            }
            i += 1;
        }

        let old_next = self.next;
        let start = Self::align_up(self.next, align)?;
        let end = start.checked_add(size)?;
        if end > END {
            return None;
        }
        self.next = end;
        if start > old_next {
            self.add_free_pages(old_next, (start - old_next) / VA_PAGE);
        }
        Some(start)
    }

    /// Allocate `data_pages` pages plus one header page directly below an
    /// aligned data pointer.  Returns the header page start.
    pub fn alloc_prefix(&mut self, data_pages: usize, align: usize) -> Option<usize> {
        if data_pages == 0 || !align.is_power_of_two() || align < VA_PAGE {
            return None;
        }
        let pages = data_pages.checked_add(1)?;
        let size = pages.checked_mul(VA_PAGE)?;
        let mut i = 0;
        while i < self.free_len {
            let range = self.free[i];
            let range_end = range.end()?;
            let data = Self::align_up(range.start.checked_add(VA_PAGE)?, align)?;
            let header = data.checked_sub(VA_PAGE)?;
            let end = header.checked_add(size)?;
            if header >= range.start && end <= range_end {
                return Some(self.take_range(i, header, end));
            }
            i += 1;
        }

        let old_next = self.next;
        let data = Self::align_up(self.next.checked_add(VA_PAGE)?, align)?;
        let header = data.checked_sub(VA_PAGE)?;
        let end = header.checked_add(size)?;
        if end > END {
            return None;
        }
        self.next = end;
        if header > old_next {
            self.add_free_pages(old_next, (header - old_next) / VA_PAGE);
        }
        Some(header)
    }

    /// Return a range to the free list, coalescing with neighbours.
    pub fn free(&mut self, start: usize, pages: usize) -> bool {
        self.add_free_pages(start, pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x1000_0000;
    const END: usize = BASE + 256 * VA_PAGE;
    type Space = VaSpace<BASE, END, 16>;

    #[test]
    fn alloc_and_free_coalesce() {
        let mut s = Space::new();
        let a = s.alloc(4, VA_PAGE).unwrap();
        let b = s.alloc(2, VA_PAGE).unwrap();
        assert_eq!(a, BASE);
        assert_eq!(b, BASE + 4 * VA_PAGE);
        assert_eq!(s.free_pages(), (256 - 6) as usize);
        assert!(s.free(a, 4));
        assert!(s.free(b, 2));
        assert_eq!(s.free_ranges(), 1);
        assert_eq!(s.alloc(6, VA_PAGE), Some(BASE));
        assert_eq!(s.free_pages(), (256 - 6) as usize);
    }

    #[test]
    fn aligned_prefix_keeps_header_below_data() {
        let mut s = Space::new();
        let header = s.alloc_prefix(2, 64 * 1024).unwrap();
        let data = header + VA_PAGE;
        assert_eq!(data % (64 * 1024), 0);
        assert!(data - VA_PAGE >= BASE);
        assert!(s.free(header, 3));
        assert_eq!(s.alloc_prefix(2, 64 * 1024), Some(header));
    }

    #[test]
    fn reuses_freed_lower_range_before_bump() {
        let mut s = Space::new();
        let a = s.alloc(1, VA_PAGE).unwrap();
        let _b = s.alloc(1, VA_PAGE).unwrap();
        assert!(s.free(a, 1));
        assert_eq!(s.alloc(1, VA_PAGE), Some(a));
    }

    #[test]
    fn rejects_out_of_range_and_zero() {
        let mut s = Space::new();
        assert!(s.alloc(0, VA_PAGE).is_none());
        assert!(s.alloc(257, VA_PAGE).is_none());
        assert!(!s.free(BASE - VA_PAGE, 1));
        assert_eq!(s.lost_pages(), 1);
    }

    #[test]
    fn large_window_churn_returns_to_baseline() {
        const PAGES: usize = 1024 * 1024 * 1024 / VA_PAGE;
        type Big = VaSpace<0x8000_0000, { 0x8000_0000 + PAGES * VA_PAGE }, 256>;
        let mut s = Big::new();
        let mut i = 0;
        while i < 4096 {
            let header = s.alloc_prefix(512, VA_PAGE).expect("churn allocation");
            assert!(s.free(header, 513));
            i += 1;
        }
        assert_eq!(s.free_pages(), PAGES);
        assert_eq!(s.free_ranges(), 1);
        assert_eq!(s.lost_pages(), 0);
    }

    #[test]
    fn repeated_prefix_cycle_returns_to_baseline() {
        const PAGES: usize = 1024 * 1024 * 1024 / VA_PAGE;
        type Big = VaSpace<0x4000_0000, { 0x4000_0000 + PAGES * VA_PAGE }, 256>;
        let mut s = Big::new();
        let mut i = 0;
        while i < 8 {
            let header = s.alloc_prefix(497, VA_PAGE).expect("prefix allocation");
            assert!(s.free(header, 498));
            i += 1;
        }
        assert_eq!(s.free_pages(), PAGES);
        assert_eq!(s.free_ranges(), 1);
        assert_eq!(s.lost_pages(), 0);
    }

    #[test]
    fn random_ranges_do_not_overlap() {
        const PAGES: usize = 128;
        type Small = VaSpace<0x2000_0000, { 0x2000_0000 + PAGES * VA_PAGE }, 32>;
        let mut s = Small::new();
        let mut used = [false; PAGES];
        let mut live: [Option<(usize, usize)>; 32] = [None; 32];
        let mut seed = 0x1234_5678u64;
        let mut op = 0;
        while op < 1000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let slot = (seed as usize) % live.len();
            if live[slot].is_none() {
                let pages = 1 + ((seed >> 8) as usize % 8);
                let align = [VA_PAGE, 2 * VA_PAGE, 4 * VA_PAGE]
                    [((seed >> 16) as usize) % 3];
                if let Some(start) = s.alloc(pages, align) {
                    let first = (start - 0x2000_0000) / VA_PAGE;
                    let mut i = 0;
                    while i < pages {
                        assert!(!used[first + i], "VA ranges overlap");
                        used[first + i] = true;
                        i += 1;
                    }
                    live[slot] = Some((start, pages));
                }
            } else if let Some((start, pages)) = live[slot].take() {
                let first = (start - 0x2000_0000) / VA_PAGE;
                let mut i = 0;
                while i < pages {
                    used[first + i] = false;
                    i += 1;
                }
                assert!(s.free(start, pages));
            }
            op += 1;
        }
        for entry in live {
            if let Some((start, pages)) = entry {
                assert!(s.free(start, pages));
            }
        }
        assert_eq!(s.lost_pages(), 0);
        assert_eq!(s.free_pages(), PAGES);
    }
}
