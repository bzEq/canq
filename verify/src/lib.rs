//! Kani proofs for the Canq physical frame allocator.
//!
//! The allocator logic in `src/frame_alloc.rs` is architecture independent,
//! so the verifier includes the exact same source the kernel uses.
//!
//! Run from this directory:
//!
//! ```sh
//! cargo kani
//! ```

#[path = "../../src/frame_alloc.rs"]
mod frame_alloc;

#[cfg(kani)]
mod proofs {
    use super::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};

    fn invariants<const W: usize>(a: &FrameAllocator<W>) {
        // Accounting: every managed frame is either free or allocated.
        assert_eq!(a.free_frames() + a.allocated_frames(), a.n_frames());
        // Reserved frames are a subset of allocated ones.
        assert!(a.reserved_frames() <= a.allocated_frames());
    }

    /// Exhausting the allocator must never hand out a reserved frame.
    #[kani::proof]
    #[kani::unwind(10)]
    fn reserved_frames_never_allocated() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        while let Some(f) = a.alloc() {
            assert!(f.address() >= 2 * FRAME_SIZE);
            invariants(&a);
        }
        invariants(&a);
    }

    /// Two allocations are distinct and frame aligned.
    #[kani::proof]
    fn alloc_is_unique_and_aligned() {
        let mut a = FrameAllocator::<1>::new(0x8000_0000, 8);
        let f1 = a.alloc().unwrap();
        let f2 = a.alloc().unwrap();
        assert_ne!(f1, f2);
        assert_eq!(f1.address() % FRAME_SIZE, 0);
        assert_eq!(f2.address() % FRAME_SIZE, 0);
        invariants(&a);
    }

    /// Reserved frames and double frees are rejected.
    #[kani::proof]
    fn free_rejects_reserved_and_double_free() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        assert_eq!(a.free(PhysFrame::from_address(0)), Err(FrameError::Reserved));
        let f = a.alloc().unwrap();
        assert!(a.free(f).is_ok());
        assert_eq!(a.free(f), Err(FrameError::NotAllocated));
        invariants(&a);
    }

    /// Arbitrary interleavings of alloc/free preserve the invariants.
    #[kani::proof]
    #[kani::unwind(6)]
    fn random_ops_preserve_invariants() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        let mut i = 0;
        while i < 4 {
            let op: u8 = kani::any();
            if op & 1 == 0 {
                if let Some(f) = a.alloc() {
                    let _ = a.free(f);
                }
            } else {
                let idx: usize = kani::any();
                kani::assume(idx < 8);
                let _ = a.free(PhysFrame::from_address(idx * FRAME_SIZE));
            }
            invariants(&a);
            i += 1;
        }
    }

    /// Contiguous allocation marks exactly the requested run.
    #[kani::proof]
    #[kani::unwind(12)]
    fn contiguous_alloc_is_contiguous() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 1);
        let f = a.alloc_contiguous(4).unwrap();
        let start = f.address() / FRAME_SIZE;
        let mut j = 0;
        while j < 4 {
            assert!(a.is_allocated_index(start + j));
            j += 1;
        }
        assert!(a.free_contiguous(f, 4).is_ok());
        assert_eq!(a.allocated_frames(), 1); // the reserved frame
        invariants(&a);
    }
}
