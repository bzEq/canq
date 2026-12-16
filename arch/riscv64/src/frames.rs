//! Kernel physical frame allocator.
//!
//! Reserves OpenSBI and the kernel image (including the boot stacks), then
//! manages the remaining RAM.  Task stacks and the segment-backed kernel heap
//! both allocate frames here.

use core::ptr::addr_of;

use canq_common::frame_cache::FrameCache;
use canq_common::frame_refs::{FrameRefs, Release};

use crate::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};
use crate::sync::IrqSpinLock;

/// QEMU virt starts at 0x8000_0000 after OpenSBI; VisionFive 2 DRAM starts
/// at 0x4000_0000 and U-Boot loads the kernel at 0x4020_0000.  The identity
/// map must stay below USER_BASE (4 GiB), so RAM cannot grow past 2 GiB yet.
#[cfg(not(board_vf2))]
pub const MEMORY_START: usize = 0x8000_0000;
#[cfg(board_vf2)]
pub const MEMORY_START: usize = 0x4000_0000;
pub const MEMORY_SIZE: usize = 2 * 1024 * 1024 * 1024;
pub const MEMORY_END: usize = MEMORY_START + MEMORY_SIZE;
pub const N_FRAMES: usize = MEMORY_SIZE / FRAME_SIZE;
pub const BITMAP_WORDS: usize = (N_FRAMES + 63) / 64;
pub const FREE_WORDS: usize = 2 * BITMAP_WORDS;
pub const MAX_ORDER: usize = 20;

// execve copies the VMA and descriptor tables on the kernel stack; GTK and
// XFCE clients need more headroom than the embedded test images.
pub const STACK_SIZE: usize = 64 * 1024;
pub const STACK_FRAMES: usize = STACK_SIZE / FRAME_SIZE;

extern "C" {
    static _skernel: u8;
    static _ekernel: u8;
}

static ALLOC: IrqSpinLock<FrameAllocator<BITMAP_WORDS, FREE_WORDS, MAX_ORDER>> =
    IrqSpinLock::new(FrameAllocator::new(MEMORY_START, MEMORY_START, N_FRAMES));

/// Reference count per physical frame.  A frame mapped by more than one
/// address space (COW fork) is freed only by the last `free_frame`; the
/// page-table walkers can therefore keep calling `free_frame` without
/// knowing whether a page is shared.  The table is relative to the start of
/// managed RAM.
static REFS: FrameRefs<N_FRAMES> = FrameRefs::new(MEMORY_START);

const PCP_MAX: usize = 32;
const PCP_BATCH: usize = 16;

static CACHES: [IrqSpinLock<FrameCache<PCP_MAX>>; crate::cpu::MAX_CPUS] =
    [const { IrqSpinLock::new(FrameCache::new()) }; crate::cpu::MAX_CPUS];

fn cpu_index() -> usize {
    let id = crate::cpu::this_cpu().id as usize;
    if id < crate::cpu::MAX_CPUS {
        id
    } else {
        0
    }
}

/// Number of mappings that currently reference `frame`.
pub fn refs(frame: PhysFrame) -> usize {
    REFS.refs(frame.address())
}

/// Add a mapping reference for a shared page.  The caller must already own
/// one reference; `NotAllocated` means the frame is not allocator-owned
/// (for example a tmpfs page or the framebuffer).
pub fn share_frame(frame: PhysFrame) -> Result<(), FrameError> {
    REFS.share(frame.address())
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

    #[cfg(not(board_vf2))]
    {
        // OpenSBI: 0x8000_0000 .. 0x8020_0000 (2 MiB).
        a.reserve_range(0, 0x20_0000 / FRAME_SIZE);
    }
    #[cfg(board_vf2)]
    {
        // U-Boot's reserved low region: 0x4000_0000 .. 0x4008_0000.
        a.reserve_range(0, 0x8_0000 / FRAME_SIZE);
    }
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
    let mut cached = 0;
    let mut i = 0;
    while i < CACHES.len() {
        cached += CACHES[i].lock().len();
        i += 1;
    }
    let a = ALLOC.lock();
    (
        a.free_frames() + cached,
        a.allocated_frames().saturating_sub(cached),
        a.reserved_frames(),
    )
}

/// Return cached frames to the buddy allocator.  Called by pressure/OOM
/// reclaim before deciding that memory is exhausted.
pub fn cached_frames() -> usize {
    let mut n = 0;
    let mut cpu = 0;
    while cpu < CACHES.len() {
        n += CACHES[cpu].lock().len();
        cpu += 1;
    }
    n
}

pub fn drain_caches() {
    let mut cpu = 0;
    while cpu < CACHES.len() {
        let mut cache = CACHES[cpu].lock();
        while let Some(addr) = cache.pop() {
            let _ = ALLOC.lock().free(PhysFrame::from_address(addr));
        }
        cpu += 1;
    }
}

pub fn free_frames() -> usize {
    stats().0
}

pub fn alloc_frame() -> Option<PhysFrame> {
    let cpu = cpu_index();
    let mut cache = CACHES[cpu].lock();
    if let Some(addr) = cache.pop() {
        REFS.mark_allocated(addr);
        return Some(PhysFrame::from_address(addr));
    }

    let mut batch = [0usize; PCP_BATCH];
    let mut n = 0;
    {
        let mut alloc = ALLOC.lock();
        while n < batch.len() {
            match alloc.alloc() {
                Some(frame) => {
                    batch[n] = frame.address();
                    n += 1;
                }
                None => break,
            }
        }
    }
    if n == 0 {
        drop(cache);
        crate::oom::note_failure();
        return None;
    }

    REFS.mark_allocated(batch[0]);
    let first = PhysFrame::from_address(batch[0]);
    let mut i = 1;
    while i < n {
        // Cached frames have no owner and therefore no reference yet; the
        // pop path installs the initial reference when one is handed out.
        let _ = cache.push(batch[i]);
        i += 1;
    }
    Some(first)
}

/// Allocate one 2 MiB segment for the kernel slab.
pub fn alloc_segment() -> Option<*mut u8> {
    let Some(frame) = ALLOC.lock().alloc_order(9) else {
        crate::oom::note_failure();
        return None;
    };
    Some(frame.address() as *mut u8)
}

/// Release a segment returned by [`alloc_segment`].
pub fn free_segment(ptr: *mut u8) {
    assert!(!ptr.is_null(), "free null segment");
    let frame = PhysFrame::from_address(ptr as usize);
    let result = ALLOC.lock().free_order(frame, 9);
    assert!(result.is_ok(), "free_segment: {:?}", result);
}

/// Drop one reference to `frame`; free it when the last reference goes away.
fn cached_frame(addr: usize) -> bool {
    let mut cpu = 0;
    while cpu < CACHES.len() {
        if CACHES[cpu].lock().contains(addr) {
            return true;
        }
        cpu += 1;
    }
    false
}

pub fn free_frame(frame: PhysFrame) -> Result<(), FrameError> {
    match REFS.release(frame.address()) {
        Release::Shared => Ok(()),
        Release::Last => {
            let mut cache = CACHES[cpu_index()].lock();
            if cache.push(frame.address()) {
                Ok(())
            } else {
                ALLOC.lock().free(frame)
            }
        }
        Release::Untracked => {
            if cached_frame(frame.address()) {
                Err(FrameError::NotAllocated)
            } else {
                ALLOC.lock().free(frame)
            }
        }
    }
}

/// Try to allocate a task stack (8 contiguous frames, identity mapped).
pub fn try_alloc_stack() -> Option<*mut u8> {
    let Some(frame) = ALLOC.lock().alloc_contiguous(STACK_FRAMES) else {
        crate::oom::note_failure();
        return None;
    };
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
