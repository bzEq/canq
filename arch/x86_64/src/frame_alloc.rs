//! Shared physical frame allocator.
//!
//! Production kernels use the buddy allocator; the bitmap implementation in
//! `canq_common::frame_alloc` remains the reference used by the verifier and
//! host tests.

pub use canq_common::buddy::BuddyAllocator as FrameAllocator;
pub use canq_common::frame_alloc::{FrameError, PhysFrame, FRAME_SIZE};
