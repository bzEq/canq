//! Sorted virtual-memory-area table shared by both kernels.
//!
//! The table stores page-aligned, non-overlapping regions in address order.
//! Adjacent regions with the same protection are coalesced on insert; a
//! range removal splits boundary regions as needed.  Storage uses `Cell` so
//! the RISC-V address spaces can update the table through `&self` while
//! holding their mm lock, matching the existing kernel locking model.
//!
//! The region representation is supplied by each architecture.  RISC-V
//! stores page counts and its `PteFlags`, x86_64 stores byte bounds and
//! `PROT_*` bits; both expose only start/end and a same-kind test here.

use core::cell::Cell;

/// One sorted VMA entry.
pub trait Region: Copy {
    /// Empty entry used to initialize the backing array.
    const EMPTY: Self;

    fn start(&self) -> usize;
    fn end(&self) -> usize;

    /// Copy this region's protection onto a new address range.
    fn with_range(&self, start: usize, end: usize) -> Self;

    /// Whether both regions can be merged without changing permissions.
    fn same_kind(&self, other: &Self) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmaError {
    AddressInUse,
    NoSpace,
}

/// Fixed-capacity VMA table.  `N` bounds both entries and the temporary
/// scratch space needed by [`Self::remove_range`].
pub struct VmaTable<R: Region, const N: usize> {
    entries: [Cell<R>; N],
    len: Cell<usize>,
}

impl<R: Region, const N: usize> VmaTable<R, N> {
    pub const fn new() -> Self {
        Self {
            entries: [const { Cell::new(R::EMPTY) }; N],
            len: Cell::new(0),
        }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len.get()
    }

    #[inline]
    pub fn get(&self, index: usize) -> R {
        self.entries[index].get()
    }

    /// Find the region containing `va`.
    pub fn find(&self, va: usize) -> Option<R> {
        let len = self.len.get();
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if va >= region.start() && va < region.end() {
                return Some(region);
            }
            if region.start() > va {
                break;
            }
            i += 1;
        }
        None
    }

    /// True when any region overlaps `[start, end)`.
    pub fn overlaps_range(&self, start: usize, end: usize) -> bool {
        let len = self.len.get();
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if region.end() > start && region.start() < end {
                return true;
            }
            if region.start() >= end {
                break;
            }
            i += 1;
        }
        false
    }

    /// Replace one entry in place without changing its address range.
    pub fn replace(&self, index: usize, region: R) {
        assert!(index < self.len.get(), "VMA index out of range");
        self.entries[index].set(region);
    }

    /// Remove one entry, shifting later entries down.
    pub fn remove_index(&self, index: usize) -> R {
        let len = self.len.get();
        assert!(index < len, "VMA index out of range");
        let removed = self.entries[index].get();
        let mut i = index;
        while i + 1 < len {
            self.entries[i].set(self.entries[i + 1].get());
            i += 1;
        }
        self.len.set(len - 1);
        removed
    }

    /// True when every page in `[start, end)` is covered by a region.
    pub fn contains_range(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        let len = self.len.get();
        let mut cursor = start;
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if region.end() <= start {
                i += 1;
                continue;
            }
            if region.start() > cursor {
                return false;
            }
            if region.end() > cursor {
                cursor = region.end();
                if cursor >= end {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// First-fit gap of `size` bytes inside `[base, limit)`.
    pub fn find_gap(&self, base: usize, limit: usize, size: usize) -> Option<usize> {
        if size == 0 {
            return None;
        }
        let len = self.len.get();
        let mut cursor = base;
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if region.end() <= base {
                i += 1;
                continue;
            }
            if region.start() >= limit {
                break;
            }
            if region.start() > cursor && region.start() - cursor >= size {
                return Some(cursor);
            }
            if region.end() > cursor {
                cursor = region.end();
            }
            i += 1;
        }
        if cursor.checked_add(size).is_some_and(|end| end <= limit) {
            Some(cursor)
        } else {
            None
        }
    }

    /// Insert a region, coalescing with equal-protection neighbours.
    pub fn insert(&self, region: R) -> Result<(), VmaError> {
        let start = region.start();
        let end = region.end();
        assert!(start < end, "empty VMA");

        let len = self.len.get();
        assert!(len <= N, "VMA table overflow");

        let mut pos = 0;
        while pos < len && self.entries[pos].get().start() < start {
            pos += 1;
        }
        if pos > 0 && self.entries[pos - 1].get().end() > start {
            return Err(VmaError::AddressInUse);
        }
        if pos < len && end > self.entries[pos].get().start() {
            return Err(VmaError::AddressInUse);
        }

        // Extend the previous region, optionally swallowing the next one too.
        if pos > 0 {
            let mut prev = self.entries[pos - 1].get();
            if prev.end() == start && prev.same_kind(&region) {
                prev = prev.with_range(prev.start(), end);
                if pos < len {
                    let next = self.entries[pos].get();
                    if end == next.start() && prev.same_kind(&next) {
                        prev = prev.with_range(prev.start(), next.end());
                        let mut j = pos;
                        while j + 1 < len {
                            self.entries[j].set(self.entries[j + 1].get());
                            j += 1;
                        }
                        self.entries[pos - 1].set(prev);
                        self.len.set(len - 1);
                        return Ok(());
                    }
                }
                self.entries[pos - 1].set(prev);
                return Ok(());
            }
        }

        // Extend the next region backwards.
        if pos < len {
            let next = self.entries[pos].get();
            if end == next.start() && next.same_kind(&region) {
                self.entries[pos].set(next.with_range(start, next.end()));
                return Ok(());
            }
        }

        if len == N {
            return Err(VmaError::NoSpace);
        }
        let mut j = len;
        while j > pos {
            self.entries[j].set(self.entries[j - 1].get());
            j -= 1;
        }
        self.entries[pos].set(region);
        self.len.set(len + 1);
        Ok(())
    }

    /// Number of regions left after removing `[start, end)`.
    pub fn remove_len(&self, start: usize, end: usize) -> usize {
        let len = self.len.get();
        let mut count = 0;
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if region.end() <= start || region.start() >= end {
                count += 1;
            } else {
                if region.start() < start {
                    count += 1;
                }
                if region.end() > end {
                    count += 1;
                }
            }
            i += 1;
        }
        count
    }

    /// Remove `[start, end)` from every overlapping region, splitting
    /// boundary regions.  `scratch` must hold at least the resulting count.
    pub fn remove_range(
        &self,
        start: usize,
        end: usize,
        scratch: &[Cell<R>],
    ) -> Result<usize, VmaError> {
        assert!(start < end, "empty VMA range");
        let new_len = self.remove_len(start, end);
        if new_len > N || new_len > scratch.len() {
            return Err(VmaError::NoSpace);
        }

        let len = self.len.get();
        let mut n = 0;
        let mut i = 0;
        while i < len {
            let region = self.entries[i].get();
            if region.end() <= start || region.start() >= end {
                scratch[n].set(region);
                n += 1;
            } else {
                if region.start() < start {
                    scratch[n].set(region.with_range(region.start(), start));
                    n += 1;
                }
                if region.end() > end {
                    scratch[n].set(region.with_range(end, region.end()));
                    n += 1;
                }
            }
            i += 1;
        }
        assert_eq!(n, new_len, "VMA removal count changed");

        i = 0;
        while i < n {
            self.entries[i].set(scratch[i].get());
            i += 1;
        }
        self.len.set(n);
        Ok(n)
    }

    /// Drop every entry.
    pub fn clear(&self) {
        self.len.set(0);
    }

    /// Copy every entry from `src`, replacing this table's contents.
    pub fn copy_from(&self, src: &Self) {
        let len = src.len();
        assert!(len <= N);
        let mut i = 0;
        while i < len {
            self.entries[i].set(src.entries[i].get());
            i += 1;
        }
        self.len.set(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestRegion {
        start: usize,
        end: usize,
        kind: u8,
    }

    impl Region for TestRegion {
        const EMPTY: Self = Self {
            start: 0,
            end: 0,
            kind: 0,
        };

        fn start(&self) -> usize {
            self.start
        }

        fn end(&self) -> usize {
            self.end
        }

        fn with_range(&self, start: usize, end: usize) -> Self {
            Self {
                start,
                end,
                kind: self.kind,
            }
        }

        fn same_kind(&self, other: &Self) -> bool {
            self.kind == other.kind
        }
    }

    const fn r(start: usize, end: usize, kind: u8) -> TestRegion {
        TestRegion { start, end, kind }
    }

    fn table(regions: &[TestRegion]) -> VmaTable<TestRegion, 8> {
        let table = VmaTable::new();
        for region in regions {
            table.insert(*region).unwrap();
        }
        table
    }

    fn entries(table: &VmaTable<TestRegion, 8>) -> [Option<TestRegion>; 8] {
        let mut out = [None; 8];
        for (index, slot) in out.iter_mut().enumerate().take(table.len()) {
            *slot = Some(table.get(index));
        }
        out
    }

    #[test]
    fn find_and_contains() {
        let t = table(&[r(0x1000, 0x3000, 1), r(0x5000, 0x6000, 2)]);
        assert_eq!(t.find(0x1000), Some(r(0x1000, 0x3000, 1)));
        assert_eq!(t.find(0x2fff), Some(r(0x1000, 0x3000, 1)));
        assert_eq!(t.find(0x3000), None);
        assert!(t.contains_range(0x1000, 0x3000));
        assert!(!t.contains_range(0x1000, 0x3001));
        assert!(t.contains_range(0x1000, 0x2000));
    }

    #[test]
    fn insert_coalesces_neighbours() {
        let t = table(&[r(0x1000, 0x3000, 1)]);
        t.insert(r(0x3000, 0x4000, 1)).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x1000, 0x4000, 1));

        let t = table(&[r(0x3000, 0x4000, 1)]);
        t.insert(r(0x1000, 0x3000, 1)).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x1000, 0x4000, 1));

        let t = table(&[r(0x1000, 0x2000, 1), r(0x3000, 0x4000, 1)]);
        t.insert(r(0x2000, 0x3000, 1)).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x1000, 0x4000, 1));
    }

    #[test]
    fn insert_preserves_different_kind() {
        let t = table(&[r(0x1000, 0x2000, 1)]);
        t.insert(r(0x2000, 0x3000, 2)).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(entries(&t)[..2], [Some(r(0x1000, 0x2000, 1)), Some(r(0x2000, 0x3000, 2))]);
    }

    #[test]
    fn overlap_rejected() {
        let t = table(&[r(0x1000, 0x3000, 1)]);
        assert_eq!(t.insert(r(0x2000, 0x4000, 1)), Err(VmaError::AddressInUse));
        assert_eq!(t.insert(r(0x0, 0x1000, 1)), Ok(()));
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x0, 0x3000, 1));
    }

    #[test]
    fn remove_splits_boundary_regions() {
        let t = table(&[r(0x1000, 0x5000, 1)]);
        let scratch = [const { Cell::new(TestRegion::EMPTY) }; 8];
        assert_eq!(t.remove_range(0x2000, 0x4000, &scratch), Ok(2));
        assert_eq!(t.len(), 2);
        assert_eq!(t.get(0), r(0x1000, 0x2000, 1));
        assert_eq!(t.get(1), r(0x4000, 0x5000, 1));
    }

    #[test]
    fn remove_whole_and_partial_regions() {
        let t = table(&[r(0x1000, 0x3000, 1), r(0x3000, 0x5000, 2)]);
        let scratch = [const { Cell::new(TestRegion::EMPTY) }; 8];
        assert_eq!(t.remove_range(0x1000, 0x4000, &scratch), Ok(1));
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x4000, 0x5000, 2));
    }

    #[test]
    fn find_gap_first_fit() {
        let t = table(&[r(0x1000, 0x3000, 1)]);
        assert_eq!(t.find_gap(0x1000, 0x9000, 0x1000), Some(0x3000));
        assert_eq!(t.find_gap(0x1000, 0x9000, 0x7000), None);
        assert_eq!(t.find_gap(0x2000, 0x9000, 0x4000), Some(0x3000));
    }

    #[test]
    fn overlaps_and_index_edits() {
        let t = table(&[r(0x1000, 0x2000, 1), r(0x3000, 0x4000, 2)]);
        assert!(t.overlaps_range(0x1800, 0x3200));
        assert!(!t.overlaps_range(0x2000, 0x3000));

        t.replace(0, r(0x1000, 0x2000, 3));
        assert_eq!(t.get(0).kind, 3);
        t.remove_index(0);
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(0), r(0x3000, 0x4000, 2));
    }

    #[test]
    fn copy_from_replaces_contents() {
        let src = table(&[r(0x1000, 0x2000, 1), r(0x3000, 0x4000, 2)]);
        let dst = table(&[r(0x8000, 0x9000, 3)]);
        dst.copy_from(&src);
        assert_eq!(dst.len(), 2);
        assert_eq!(dst.get(0), src.get(0));
        assert_eq!(dst.get(1), src.get(1));
    }
}
