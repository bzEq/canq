//! x86_64 physical frame allocator and COW reference counts.
//!
//! The bitmap allocator is shared with the RISC-V port.  This wrapper
//! initializes it from the Limine memory map, caps managed RAM at 64 GiB,
//! reserves the kernel/bootloader/low-memory ranges, and adds per-frame
//! reference counts for COW.

use core::sync::atomic::{AtomicBool, Ordering};

use canq_common::frame_cache::FrameCache;
use canq_common::frame_refs::{FrameRefs, Release};

use crate::addr::HHDM_BASE;
use crate::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};
use crate::page_table::FrameSource;
use crate::sync::IrqSpinLock;

/// The layout document caps the initial frame metadata at 64 GiB.
pub const MANAGED_LIMIT: usize = 64 * 1024 * 1024 * 1024;
pub const N_FRAMES: usize = MANAGED_LIMIT / FRAME_SIZE;
pub const BITMAP_WORDS: usize = (N_FRAMES + 63) / 64;
pub const FREE_WORDS: usize = 2 * BITMAP_WORDS;
pub const MAX_ORDER: usize = 25;

static INITIALIZED: AtomicBool = AtomicBool::new(false);

static ALLOC: IrqSpinLock<FrameAllocator<BITMAP_WORDS, FREE_WORDS, MAX_ORDER>> =
    IrqSpinLock::new(FrameAllocator::new(0, HHDM_BASE as usize, N_FRAMES));

static REFS: FrameRefs<N_FRAMES> = FrameRefs::new(0);

const PCP_MAX: usize = 32;
const PCP_BATCH: usize = 16;

static CACHES: [IrqSpinLock<FrameCache<PCP_MAX>>; crate::percpu::MAX_CPUS] =
    [const { IrqSpinLock::new(FrameCache::new()) }; crate::percpu::MAX_CPUS];

fn cpu_index() -> usize {
    let pc = unsafe { crate::percpu::current() };
    if pc.is_null() {
        return 0;
    }
    let id = unsafe { (*pc).cpu_index as usize };
    if id < crate::percpu::MAX_CPUS {
        id
    } else {
        0
    }
}

fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

/// Page-table frame source backed by the physical allocator.
pub struct PageSource;

impl FrameSource for PageSource {
    fn alloc_frame(&mut self) -> u64 {
        alloc_frame().expect("out of physical frames for page tables")
    }
}

/// Initialize from the copied Limine memory map.
///
/// Only `usable` ranges are released; kernel/bootloader/ACPI/MMIO ranges stay
/// reserved.  The first 1 MiB is kept reserved for firmware structures.
pub fn init(entries: &[crate::MemmapRecord]) {
    assert!(
        !INITIALIZED.swap(true, Ordering::AcqRel),
        "frame allocator initialized twice"
    );

    let mut alloc = ALLOC.lock();
    // Start with every frame reserved+allocated, then release usable RAM.
    alloc.reserve_range(0, N_FRAMES);

    let mut above_cap = 0u64;
    let mut released = 0usize;
    for entry in entries {
        if entry.kind != 0 {
            continue;
        }
        let start = align_up(entry.base, FRAME_SIZE as u64);
        let end = align_down(entry.base.saturating_add(entry.length), FRAME_SIZE as u64);
        if start >= end {
            continue;
        }
        if start >= MANAGED_LIMIT as u64 {
            above_cap += end - start;
            continue;
        }
        let mut end = end;
        if end > MANAGED_LIMIT as u64 {
            above_cap += end - MANAGED_LIMIT as u64;
            end = MANAGED_LIMIT as u64;
        }
        if start >= end {
            continue;
        }

        let first = start as usize / FRAME_SIZE;
        let last = end as usize / FRAME_SIZE;
        alloc.release_range(first, last);
        released += last - first;
    }

    // Keep the conventional low 1 MiB reserved even if firmware calls it
    // usable; it contains real-mode/BIOS remnants.
    alloc.reserve_range(0, 0x10_0000 / FRAME_SIZE);

    let free = alloc.free_frames();
    let allocated = alloc.allocated_frames();
    let reserved = alloc.reserved_frames();
    crate::println!(
        "canq-x86: frames: free={free} allocated={allocated} reserved={reserved} released={released} cap={MANAGED_LIMIT:#x}"
    );
    if above_cap != 0 {
        crate::println!(
            "canq-x86: frames: ignoring {above_cap:#x} bytes of usable RAM above the 64 GiB cap"
        );
    }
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

/// Keep a boot module's physical range out of the frame allocator.
pub fn reserve_module(base: u64, size: u64) {
    if size == 0 {
        return;
    }
    let start = (base / FRAME_SIZE as u64) as usize;
    let end = ((base + size + FRAME_SIZE as u64 - 1) / FRAME_SIZE as u64) as usize;
    let mut alloc = ALLOC.lock();
    alloc.reserve_range(start, end);
    crate::println!("canq-x86: reserved module frames {start}..{end}");
}
pub fn free_frames() -> usize {
    stats().0
}

pub fn alloc_frame() -> Option<u64> {
    let cpu = cpu_index();
    let mut cache = CACHES[cpu].lock();
    if let Some(addr) = cache.pop() {
        REFS.mark_allocated(addr);
        return Some(addr as u64);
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
    let first = batch[0] as u64;
    let mut i = 1;
    while i < n {
        // Cached frames have no owner and therefore no reference yet; the
        // pop path installs the initial reference when one is handed out.
        let _ = cache.push(batch[i]);
        i += 1;
    }
    Some(first)
}

/// Allocate one 2 MiB segment for the kernel slab and return its HHDM
/// address.  Segments are kernel-only and bypass COW refs.
pub fn alloc_segment() -> Option<*mut u8> {
    let Some(frame) = ALLOC.lock().alloc_order(9) else {
        crate::oom::note_failure();
        return None;
    };
    Some((HHDM_BASE + frame.address() as u64) as *mut u8)
}

/// Release a segment returned by [`alloc_segment`].
pub fn free_segment(ptr: *mut u8) {
    assert!(!ptr.is_null(), "free null segment");
    let phys = ptr as u64;
    assert!(phys >= HHDM_BASE, "segment pointer outside HHDM");
    let frame = PhysFrame::from_address((phys - HHDM_BASE) as usize);
    let result = ALLOC.lock().free_order(frame, 9);
    assert!(result.is_ok(), "free_segment: {:?}", result);
}

/// Number of mappings that currently reference `frame`.
pub fn refs(frame: u64) -> usize {
    REFS.refs(frame as usize)
}

/// Add a mapping reference for a shared (COW) page.
pub fn share_frame(frame: u64) -> Result<(), FrameError> {
    REFS.share(frame as usize)
}

/// Drop one reference; the last reference returns the frame to the allocator.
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

pub fn free_frame(frame: u64) -> Result<(), FrameError> {
    let phys = PhysFrame::from_address(frame as usize);
    match REFS.release(frame as usize) {
        Release::Shared => Ok(()),
        Release::Last => {
            let mut cache = CACHES[cpu_index()].lock();
            if cache.push(frame as usize) {
                Ok(())
            } else {
                ALLOC.lock().free(phys)
            }
        }
        Release::Untracked => {
            if cached_frame(frame as usize) {
                Err(FrameError::NotAllocated)
            } else {
                ALLOC.lock().free(phys)
            }
        }
    }
}

pub fn self_test() {
    let before = stats();

    let f1 = alloc_frame().expect("frame self-test: alloc 1");
    let f2 = alloc_frame().expect("frame self-test: alloc 2");
    assert_ne!(f1, f2);
    assert_eq!(f1 % FRAME_SIZE as u64, 0);
    assert_eq!(refs(f1), 1);

    share_frame(f1).expect("frame self-test: share");
    assert_eq!(refs(f1), 2);
    free_frame(f1).expect("frame self-test: drop shared ref");
    assert_eq!(refs(f1), 1);
    free_frame(f1).expect("frame self-test: free last ref");
    assert_eq!(refs(f1), 0);
    assert_eq!(free_frame(f1), Err(FrameError::NotAllocated));

    free_frame(f2).expect("frame self-test: free 2");
    assert_eq!(stats(), before, "frame accounting drifted");

    let (free, allocated, reserved) = before;
    crate::println!(
        "canq-x86: frame self-test ok: free={free} allocated={allocated} reserved={reserved}"
    );
}
