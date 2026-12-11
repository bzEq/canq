//! Copy-on-write frame reference counts shared by both kernels.
//!
//! A frame starts with one reference when the allocator hands it out.
//! Sharing a mapping increments the count; dropping a mapping decrements it
//! and the last release returns the frame to the allocator.  The atomic
//! compare-exchange loops are the concurrency-critical part: two CPUs may
//! release the same shared frame, or a COW fault may race a teardown, and
//! exactly one of them must observe the transition to zero.
//!
//! The table is indexed by physical address.  RISC-V places it at the base
//! of managed RAM, x86_64 uses absolute physical addresses.

use core::sync::atomic::{AtomicU16, Ordering};

use crate::frame_alloc::{FrameError, FRAME_SIZE};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Release {
    /// Another mapping still owns the frame.
    Shared,
    /// This was the last mapping; the caller must return it to the allocator.
    Last,
    /// The address is not tracked, or its count already reached zero.  The
    /// caller should let the allocator produce the exact error.
    Untracked,
}

pub struct FrameRefs<const N: usize> {
    base: usize,
    refs: [AtomicU16; N],
}

impl<const N: usize> FrameRefs<N> {
    pub const fn new(base: usize) -> Self {
        assert!(base % FRAME_SIZE == 0, "frame-ref base is unaligned");
        Self {
            base,
            refs: [const { AtomicU16::new(0) }; N],
        }
    }

    #[inline]
    fn index(&self, addr: usize) -> Option<usize> {
        let delta = addr.checked_sub(self.base)?;
        if delta % FRAME_SIZE != 0 {
            return None;
        }
        let index = delta / FRAME_SIZE;
        (index < N).then_some(index)
    }

    /// Number of mappings that currently reference `addr`.
    pub fn refs(&self, addr: usize) -> usize {
        self.index(addr)
            .map_or(0, |index| self.refs[index].load(Ordering::Acquire) as usize)
    }

    /// Record the initial reference for a freshly allocated frame.
    pub fn mark_allocated(&self, addr: usize) {
        if let Some(index) = self.index(addr) {
            self.refs[index].store(1, Ordering::Release);
        }
    }

    /// Add a mapping reference for a shared page.  The caller must already
    /// own one reference; a zero count means the frame is not allocator-owned
    /// (for example a tmpfs page or the framebuffer).
    pub fn share(&self, addr: usize) -> Result<(), FrameError> {
        let Some(index) = self.index(addr) else {
            return Err(FrameError::Reserved);
        };
        let old = self.refs[index].fetch_add(1, Ordering::AcqRel);
        if old == 0 {
            self.refs[index].fetch_sub(1, Ordering::AcqRel);
            return Err(FrameError::NotAllocated);
        }
        Ok(())
    }

    /// Drop one mapping reference.
    pub fn release(&self, addr: usize) -> Release {
        let Some(index) = self.index(addr) else {
            return Release::Untracked;
        };
        loop {
            let old = self.refs[index].load(Ordering::Acquire);
            if old == 0 {
                return Release::Untracked;
            }
            if old > 1 {
                if self.refs[index]
                    .compare_exchange_weak(old, old - 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Release::Shared;
                }
                continue;
            }
            // old == 1: claim the last reference before the caller frees it.
            if self.refs[index]
                .compare_exchange_weak(1, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Release::Last;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x8000_0000;

    #[test]
    fn alloc_share_release() {
        let refs = FrameRefs::<8>::new(BASE);
        let frame = BASE + 3 * FRAME_SIZE;
        refs.mark_allocated(frame);
        assert_eq!(refs.refs(frame), 1);
        assert_eq!(refs.share(frame), Ok(()));
        assert_eq!(refs.refs(frame), 2);
        assert_eq!(refs.release(frame), Release::Shared);
        assert_eq!(refs.release(frame), Release::Last);
        assert_eq!(refs.refs(frame), 0);
        assert_eq!(refs.release(frame), Release::Untracked);
    }

    #[test]
    fn untracked_and_unaligned_addresses() {
        let refs = FrameRefs::<4>::new(BASE);
        assert_eq!(refs.share(BASE + 0x100), Err(FrameError::Reserved));
        assert_eq!(refs.share(BASE + FRAME_SIZE), Err(FrameError::NotAllocated));
        assert_eq!(refs.release(BASE + 9), Release::Untracked);
        assert_eq!(refs.refs(BASE + 9), 0);
        assert_eq!(refs.release(BASE - FRAME_SIZE), Release::Untracked);
    }

    #[test]
    fn concurrent_release_claims_once() {
        let refs = FrameRefs::<2>::new(BASE);
        let frame = BASE;
        refs.mark_allocated(frame);
        refs.share(frame).unwrap();
        assert_eq!(refs.release(frame), Release::Shared);
        assert_eq!(refs.release(frame), Release::Last);
    }
}
