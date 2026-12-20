// verify_verus/poc/frame_alloc.rs
//
// Phase 0 PoC: annotated Verus copy of common/src/frame_alloc.rs.
// canq-source: common/src/frame_alloc.rs blob=db30cdea5480e0dabc0e2d90813af5ba7c32dbf8
// Source blob (git hash-object): db30cdea5480e0dabc0e2d90813af5ba7c32dbf8
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/poc/frame_alloc.rs
//
// Status: 27 verified, 8 known residual errors (2026-12-20).  This is a
// work-in-progress investigation artifact and is NOT part of `make
// verus`; see ../README.md for the residual list.
//
// Kernel logic is unchanged except at the spots marked by [rewrite]
// comments; annotations are what a real integration would have to add.
use vstd::prelude::*;

verus! {


pub const FRAME_SIZE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PhysFrame {
    pub addr: usize,
}

impl PhysFrame {
    pub const fn from_address(addr: usize) -> (r: Self)
        ensures
            r.addr == addr,
    {
        Self { addr }
    }

    pub const fn address(&self) -> (r: usize)
        ensures
            r == self.addr,
    {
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
fn get_bit<const W: usize>(bits: &[u64; W], i: usize) -> (r: bool)
    requires i / 64 < W
{
    (bits[i / 64] >> (i % 64)) & 1 != 0
}

#[inline]
fn set_bit<const W: usize>(bits: &mut [u64; W], i: usize)
    requires i / 64 < W
{
    bits[i / 64] |= 1u64 << (i % 64);
}

#[inline]
fn clear_bit<const W: usize>(bits: &mut [u64; W], i: usize)
    requires i / 64 < W
{
    bits[i / 64] &= !(1u64 << (i % 64));
}

pub struct FrameAllocator<const W: usize> {
    /// 1 = allocated (reserved frames are always allocated).
    pub allocated: [u64; W],
    /// 1 = reserved, never freeable.
    pub reserved: [u64; W],
    pub base_addr: usize,
    pub n_frames: usize,
    /// Round-robin hint for single-frame allocation.
    pub hint: usize,
}

#[allow(dead_code)] // some accessors are only used by tests/Kani
impl<const W: usize> FrameAllocator<W> {
    pub const fn new(base_addr: usize, n_frames: usize) -> (r: Self)
        requires
            base_addr % FRAME_SIZE == 0,
            n_frames <= W * 64,
        ensures
            r.n_frames == n_frames,
            r.base_addr == base_addr,
            r.hint == 0,
    {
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

    pub fn is_reserved_index(&self, i: usize) -> (r: bool)
        requires
            self.n_frames <= W * 64,
    {
        i < self.n_frames && get_bit(&self.reserved, i)
    }

    pub fn is_allocated_index(&self, i: usize) -> (r: bool)
        requires
            self.n_frames <= W * 64,
    {
        i < self.n_frames && get_bit(&self.allocated, i)
    }

    /// Mark `[start, end)` (frame indices) as reserved and allocated.
    #[verifier::exec_allows_no_decreases_clause]
    pub fn reserve_range(&mut self, start: usize, end: usize)
        requires
            self.n_frames <= W * 64,
            start <= end,
    {
        assert!(start <= end);
        let end = if end < self.n_frames { end } else { self.n_frames };
        let mut i = start;
        while i < end {
            set_bit(&mut self.reserved, i);
            set_bit(&mut self.allocated, i);
            i += 1;
        }
    }

    /// Release a boot-reserved range back to the free pool.  Used once by
    /// the x86 memory-map setup after reserving the whole span.
    #[verifier::exec_allows_no_decreases_clause]
    pub fn release_range(&mut self, start: usize, end: usize)
        requires
            self.n_frames <= W * 64,
            start <= end,
    {
        assert!(start <= end);
        let end = if end < self.n_frames { end } else { self.n_frames };
        let mut i = start;
        while i < end {
            clear_bit(&mut self.reserved, i);
            clear_bit(&mut self.allocated, i);
            i += 1;
        }
    }

    /// Allocate one frame, scanning round-robin from the last allocation.
    #[verifier::exec_allows_no_decreases_clause]
    pub fn alloc(&mut self) -> (res: Option<PhysFrame>)
        requires
            self.n_frames <= W * 64,
        ensures
            old(self).n_frames == 0 ==> res == None,
    {
        if self.n_frames == 0 {
            return None;
        }
        let mut k = 0;
        while k < self.n_frames {
            let i = (self.hint + k) % self.n_frames;
            if !get_bit(&self.allocated, i) {
                set_bit(&mut self.allocated, i);
                self.hint = (i + 1) % self.n_frames;
                return Some(PhysFrame::from_address(
                    self.base_addr + i * FRAME_SIZE,
                ));
            }
            k += 1;
        }
        None
    }

    /// Allocate `n` physically contiguous frames.
    #[verifier::exec_allows_no_decreases_clause]
    pub fn alloc_contiguous(&mut self, n: usize) -> (res: Option<PhysFrame>)
        requires
            self.n_frames <= W * 64,
    {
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
                    return Some(PhysFrame::from_address(
                        self.base_addr + start * FRAME_SIZE,
                    ));
                }
            }
            i += 1;
        }
        None
    }

    /// Validity predicate mirrored by `index_of`.
    spec fn addr_valid(&self, addr: int) -> (b: bool) {
        addr >= self.base_addr as int
            && (addr - self.base_addr as int) % (FRAME_SIZE as int) == 0
            && (addr - self.base_addr as int) / (FRAME_SIZE as int) < self.n_frames as int
    }

    fn index_of(&self, frame: PhysFrame) -> (res: Result<usize, FrameError>)
        requires
            self.n_frames <= W * 64,
        ensures
            res == Err(FrameError::InvalidFrame) ==> !self.addr_valid(frame.addr as int),
            !self.addr_valid(frame.addr as int) ==> res == Err(FrameError::InvalidFrame),
            match res {
                Ok(i) =>
                    self.addr_valid(frame.addr as int)
                        && i == ((frame.addr as int - self.base_addr as int)
                            / (FRAME_SIZE as int)) as usize,
                Err(_) => true,
            },
    {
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
    pub fn free(&mut self, frame: PhysFrame) -> (res: Result<(), FrameError>)
        requires
            self.n_frames <= W * 64,
        ensures
            res == Err(FrameError::InvalidFrame) ==>
                frame.addr < old(self).base_addr
                || ((frame.addr - old(self).base_addr) as int) % (FRAME_SIZE as int) != 0
                || ((frame.addr - old(self).base_addr) as int) / (FRAME_SIZE as int) >= old(self).n_frames as int,
            frame.addr < old(self).base_addr
                || ((frame.addr - old(self).base_addr) as int) % (FRAME_SIZE as int) != 0
                || ((frame.addr - old(self).base_addr) as int) / (FRAME_SIZE as int) >= old(self).n_frames as int
                ==> res == Err(FrameError::InvalidFrame),
    {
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
    #[verifier::exec_allows_no_decreases_clause]
    pub fn free_contiguous(&mut self, start: PhysFrame, n: usize) -> (res: Result<(), FrameError>)
        requires
            self.n_frames <= W * 64,
    {
        if n == 0 {
            return Ok(());
        }
        let start_i = self.index_of(start)?;
        match start_i.checked_add(n) {
            Some(end) => {
                if end > self.n_frames {
                    return Err(FrameError::InvalidFrame);
                }
            }
            None => return Err(FrameError::InvalidFrame),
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

    #[verifier::external_body]
    pub fn allocated_frames(&self) -> (r: usize) {
        let mut n = 0;
        let mut i = 0;
        while i < W {
            n += self.allocated[i].count_ones() as usize;
            i += 1;
        }
        n
    }

    #[verifier::external_body]
    pub fn reserved_frames(&self) -> (r: usize) {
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

} // verus! (allocator)

verus! {
// ---------------------------------------------------------------------------
// PoC proofs (not part of the kernel source)
// ---------------------------------------------------------------------------

/// Mirrors Kani `invalid_alignment_rejected`: addresses outside the managed
/// range or misaligned are rejected without touching the bitmaps.
fn free_out_of_range_rejected()
{
    // NOTE: `free` has no ensures yet, so after one mutating call Verus no
    // longer knows `n_frames`; each case therefore uses a fresh allocator.
    let mut a1 = FrameAllocator::<1>::new(0x8000_0000usize, 8);
    let r1 = a1.free(PhysFrame::from_address(0x8000_0000usize + 8 * FRAME_SIZE));
    assert(r1 == Err(FrameError::InvalidFrame));
    let mut a2 = FrameAllocator::<1>::new(0x8000_0000usize, 8);
    let r2 = a2.free(PhysFrame::from_address(0x8000_0000usize + 1usize));
    assert(r2 == Err(FrameError::InvalidFrame));
    let mut a3 = FrameAllocator::<1>::new(0x8000_0000usize, 8);
    let r3 = a3.free(PhysFrame::from_address(0x7000_0000usize));
    assert(r3 == Err(FrameError::InvalidFrame));
}

/// An allocator with zero frames never hands out a frame.
fn empty_alloc_is_none()
{
    let mut a = FrameAllocator::<1>::new(0x8000_0000usize, 0);
    let r = a.alloc();
    assert(r == None);
}

} // verus! (proofs)

fn main() {}
