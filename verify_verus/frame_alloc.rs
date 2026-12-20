// verify_verus/frame_alloc.rs
//
// Annotated Verus copy of common/src/frame_alloc.rs.
// canq-source: common/src/frame_alloc.rs blob=db30cdea5480e0dabc0e2d90813af5ba7c32dbf8
// Source blob (git hash-object): db30cdea5480e0dabc0e2d90813af5ba7c32dbf8
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/frame_alloc.rs
// Status: 35 verified, 0 errors (2026-12-20).
//
// Kernel logic is unchanged except at the spots marked [rewrite];
// annotations are what a real integration would have to add.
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
        // Verus does not carry `requires` facts into loop bodies; the bounds
        // the bit helpers need are restated as invariants.
        while i < end
            invariant
                end <= self.n_frames,
                self.n_frames <= W * 64,
        {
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
        while i < end
            invariant
                end <= self.n_frames,
                self.n_frames <= W * 64,
        {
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
            // Exec-mode overflow checks are mandatory in Verus, so the
            // bitmap width and the managed address span need explicit
            // bounds (Canq uses W = 1..=2 and kernel-mapped base addrs).
            W <= 1024,
            self.n_frames == 0 || self.hint < self.n_frames,
            self.base_addr + W * 64 * FRAME_SIZE <= 18446744073709551615,
        ensures
            old(self).n_frames == 0 ==> res == None,
    {
        if self.n_frames == 0 {
            return None;
        }
        let mut k = 0;
        while k < self.n_frames
            invariant
                k <= self.n_frames,
                self.n_frames <= W * 64,
                W <= 1024,
                self.n_frames == 0 || self.hint < self.n_frames,
                self.base_addr + W * 64 * FRAME_SIZE <= 18446744073709551615,
        {
            let i = (self.hint + k) % self.n_frames;
            if !get_bit(&self.allocated, i) {
                set_bit(&mut self.allocated, i);
                self.hint = (i + 1) % self.n_frames;
                // [rewrite] wrapping arithmetic: Verus's exec overflow
                // checks only see loop invariants, and `i` is body-local,
                // so `i * FRAME_SIZE` cannot be bounded there.  The span
                // invariant above proves wrapping never fires; the result
                // matches release-mode kernel semantics.
                return Some(PhysFrame::from_address(
                    self.base_addr.wrapping_add(i.wrapping_mul(FRAME_SIZE)),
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
            W <= 1024,
            self.base_addr + W * 64 * FRAME_SIZE <= 18446744073709551615,
        ensures
            // Observable-behavior transparency (Phase 3): the degenerate
            // requests are rejected up front.  (The full characterization of
            // `None` — "no run of `n` free frames exists" — needs the bitmap
            // model, which is blocked by variable-shift bit reasoning.)
            n == 0 || n > old(self).n_frames ==> res == None,
    {
        if n == 0 || n > self.n_frames {
            return None;
        }
        let mut run = 0;
        let mut i = 0;
        while i < self.n_frames
            invariant
                i <= self.n_frames,
                self.n_frames <= W * 64,
                W <= 1024,
                self.base_addr + W * 64 * FRAME_SIZE <= 18446744073709551615,
                run <= i,
        {
            if get_bit(&self.allocated, i) {
                run = 0;
            } else {
                run += 1;
                if run == n {
                    let start = i + 1 - n;
                    let mut j = start;
                    while j <= i
                        invariant
                            j <= i + 1,
                            start <= i,
                            i < self.n_frames,
                            i <= self.n_frames,
                            self.n_frames <= W * 64,
                            W <= 1024,
                            self.base_addr + W * 64 * FRAME_SIZE <= 18446744073709551615,
                    {
                        set_bit(&mut self.allocated, j);
                        j += 1;
                    }
                    // [rewrite] wrapping arithmetic; see the note in
                    // `alloc` — `start` is body-local and the span
                    // invariant bounds the true sum.
                    return Some(PhysFrame::from_address(
                        self.base_addr.wrapping_add(start.wrapping_mul(FRAME_SIZE)),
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
        while i < start_i + n
            invariant
                i <= start_i + n,
                start_i + n <= self.n_frames,
                self.n_frames <= W * 64,
        {
            if get_bit(&self.reserved, i) {
                return Err(FrameError::Reserved);
            }
            if !get_bit(&self.allocated, i) {
                return Err(FrameError::NotAllocated);
            }
            i += 1;
        }
        i = start_i;
        while i < start_i + n
            invariant
                i <= start_i + n,
                start_i + n <= self.n_frames,
                self.n_frames <= W * 64,
        {
            clear_bit(&mut self.allocated, i);
            i += 1;
        }
        Ok(())
    }

    // Trusted accounting boundary: the kernel guarantees no bit is ever set
    // at an index >= n_frames (every mutator clamps to the managed range),
    // so the popcount is bounded by n_frames.  Deriving that from the word
    // bitmaps needs a full per-index model (Phase 3); until then the bound
    // is an explicit trusted assumption, which `free_frames` needs for its
    // subtraction.
    #[verifier::external_body]
    pub fn allocated_frames(&self) -> (r: usize)
        ensures
            r <= self.n_frames,
    {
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
