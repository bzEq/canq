//! Buddy physical frame allocator.
//!
//! The allocator manages a power-of-two frame range in 4 KiB pages.  Free
//! blocks are kept per order in doubly linked lists stored in the free pages
//! themselves; a flat bitset records which blocks are free, so freeing a
//! block can find and merge its buddy without scanning.  Reserved and used
//! pages have their own bitsets for accounting and double-free checks.
//!
//! `W` is the number of words in the per-page bitsets, `F` the number of
//! words in the flat per-order free bitset (2 * W is sufficient), and `O`
//! the number of supported orders (including order 0).

use core::mem::size_of;
use core::ptr;

use crate::frame_alloc::{FrameError, PhysFrame, FRAME_SIZE};

#[repr(C)]
struct FreeBlock {
    next: *mut FreeBlock,
    prev: *mut FreeBlock,
}

const _: () = assert!(size_of::<FreeBlock>() <= FRAME_SIZE);

#[inline]
fn bit_get(bits: &[u64], i: usize) -> bool {
    (bits[i / 64] >> (i % 64)) & 1 != 0
}

#[inline]
fn bit_set(bits: &mut [u64], i: usize) {
    bits[i / 64] |= 1u64 << (i % 64);
}

#[inline]
fn bit_clear(bits: &mut [u64], i: usize) {
    bits[i / 64] &= !(1u64 << (i % 64));
}

pub struct BuddyAllocator<const W: usize, const F: usize, const O: usize> {
    base: usize,
    virt_base: usize,
    n_frames: usize,
    used: [u64; W],
    reserved: [u64; W],
    free_bits: [u64; F],
    heads: [*mut FreeBlock; O],
    used_count: usize,
    reserved_count: usize,
    initialized: bool,
}

// The allocator is always protected by the kernel's IRQ-safe frame lock.
unsafe impl<const W: usize, const F: usize, const O: usize> Send
    for BuddyAllocator<W, F, O>
{
}

impl<const W: usize, const F: usize, const O: usize> BuddyAllocator<W, F, O> {
    pub const fn new(base: usize, virt_base: usize, n_frames: usize) -> Self {
        assert!(base % FRAME_SIZE == 0, "buddy base alignment");
        assert!(virt_base % FRAME_SIZE == 0, "buddy virtual base alignment");
        assert!(n_frames > 0, "empty buddy range");
        assert!(n_frames.is_power_of_two(), "buddy range must be a power of two");
        assert!(n_frames <= W * 64, "buddy bitset too small");
        assert!(
            n_frames.trailing_zeros() as usize + 1 <= O,
            "buddy max order too large"
        );
        assert!(2 * W <= F, "buddy free bitset too small");
        Self {
            base,
            virt_base,
            n_frames,
            used: [0; W],
            reserved: [0; W],
            free_bits: [0; F],
            heads: [ptr::null_mut(); O],
            used_count: 0,
            reserved_count: 0,
            initialized: false,
        }
    }

    pub const fn base_address(&self) -> usize {
        self.base
    }

    pub const fn n_frames(&self) -> usize {
        self.n_frames
    }

    fn max_order(&self) -> usize {
        self.n_frames.trailing_zeros() as usize
    }

    fn order_offset(&self, order: usize) -> usize {
        if order == 0 {
            0
        } else {
            2 * self.n_frames - (self.n_frames >> (order - 1))
        }
    }

    fn free_index(&self, order: usize, block: usize) -> usize {
        self.order_offset(order) + block
    }

    fn free_get(&self, order: usize, block: usize) -> bool {
        bit_get(&self.free_bits, self.free_index(order, block))
    }

    fn free_set(&mut self, order: usize, block: usize) {
        let index = self.free_index(order, block);
        bit_set(&mut self.free_bits, index);
    }

    fn free_clear(&mut self, order: usize, block: usize) {
        let index = self.free_index(order, block);
        bit_clear(&mut self.free_bits, index);
    }

    pub fn is_reserved_index(&self, index: usize) -> bool {
        index < self.n_frames && bit_get(&self.reserved, index)
    }

    pub fn is_allocated_index(&self, index: usize) -> bool {
        index < self.n_frames && bit_get(&self.used, index)
    }

    /// Mark a boot range reserved and used.  Must be called before the first
    /// allocation; the free lists are built lazily from the final reserved
    /// bitset.
    pub fn reserve_range(&mut self, start: usize, end: usize) {
        assert!(!self.initialized, "reserve after buddy initialization");
        let end = end.min(self.n_frames);
        let mut i = start.min(self.n_frames);
        while i < end {
            if !bit_get(&self.reserved, i) {
                bit_set(&mut self.reserved, i);
                self.reserved_count += 1;
            }
            if !bit_get(&self.used, i) {
                bit_set(&mut self.used, i);
                self.used_count += 1;
            }
            i += 1;
        }
    }

    /// Release a boot-reserved range (used once by the x86 memory map).
    pub fn release_range(&mut self, start: usize, end: usize) {
        assert!(!self.initialized, "release after buddy initialization");
        let end = end.min(self.n_frames);
        let mut i = start.min(self.n_frames);
        while i < end {
            if bit_get(&self.reserved, i) {
                bit_clear(&mut self.reserved, i);
                self.reserved_count -= 1;
            }
            if bit_get(&self.used, i) {
                bit_clear(&mut self.used, i);
                self.used_count -= 1;
            }
            i += 1;
        }
    }

    fn initialize(&mut self) {
        if self.initialized {
            return;
        }
        let max = self.max_order();
        let mut start = 0;
        while start < self.n_frames {
            if bit_get(&self.reserved, start) {
                start += 1;
                continue;
            }
            let run_start = start;
            while start < self.n_frames && !bit_get(&self.reserved, start) {
                start += 1;
            }
            self.free_run(run_start, start, max);
        }
        self.initialized = true;
    }

    fn free_run(&mut self, start: usize, end: usize, max: usize) {
        let mut p = start;
        while p < end {
            let size_order = (end - p).ilog2() as usize;
            let align_order = if p == 0 {
                max
            } else {
                p.trailing_zeros() as usize
            };
            let order = size_order.min(align_order).min(max);
            self.insert_free(order, p >> order);
            p += 1 << order;
        }
    }

    fn push_free(&mut self, order: usize, block: usize) {
        let addr = self.virt_base + (block << order) * FRAME_SIZE;
        let p = addr as *mut FreeBlock;
        let head = self.heads[order];
        unsafe {
            (*p).next = head;
            (*p).prev = ptr::null_mut();
            if !head.is_null() {
                (*head).prev = p;
            }
        }
        self.heads[order] = p;
        self.free_set(order, block);
    }

    fn remove_free(&mut self, order: usize, block: usize) {
        let addr = self.virt_base + (block << order) * FRAME_SIZE;
        let p = addr as *mut FreeBlock;
        let (next, prev) = unsafe { ((*p).next, (*p).prev) };
        if prev.is_null() {
            self.heads[order] = next;
        } else {
            unsafe { (*prev).next = next };
        }
        if !next.is_null() {
            unsafe { (*next).prev = prev };
        }
        self.free_clear(order, block);
    }

    /// Insert a free block and merge it with a free buddy recursively.
    fn insert_free(&mut self, order: usize, block: usize) {
        let max = self.max_order();
        let mut k = order;
        let mut b = block;
        while k < max {
            let buddy = b ^ 1;
            if !self.free_get(k, buddy) {
                break;
            }
            self.remove_free(k, buddy);
            b >>= 1;
            k += 1;
        }
        self.push_free(k, b);
    }

    pub fn alloc(&mut self) -> Option<PhysFrame> {
        self.alloc_order(0)
    }

    /// Allocate `1 << order` physically contiguous frames.
    pub fn alloc_order(&mut self, order: usize) -> Option<PhysFrame> {
        self.initialize();
        let max = self.max_order();
        if order > max {
            return None;
        }

        let mut k = order;
        while k <= max && self.heads[k].is_null() {
            k += 1;
        }
        if k > max {
            return None;
        }

        let p = self.heads[k];
        let block = (p as usize - self.virt_base) / FRAME_SIZE >> k;
        self.remove_free(k, block);

        let mut b = block;
        while k > order {
            k -= 1;
            // The left half stays with the allocation; the right half is
            // free.  Its buddy (the left half) is not free, so no merge.
            self.push_free(k, (b << 1) | 1);
            b <<= 1;
        }

        let count = 1usize << order;
        let start = b << order;
        let mut i = start;
        while i < start + count {
            bit_set(&mut self.used, i);
            i += 1;
        }
        self.used_count += count;
        Some(PhysFrame::from_address(self.base + start * FRAME_SIZE))
    }

    pub fn free(&mut self, frame: PhysFrame) -> Result<(), FrameError> {
        self.free_order(frame, 0)
    }

    /// Free `1 << order` frames starting at `frame`.
    pub fn free_order(&mut self, frame: PhysFrame, order: usize) -> Result<(), FrameError> {
        self.initialize();
        let max = self.max_order();
        if order > max {
            return Err(FrameError::InvalidFrame);
        }
        let addr = frame.address();
        if addr < self.base {
            return Err(FrameError::InvalidFrame);
        }
        let off = addr - self.base;
        if off % FRAME_SIZE != 0 {
            return Err(FrameError::InvalidFrame);
        }
        let index = off / FRAME_SIZE;
        let count = 1usize << order;
        if index.checked_add(count).map_or(true, |end| end > self.n_frames) {
            return Err(FrameError::InvalidFrame);
        }
        if index % count != 0 {
            return Err(FrameError::InvalidFrame);
        }

        let mut i = index;
        while i < index + count {
            if bit_get(&self.reserved, i) {
                return Err(FrameError::Reserved);
            }
            if !bit_get(&self.used, i) {
                return Err(FrameError::NotAllocated);
            }
            i += 1;
        }

        i = index;
        while i < index + count {
            bit_clear(&mut self.used, i);
            i += 1;
        }
        self.used_count -= count;

        let mut b = index >> order;
        let mut k = order;
        while k < max {
            let buddy = b ^ 1;
            if !self.free_get(k, buddy) {
                break;
            }
            self.remove_free(k, buddy);
            b >>= 1;
            k += 1;
        }
        self.push_free(k, b);
        Ok(())
    }

    /// Allocate `n` physically contiguous frames.  `n` must be a power of
    /// two so the buddy order is unambiguous on free.
    pub fn alloc_contiguous(&mut self, n: usize) -> Option<PhysFrame> {
        if n == 0 || n > self.n_frames || !n.is_power_of_two() {
            return None;
        }
        self.alloc_order(n.trailing_zeros() as usize)
    }

    pub fn free_contiguous(&mut self, start: PhysFrame, n: usize) -> Result<(), FrameError> {
        if n == 0 || !n.is_power_of_two() {
            return Err(FrameError::InvalidFrame);
        }
        self.free_order(start, n.trailing_zeros() as usize)
    }

    pub fn allocated_frames(&self) -> usize {
        self.used_count
    }

    pub fn reserved_frames(&self) -> usize {
        self.reserved_count
    }

    pub fn free_frames(&self) -> usize {
        self.n_frames - self.used_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x8000_0000;
    type Small = BuddyAllocator<1, 2, 7>;

    #[repr(align(4096))]
    struct Arena([u8; 64 * FRAME_SIZE]);

    fn arena() -> Arena {
        Arena([0; 64 * FRAME_SIZE])
    }

    fn buddy(arena: &mut Arena) -> Small {
        let mut b = Small::new(BASE, arena.0.as_mut_ptr() as usize, 64);
        b.reserve_range(0, 2);
        b
    }

    #[test]
    fn alloc_and_free_single_frame() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        let frame = b.alloc().unwrap();
        assert_eq!(frame.address(), BASE + 2 * FRAME_SIZE);
        assert_eq!(b.allocated_frames(), 3);
        assert!(b.free(frame).is_ok());
        assert_eq!(b.allocated_frames(), 2);
        assert_eq!(b.free(frame), Err(FrameError::NotAllocated));
    }

    #[test]
    fn contiguous_power_of_two_round_trip() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        let run = b.alloc_contiguous(8).unwrap();
        assert_eq!(run.address(), BASE + 8 * FRAME_SIZE);
        assert_eq!(b.allocated_frames(), 10);
        assert!(b.free_contiguous(run, 8).is_ok());
        assert_eq!(b.allocated_frames(), 2);
        assert_eq!(b.alloc_contiguous(3), None);
    }

    #[test]
    fn split_and_merge_restores_stats() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        let before = (b.free_frames(), b.allocated_frames(), b.reserved_frames());
        let frame = b.alloc_order(4).unwrap();
        assert_eq!(b.free_frames(), before.0 - 16);
        assert!(b.free_order(frame, 4).is_ok());
        assert_eq!(
            (b.free_frames(), b.allocated_frames(), b.reserved_frames()),
            before
        );
    }

    #[test]
    fn release_boot_range_builds_coalesced_free_run() {
        let mut a = arena();
        let mut b = Small::new(BASE, a.0.as_mut_ptr() as usize, 64);
        b.reserve_range(0, 64);
        b.release_range(0, 8);
        let run = b.alloc_contiguous(8).unwrap();
        assert_eq!(run.address(), BASE);
        assert!(b.free_contiguous(run, 8).is_ok());
    }

    #[test]
    fn reserved_frame_rejected() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        assert_eq!(
            b.free(PhysFrame::from_address(BASE)),
            Err(FrameError::Reserved)
        );
        let frame = b.alloc().unwrap();
        assert!(b.free(frame).is_ok());
        assert_eq!(
            b.free(PhysFrame::from_address(BASE + FRAME_SIZE)),
            Err(FrameError::Reserved)
        );
    }

    #[test]
    fn random_alloc_free_matches_model() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        let baseline = (b.free_frames(), b.allocated_frames(), b.reserved_frames());
        let mut model: [Option<usize>; 64] = [None; 64];
        let mut seed = 0x1234_5678_9abc_def0u64;

        let mut op = 0;
        while op < 2000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let index = (seed as usize) % model.len();
            if seed & 1 == 0 {
                let order = ((seed >> 8) as usize) % 4;
                if let Some(frame) = b.alloc_order(order) {
                    let start = (frame.address() - BASE) / FRAME_SIZE;
                    let end = start + (1 << order);
                    let mut i = start;
                    while i < end {
                        assert!(model[i].is_none(), "buddy returned an overlapping block");
                        model[i] = Some(order);
                        i += 1;
                    }
                }
            } else if let Some(order) = model[index] {
                let start = index & !((1 << order) - 1);
                let end = start + (1 << order);
                let mut i = start;
                while i < end {
                    model[i] = None;
                    i += 1;
                }
                let frame = PhysFrame::from_address(BASE + start * FRAME_SIZE);
                assert!(b.free_order(frame, order).is_ok());
            }

            let live = model.iter().filter(|slot| slot.is_some()).count();
            assert_eq!(b.allocated_frames(), 2 + live);
            op += 1;
        }

        let mut i = 0;
        while i < model.len() {
            if let Some(order) = model[i] {
                let start = i & !((1 << order) - 1);
                let frame = PhysFrame::from_address(BASE + start * FRAME_SIZE);
                assert!(b.free_order(frame, order).is_ok());
                let mut j = start;
                while j < start + (1 << order) {
                    model[j] = None;
                    j += 1;
                }
            }
            i += 1;
        }
        assert_eq!(
            (b.free_frames(), b.allocated_frames(), b.reserved_frames()),
            baseline
        );
    }

    #[test]
    fn exhaustion_and_reuse() {
        let mut a = arena();
        let mut b = Small::new(BASE, a.0.as_mut_ptr() as usize, 8);
        let a = b.alloc_order(2).unwrap();
        let c = b.alloc_order(2).unwrap();
        assert_eq!(b.alloc_order(2), None);
        assert!(b.free_order(a, 2).is_ok());
        assert!(b.free_order(c, 2).is_ok());
        let d = b.alloc_order(2).unwrap();
        assert_eq!(a, d);
        assert!(b.free_order(d, 2).is_ok());
    }

    #[test]
    fn odd_free_count_is_rejected() {
        let mut a = arena();
        let mut b = buddy(&mut a);
        let run = b.alloc_contiguous(4).unwrap();
        assert_eq!(b.free_contiguous(run, 4), Ok(()));
        assert_eq!(b.free_contiguous(run, 4), Err(FrameError::NotAllocated));
    }
}
