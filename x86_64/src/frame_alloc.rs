//! Bitmap physical frame allocator.
//!
//! This module is deliberately free of architecture/kernel dependencies so
//! that the same code can be verified with Kani (`verify/`) and used by the
//! kernel (`frames.rs` wraps it in an IRQ-safe spinlock).
//!
//! Each managed frame has two bits: `allocated` (including reserved frames)
//! and `reserved` (never freeable).  The allocator never hands out a frame
//! that is outside the managed range or marked reserved.

pub const FRAME_SIZE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PhysFrame {
    addr: usize,
}

impl PhysFrame {
    pub const fn from_address(addr: usize) -> Self {
        Self { addr }
    }

    pub const fn address(&self) -> usize {
        self.addr
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameError {
    InvalidFrame,
    Reserved,
    NotAllocated,
}

#[inline]
fn get_bit<const W: usize>(bits: &[u64; W], i: usize) -> bool {
    (bits[i / 64] >> (i % 64)) & 1 != 0
}

#[inline]
fn set_bit<const W: usize>(bits: &mut [u64; W], i: usize) {
    bits[i / 64] |= 1u64 << (i % 64);
}

#[inline]
fn clear_bit<const W: usize>(bits: &mut [u64; W], i: usize) {
    bits[i / 64] &= !(1u64 << (i % 64));
}

pub struct FrameAllocator<const W: usize> {
    /// 1 = allocated (reserved frames are always allocated).
    allocated: [u64; W],
    /// 1 = reserved, never freeable.
    reserved: [u64; W],
    base_addr: usize,
    n_frames: usize,
    /// Round-robin hint for single-frame allocation.
    hint: usize,
}

#[allow(dead_code)] // some accessors are only used by tests/Kani
impl<const W: usize> FrameAllocator<W> {
    pub const fn new(base_addr: usize, n_frames: usize) -> Self {
        assert!(base_addr % FRAME_SIZE == 0);
        assert!(n_frames <= W * 64);
        Self {
            allocated: [0; W],
            reserved: [0; W],
            base_addr,
            n_frames,
            hint: 0,
        }
    }

    pub const fn base_address(&self) -> usize {
        self.base_addr
    }

    pub const fn n_frames(&self) -> usize {
        self.n_frames
    }

    pub fn is_reserved_index(&self, i: usize) -> bool {
        i < self.n_frames && get_bit(&self.reserved, i)
    }

    pub fn is_allocated_index(&self, i: usize) -> bool {
        i < self.n_frames && get_bit(&self.allocated, i)
    }

    /// Mark `[start, end)` (frame indices) as reserved and allocated.
    pub fn reserve_range(&mut self, start: usize, end: usize) {
        assert!(start <= end);
        let end = end.min(self.n_frames);
        let mut i = start;
        while i < end {
            set_bit(&mut self.reserved, i);
            set_bit(&mut self.allocated, i);
            i += 1;
        }
    }

    /// Release a boot-reserved range back to the free pool.
    ///
    /// This is only meant for one-time memory-map initialization, after
    /// `reserve_range(0, n_frames)` marked the whole span reserved.
    pub fn release_range(&mut self, start: usize, end: usize) {
        assert!(start <= end);
        let end = end.min(self.n_frames);
        let mut i = start;
        while i < end {
            clear_bit(&mut self.reserved, i);
            clear_bit(&mut self.allocated, i);
            i += 1;
        }
    }

    /// Allocate one frame, scanning round-robin from the last allocation.
    pub fn alloc(&mut self) -> Option<PhysFrame> {
        if self.n_frames == 0 {
            return None;
        }
        let mut k = 0;
        while k < self.n_frames {
            let i = (self.hint + k) % self.n_frames;
            if !get_bit(&self.allocated, i) {
                set_bit(&mut self.allocated, i);
                self.hint = (i + 1) % self.n_frames;
                return Some(PhysFrame::from_address(self.base_addr + i * FRAME_SIZE));
            }
            k += 1;
        }
        None
    }

    /// Allocate `n` physically contiguous frames.
    pub fn alloc_contiguous(&mut self, n: usize) -> Option<PhysFrame> {
        if n == 0 || n > self.n_frames {
            return None;
        }
        let mut run = 0;
        let mut i = 0;
        while i < self.n_frames {
            if get_bit(&self.allocated, i) {
                run = 0;
            } else {
                run += 1;
                if run == n {
                    let start = i + 1 - n;
                    let mut j = start;
                    while j <= i {
                        set_bit(&mut self.allocated, j);
                        j += 1;
                    }
                    return Some(PhysFrame::from_address(self.base_addr + start * FRAME_SIZE));
                }
            }
            i += 1;
        }
        None
    }

    fn index_of(&self, frame: PhysFrame) -> Result<usize, FrameError> {
        let addr = frame.address();
        if addr < self.base_addr {
            return Err(FrameError::InvalidFrame);
        }
        let off = addr - self.base_addr;
        if off % FRAME_SIZE != 0 {
            return Err(FrameError::InvalidFrame);
        }
        let i = off / FRAME_SIZE;
        if i >= self.n_frames {
            return Err(FrameError::InvalidFrame);
        }
        Ok(i)
    }

    /// Free one frame.  Reserved frames and double frees are rejected.
    pub fn free(&mut self, frame: PhysFrame) -> Result<(), FrameError> {
        let i = self.index_of(frame)?;
        if get_bit(&self.reserved, i) {
            return Err(FrameError::Reserved);
        }
        if !get_bit(&self.allocated, i) {
            return Err(FrameError::NotAllocated);
        }
        clear_bit(&mut self.allocated, i);
        Ok(())
    }

    /// Free `n` contiguous frames; the whole range is validated first.
    pub fn free_contiguous(&mut self, start: PhysFrame, n: usize) -> Result<(), FrameError> {
        if n == 0 {
            return Ok(());
        }
        let start_i = self.index_of(start)?;
        if start_i
            .checked_add(n)
            .map_or(true, |end| end > self.n_frames)
        {
            return Err(FrameError::InvalidFrame);
        }
        let mut i = start_i;
        while i < start_i + n {
            if get_bit(&self.reserved, i) {
                return Err(FrameError::Reserved);
            }
            if !get_bit(&self.allocated, i) {
                return Err(FrameError::NotAllocated);
            }
            i += 1;
        }
        i = start_i;
        while i < start_i + n {
            clear_bit(&mut self.allocated, i);
            i += 1;
        }
        Ok(())
    }

    pub fn allocated_frames(&self) -> usize {
        let mut n = 0;
        let mut i = 0;
        while i < W {
            n += self.allocated[i].count_ones() as usize;
            i += 1;
        }
        n
    }

    pub fn reserved_frames(&self) -> usize {
        let mut n = 0;
        let mut i = 0;
        while i < W {
            n += self.reserved[i].count_ones() as usize;
            i += 1;
        }
        n
    }

    pub fn free_frames(&self) -> usize {
        self.n_frames - self.allocated_frames()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x8000_0000;

    #[test]
    fn reserve_and_alloc() {
        let mut a = FrameAllocator::<1>::new(BASE, 16);
        a.reserve_range(0, 4);
        assert_eq!(a.free_frames(), 12);
        assert_eq!(a.reserved_frames(), 4);
        let f = a.alloc().unwrap();
        assert!(f.address() >= BASE + 4 * FRAME_SIZE);
        assert_eq!(a.allocated_frames(), 5);
        assert!(a.free(f).is_ok());
        assert_eq!(a.allocated_frames(), 4);
    }

    #[test]
    fn double_free_rejected() {
        let mut a = FrameAllocator::<1>::new(BASE, 8);
        let f = a.alloc().unwrap();
        assert!(a.free(f).is_ok());
        assert_eq!(a.free(f), Err(FrameError::NotAllocated));
    }

    #[test]
    fn reserved_frame_rejected() {
        let mut a = FrameAllocator::<1>::new(BASE, 8);
        a.reserve_range(0, 2);
        assert_eq!(
            a.free(PhysFrame::from_address(BASE)),
            Err(FrameError::Reserved)
        );
    }

    #[test]
    fn contiguous_alloc_free() {
        let mut a = FrameAllocator::<1>::new(BASE, 16);
        a.reserve_range(0, 2);
        let f = a.alloc_contiguous(4).unwrap();
        assert_eq!(f.address(), BASE + 2 * FRAME_SIZE);
        assert!(a.free_contiguous(f, 4).is_ok());
        assert_eq!(a.allocated_frames(), 2);
        assert_eq!(a.alloc_contiguous(15), None);
    }

    #[test]
    fn invalid_alignment_rejected() {
        let mut a = FrameAllocator::<1>::new(BASE, 8);
        assert_eq!(
            a.free(PhysFrame::from_address(BASE + 1)),
            Err(FrameError::InvalidFrame)
        );
        assert_eq!(
            a.free(PhysFrame::from_address(BASE + 8 * FRAME_SIZE)),
            Err(FrameError::InvalidFrame)
        );
    }
}
