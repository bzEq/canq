//! Kernel physical frame allocator.
//!
//! Reserves OpenSBI, the kernel image (which also contains the bump heap and
//! the boot stacks), then manages the remaining RAM.  Task stacks come from
//! here; the bump allocator in `alloc.rs` still serves small kernel objects.

#[cfg(not(rp2350))]
use core::ptr::addr_of;

use crate::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};
use crate::sync::IrqSpinLock;

/// QEMU virt default RAM layout (must match run.sh: -m 128M).
#[cfg(not(rp2350))]
pub const MEMORY_START: usize = 0x8000_0000;
#[cfg(not(rp2350))]
pub const MEMORY_SIZE: usize = 128 * 1024 * 1024;
/// RP2350 SRAM frame pool (must match FRAME_POOL_START in
/// linker_rp2350.ld; the top 8 KiB of SRAM is ROM scratch and stays
/// unmanaged).
#[cfg(rp2350)]
pub const MEMORY_START: usize = 0x2003_0000;
#[cfg(rp2350)]
pub const MEMORY_SIZE: usize = 0x2008_0000 - 0x2003_0000;
pub const MEMORY_END: usize = MEMORY_START + MEMORY_SIZE;
pub const N_FRAMES: usize = MEMORY_SIZE / FRAME_SIZE;
pub const BITMAP_WORDS: usize = (N_FRAMES + 63) / 64;

/// Task stacks are 32 KiB on QEMU. The RP2350 frame pool is only 320 KiB
/// and the test suite alone creates ten tasks, so 16 KiB keeps enough
/// headroom for the Wi-Fi LED task.
#[cfg(not(rp2350))]
pub const STACK_SIZE: usize = 32 * 1024;
#[cfg(rp2350)]
pub const STACK_SIZE: usize = 16 * 1024;
pub const STACK_FRAMES: usize = STACK_SIZE / FRAME_SIZE;

#[cfg(not(rp2350))]
extern "C" {
    static _skernel: u8;
    static _ekernel: u8;
}

static ALLOC: IrqSpinLock<FrameAllocator<BITMAP_WORDS>> =
    IrqSpinLock::new(FrameAllocator::new(MEMORY_START, N_FRAMES));

/// One-time initialization on the boot hart, before any task is created.
pub fn init() {
    #[cfg(rp2350)]
    {
        // The frame pool is entirely free SRAM: the kernel image executes
        // from flash, and .data/.bss/stacks/bump heap all sit below the
        // pool, so there is nothing to reserve.
        return;
    }
    #[cfg(not(rp2350))]
    {
        let mut a = ALLOC.lock();

        let kstart = addr_of!(_skernel) as usize;
        let kend = addr_of!(_ekernel) as usize;
        assert!(
            kstart >= MEMORY_START && kend <= MEMORY_END,
            "kernel image outside managed RAM"
        );

        // OpenSBI: 0x8000_0000 .. 0x8020_0000 (2 MiB).
        a.reserve_range(0, 0x20_0000 / FRAME_SIZE);
        // Kernel image, bump heap, boot stacks and the allocator's own bitmaps.
        let start = (kstart - MEMORY_START) / FRAME_SIZE;
        let end = (kend - MEMORY_START + FRAME_SIZE - 1) / FRAME_SIZE;
        a.reserve_range(start, end);
    }
}

pub fn stats() -> (usize, usize, usize) {
    let a = ALLOC.lock();
    (a.free_frames(), a.allocated_frames(), a.reserved_frames())
}

pub fn alloc_frame() -> Option<PhysFrame> {
    ALLOC.lock().alloc()
}

pub fn free_frame(frame: PhysFrame) -> Result<(), FrameError> {
    ALLOC.lock().free(frame)
}

/// Allocate a task stack (`STACK_FRAMES` contiguous frames, identity mapped).
pub fn alloc_stack() -> *mut u8 {
    let frame = ALLOC
        .lock()
        .alloc_contiguous(STACK_FRAMES)
        .expect("out of physical memory for a task stack");
    frame.address() as *mut u8
}

/// Free a stack returned by `alloc_stack`; null (idle/boot stack) is ignored.
pub fn free_stack(base: *const u8) {
    if base.is_null() {
        return;
    }
    let frame = PhysFrame::from_address(base as usize);
    let r = ALLOC.lock().free_contiguous(frame, STACK_FRAMES);
    debug_assert!(r.is_ok(), "free_stack: {:?}", r);
    let _ = r;
}

/// Boot-time sanity checks; any failure panics before tasks are started.
pub fn self_test() {
    let before = stats();

    let f1 = alloc_frame().expect("frame self-test: alloc 1");
    let f2 = alloc_frame().expect("frame self-test: alloc 2");
    assert_ne!(f1, f2);
    assert_eq!(f1.address() % FRAME_SIZE, 0);
    assert!(free_frame(f1).is_ok());
    assert_eq!(free_frame(f1), Err(FrameError::NotAllocated));
    assert!(free_frame(f2).is_ok());
    assert_eq!(stats(), before, "frame accounting drifted");

    // QEMU: OpenSBI occupies the first frames, so freeing MEMORY_START must
    // report Reserved. RP2350: the frame pool is entirely free SRAM and
    // frames::init() reserves nothing, so the first frame is simply
    // unallocated - freeing it reports NotAllocated instead.
    #[cfg(not(rp2350))]
    assert_eq!(
        free_frame(PhysFrame::from_address(MEMORY_START)),
        Err(FrameError::Reserved)
    );
    #[cfg(rp2350)]
    assert_eq!(
        free_frame(PhysFrame::from_address(MEMORY_START)),
        Err(FrameError::NotAllocated)
    );

    // Contiguous allocation/free, as used for task stacks.
    let c = ALLOC
        .lock()
        .alloc_contiguous(STACK_FRAMES)
        .expect("frame self-test: contiguous alloc");
    assert_eq!(c.address() % FRAME_SIZE, 0);
    let r = ALLOC.lock().free_contiguous(c, STACK_FRAMES);
    assert!(r.is_ok());
    assert_eq!(stats(), before, "frame accounting drifted after contiguous free");

    crate::println!(
        "[frame] self-test ok: free={} allocated={} reserved={}",
        before.0,
        before.1,
        before.2
    );
}
