//! Bump allocator over a static kernel heap.
//!
//! This mirrors the RISC-V boot heap: slab chunks and fresh oversized
//! fallback blocks come from here, and the bump pointer never moves
//! backwards.  The slab recycles freed fallback blocks itself.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};

const HEAP_SIZE: usize = 16 * 1024 * 1024;

#[repr(align(64))]
struct Heap([u8; HEAP_SIZE]);

static HEAP: SyncUnsafeCell<Heap> = SyncUnsafeCell::new(Heap([0; HEAP_SIZE]));
static NEXT: AtomicUsize = AtomicUsize::new(0);
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// Allocate `size` bytes with power-of-two `align` from the static heap.
/// Exhaustion is a kernel bug and panics.
pub fn alloc_bytes(size: usize, align: usize) -> *mut u8 {
    assert!(align.is_power_of_two());
    let _guard = LOCK.lock();

    // SAFETY: the heap is static and only used through this allocator.
    let base = unsafe { (&*HEAP.get()).0.as_ptr() as usize };
    let mut next = NEXT.load(Ordering::Relaxed);
    if next == 0 {
        next = base;
    }
    let aligned = (next + align - 1) & !(align - 1);
    let end = aligned.checked_add(size).expect("heap overflow");
    assert!(end <= base + HEAP_SIZE, "out of memory");

    NEXT.store(end, Ordering::Relaxed);
    aligned as *mut u8
}
