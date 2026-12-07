//! Kernel physical frame allocator.
//!
//! Reserves OpenSBI, the kernel image (which also contains the bump heap and
//! the boot stacks), then manages the remaining RAM.  Task stacks come from
//! here; the bump allocator in `alloc.rs` still serves small kernel objects.

use core::ptr::addr_of;
use core::sync::atomic::{AtomicU16, Ordering};

use crate::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};
use crate::sync::IrqSpinLock;

/// QEMU virt RAM layout (must match run.sh: -m 2G; Clang needs the room).
pub const MEMORY_START: usize = 0x8000_0000;
pub const MEMORY_SIZE: usize = 2 * 1024 * 1024 * 1024;
pub const MEMORY_END: usize = MEMORY_START + MEMORY_SIZE;
pub const N_FRAMES: usize = MEMORY_SIZE / FRAME_SIZE;
pub const BITMAP_WORDS: usize = (N_FRAMES + 63) / 64;

// execve copies the VMA and descriptor tables on the kernel stack; GTK and
// XFCE clients need more headroom than the embedded test images.
pub const STACK_SIZE: usize = 64 * 1024;
pub const STACK_FRAMES: usize = STACK_SIZE / FRAME_SIZE;

extern "C" {
    static _skernel: u8;
    static _ekernel: u8;
}

static ALLOC: IrqSpinLock<FrameAllocator<BITMAP_WORDS>> =
    IrqSpinLock::new(FrameAllocator::new(MEMORY_START, N_FRAMES));

/// Reference count per physical frame.  A frame mapped by more than one
/// address space (COW fork) is freed only by the last `free_frame`; the
/// page-table walkers can therefore keep calling `free_frame` without
/// knowing whether a page is shared.
static REFS: [AtomicU16; N_FRAMES] = [const { AtomicU16::new(0) }; N_FRAMES];

#[inline]
fn frame_index(frame: PhysFrame) -> usize {
    (frame.address() - MEMORY_START) / FRAME_SIZE
}

/// Number of mappings that currently reference `frame`.
pub fn refs(frame: PhysFrame) -> usize {
    let index = frame_index(frame);
    if index >= N_FRAMES {
        return 0;
    }
    REFS[index].load(Ordering::Acquire) as usize
}

/// Add a mapping reference for a shared page.  The caller must already own
/// one reference; `NotAllocated` means the frame is not allocator-owned
/// (for example a tmpfs page or the framebuffer).
pub fn share_frame(frame: PhysFrame) -> Result<(), FrameError> {
    let index = frame_index(frame);
    if index >= N_FRAMES {
        return Err(FrameError::Reserved);
    }
    let old = REFS[index].fetch_add(1, Ordering::AcqRel);
    if old == 0 {
        REFS[index].fetch_sub(1, Ordering::AcqRel);
        return Err(FrameError::NotAllocated);
    }
    Ok(())
}

/// One-time initialization on the boot hart, before any task is created.
pub fn init() {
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

/// Reserve a physical range that was handed to the kernel outside the frame
/// allocator (the DTB and a QEMU `-initrd` blob).
pub fn reserve_phys(start: usize, end: usize) {
    assert!(
        start >= MEMORY_START && end <= MEMORY_END && start < end,
        "reserve_phys range outside RAM"
    );
    let first = (start - MEMORY_START) / FRAME_SIZE;
    let last = (end - MEMORY_START + FRAME_SIZE - 1) / FRAME_SIZE;
    ALLOC.lock().reserve_range(first, last);
}

pub fn stats() -> (usize, usize, usize) {
    let a = ALLOC.lock();
    (a.free_frames(), a.allocated_frames(), a.reserved_frames())
}

pub fn alloc_frame() -> Option<PhysFrame> {
    let frame = ALLOC.lock().alloc()?;
    REFS[frame_index(frame)].store(1, Ordering::Release);
    Some(frame)
}

/// Drop one reference to `frame`; free it when the last reference goes away.
pub fn free_frame(frame: PhysFrame) -> Result<(), FrameError> {
    let index = frame_index(frame);
    if index >= N_FRAMES {
        return ALLOC.lock().free(frame);
    }
    loop {
        let old = REFS[index].load(Ordering::Acquire);
        if old == 0 {
            // Not allocator-owned, or already freed.  Let the allocator
            // report Reserved/NotAllocated exactly as before.
            return ALLOC.lock().free(frame);
        }
        if old > 1 {
            if REFS[index]
                .compare_exchange_weak(
                    old,
                    old - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(());
            }
            continue;
        }
        // old == 1: this is the last mapping; claim it before freeing.
        if REFS[index]
            .compare_exchange_weak(1, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return ALLOC.lock().free(frame);
        }
    }
}

/// Try to allocate a task stack (8 contiguous frames, identity mapped).
pub fn try_alloc_stack() -> Option<*mut u8> {
    let frame = ALLOC.lock().alloc_contiguous(STACK_FRAMES)?;
    Some(frame.address() as *mut u8)
}

/// Allocate a task stack for a kernel task; boot-time callers may panic.
pub fn alloc_stack() -> *mut u8 {
    try_alloc_stack().expect("out of physical memory for a task stack")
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

    // OpenSBI's first frame is reserved forever.
    assert_eq!(
        free_frame(PhysFrame::from_address(MEMORY_START)),
        Err(FrameError::Reserved)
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
