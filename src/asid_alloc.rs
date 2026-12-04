//! ASID bitmap allocator.
//!
//! RISC-V Sv39 `satp.ASID` is 16 bits wide.  ASID 0 is reserved for the
//! shared kernel address space, so this allocator manages 1 ..= 65535.
//!
//! The allocator is architecture independent and Kani-friendly: the kernel
//! instantiates it with 1024 words (65536 bits), while the proofs use a
//! single word to keep symbolic bitmaps small.

pub const MAX_ASIDS: usize = 1 << 16;
pub const MAX_WORDS: usize = MAX_ASIDS / 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AsidError {
    /// ASID 0 belongs to the kernel.
    Reserved,
    /// The ASID is outside the managed range.
    Invalid,
    /// The ASID was not allocated.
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

/// Bitmap of allocated ASIDs.  `W` words cover `W * 64` ASIDs; the kernel
/// uses `W = 1024` (all 65536), proofs use `W = 1`.
pub struct AsidAllocator<const W: usize> {
    used: [u64; W],
    /// Round-robin hint for allocation.
    hint: usize,
}

#[allow(dead_code)] // some accessors are only used by Kani/tests
impl<const W: usize> AsidAllocator<W> {
    pub const fn new() -> Self {
        assert!(W > 0 && W <= MAX_WORDS);
        let mut used = [0u64; W];
        used[0] = 1; // ASID 0 is permanently reserved for the kernel
        Self { used, hint: 1 }
    }

    pub const fn n_asids(&self) -> usize {
        W * 64
    }

    /// Allocate a non-zero ASID, or `None` when the bitmap is full.
    pub fn alloc(&mut self) -> Option<u16> {
        let n = W * 64;
        let mut k = 0;
        while k < n {
            let i = (self.hint + k) % n;
            if i != 0 && !get_bit(&self.used, i) {
                set_bit(&mut self.used, i);
                self.hint = (i + 1) % n;
                return Some(i as u16);
            }
            k += 1;
        }
        None
    }

    /// Release an ASID.  Releasing 0, an out-of-range ASID, or an ASID that
    /// is not allocated is rejected.
    pub fn free(&mut self, asid: u16) -> Result<(), AsidError> {
        if asid == 0 {
            return Err(AsidError::Reserved);
        }
        let i = asid as usize;
        if i >= W * 64 {
            return Err(AsidError::Invalid);
        }
        if !get_bit(&self.used, i) {
            return Err(AsidError::NotAllocated);
        }
        clear_bit(&mut self.used, i);
        if self.hint > i {
            self.hint = i;
        }
        Ok(())
    }

    pub fn is_allocated(&self, asid: u16) -> bool {
        let i = asid as usize;
        i < W * 64 && get_bit(&self.used, i)
    }

    pub fn allocated_count(&self) -> usize {
        let mut n = 0;
        let mut w = 0;
        while w < W {
            n += self.used[w].count_ones() as usize;
            w += 1;
        }
        n
    }
}
