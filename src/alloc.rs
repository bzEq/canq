//! Bump allocator over the heap region carved out by linker.ld.
//! Freeing is not implemented. Task structs have their own recycling slab
//! (`task_slab.rs`); the remaining allocations are long-lived.

use core::ptr::addr_of;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::IrqSpinLock;

extern "C" {
    static _heap_start: u8;
    static _heap_end: u8;
}

static NEXT: AtomicUsize = AtomicUsize::new(0);
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// (used, capacity) in bytes; approximate while another CPU allocates.
pub fn stats() -> (usize, usize) {
    let start = addr_of!(_heap_start) as usize;
    let end = addr_of!(_heap_end) as usize;
    let next = NEXT.load(Ordering::Relaxed);
    let used = if next == 0 {
        0
    } else {
        next.saturating_sub(start)
    };
    (used, end - start)
}

pub fn alloc_bytes(size: usize, align: usize) -> *mut u8 {
    assert!(align.is_power_of_two());
    let _guard = LOCK.lock();

    let mut next = NEXT.load(Ordering::Relaxed);
    if next == 0 {
        next = addr_of!(_heap_start) as usize;
    }
    let aligned = (next + align - 1) & !(align - 1);
    let end = aligned.checked_add(size).expect("heap overflow");
    let heap_end = addr_of!(_heap_end) as usize;
    assert!(end <= heap_end, "out of memory");

    NEXT.store(end, Ordering::Relaxed);
    aligned as *mut u8
}
