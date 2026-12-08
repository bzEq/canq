//! x86_64 physical frame allocator and COW reference counts.
//!
//! The bitmap allocator is shared with the RISC-V port.  This wrapper
//! initializes it from the Limine memory map, caps managed RAM at 64 GiB,
//! reserves the kernel/bootloader/low-memory ranges, and adds per-frame
//! reference counts for COW.

use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use crate::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};
use crate::page_table::FrameSource;
use crate::sync::IrqSpinLock;

/// The layout document caps the initial frame metadata at 64 GiB.
pub const MANAGED_LIMIT: usize = 64 * 1024 * 1024 * 1024;
pub const N_FRAMES: usize = MANAGED_LIMIT / FRAME_SIZE;
pub const BITMAP_WORDS: usize = (N_FRAMES + 63) / 64;

static INITIALIZED: AtomicBool = AtomicBool::new(false);

static ALLOC: IrqSpinLock<FrameAllocator<BITMAP_WORDS>> =
    IrqSpinLock::new(FrameAllocator::new(0, N_FRAMES));

static REFS: [AtomicU16; N_FRAMES] = [const { AtomicU16::new(0) }; N_FRAMES];

fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

#[inline]
fn frame_index(frame: PhysFrame) -> usize {
    frame.address() / FRAME_SIZE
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
    let a = ALLOC.lock();
    (a.free_frames(), a.allocated_frames(), a.reserved_frames())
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
    ALLOC.lock().free_frames()
}

pub fn alloc_frame() -> Option<u64> {
    let frame = ALLOC.lock().alloc()?;
    REFS[frame_index(frame)].store(1, Ordering::Release);
    Some(frame.address() as u64)
}

/// Number of mappings that currently reference `frame`.
pub fn refs(frame: u64) -> usize {
    let index = frame as usize / FRAME_SIZE;
    if index >= N_FRAMES {
        return 0;
    }
    REFS[index].load(Ordering::Acquire) as usize
}

/// Add a mapping reference for a shared (COW) page.
pub fn share_frame(frame: u64) -> Result<(), FrameError> {
    let index = frame as usize / FRAME_SIZE;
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

/// Drop one reference; the last reference returns the frame to the allocator.
pub fn free_frame(frame: u64) -> Result<(), FrameError> {
    let index = frame as usize / FRAME_SIZE;
    if index >= N_FRAMES {
        return Err(FrameError::InvalidFrame);
    }
    let phys = PhysFrame::from_address(frame as usize);
    loop {
        let old = REFS[index].load(Ordering::Acquire);
        if old == 0 {
            return ALLOC.lock().free(phys);
        }
        if old > 1 {
            if REFS[index]
                .compare_exchange_weak(old, old - 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(());
            }
            continue;
        }
        if REFS[index]
            .compare_exchange_weak(1, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return ALLOC.lock().free(phys);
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
