//! VMALLOC space for large kernel heap chunks.
//!
//! Sv39 keeps a 1 GiB window in the high canonical half for kernel virtual
//! allocations.  The window is one top-level (VPN2) table, which is created
//! before any user address space so every process shares later mappings.
//! It is disjoint from the identity-mapped RAM and the low-half user window,
//! so a large chunk can span physically discontiguous frames.  Virtual
//! addresses are never reused; a freed mapping can leave stale TLB entries
//! behind harmlessly because no later mapping uses that address.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::paging;
use crate::paging_core::{PteFlags, PAGE_SIZE};
use crate::sync::IrqSpinLock;

pub const VMALLOC_BASE: usize = 0xffff_ffc0_0000_0000;
pub const VMALLOC_SIZE: usize = 1024 * 1024 * 1024;
pub const VMALLOC_END: usize = VMALLOC_BASE + VMALLOC_SIZE;

const FIRST_FREE: usize = VMALLOC_BASE + PAGE_SIZE;
const _: () = assert!(VMALLOC_SIZE <= 1 << 30);
const _: () = assert!(((VMALLOC_BASE >> 30) & 0x1ff) != crate::mm::USER_ROOT_INDEX);

static NEXT: AtomicUsize = AtomicUsize::new(FIRST_FREE);
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// Create the shared VMALLOC top-level table before user address spaces are
/// cloned.  The mapped guard page is never reused and keeps the table alive.
pub fn init_root() {
    let frame = crate::frames::alloc_frame().expect("VMALLOC guard frame");
    paging::map_page(VMALLOC_BASE, frame.address(), PteFlags::kernel_rw())
        .expect("map VMALLOC guard");
    paging::flush_page(VMALLOC_BASE);
}

/// Map `size` bytes of fresh frames into VMALLOC and return a pointer whose
/// address is aligned to `align`.  One extra writable header page lies
/// directly below the returned pointer for the slab chunk metadata.
pub fn alloc(size: usize, align: usize) -> Option<*mut u8> {
    if size == 0 {
        return None;
    }
    let align = align.max(PAGE_SIZE);
    assert!(align.is_power_of_two(), "VMALLOC alignment");

    let _guard = LOCK.lock();
    let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
    let next = NEXT.load(Ordering::Acquire);
    let start = next.checked_add(PAGE_SIZE)?;
    let data = start.checked_add(align - 1)? & !(align - 1);
    let header = data.checked_sub(PAGE_SIZE)?;
    let end = data.checked_add(pages.checked_mul(PAGE_SIZE)?)?;
    if end > VMALLOC_END {
        return None;
    }
    NEXT.store(end, Ordering::Release);

    let total = pages + 1;
    let mut mapped = 0;
    while mapped < total {
        let va = header + mapped * PAGE_SIZE;
        let Some(frame) = crate::frames::alloc_frame() else {
            unsafe { rollback(header, mapped) };
            return None;
        };
        if paging::map_page(va, frame.address(), PteFlags::kernel_rw()).is_err() {
            let _ = crate::frames::free_frame(frame);
            unsafe { rollback(header, mapped) };
            return None;
        }
        paging::flush_page(va);
        mapped += 1;
    }
    Some(data as *mut u8)
}

/// Unmap and free a range returned by [`alloc`].
///
/// # Safety
/// The range must have been allocated with the same `size`, and no CPU may
/// access it afterwards.  The caller must run in the kernel address space.
pub unsafe fn free(data: *mut u8, size: usize) {
    if size == 0 {
        return;
    }
    let _guard = LOCK.lock();
    let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
    let header = data as usize - PAGE_SIZE;
    let mut i = 0;
    while i < pages + 1 {
        let va = header + i * PAGE_SIZE;
        let pa = paging::unmap_page_local(va).expect("VMALLOC free of unmapped page");
        crate::frames::free_frame(crate::frame_alloc::PhysFrame::from_address(pa))
            .expect("VMALLOC free frame");
        i += 1;
    }
}

unsafe fn rollback(header: usize, mapped: usize) {
    let mut i = 0;
    while i < mapped {
        let va = header + i * PAGE_SIZE;
        if let Ok(pa) = paging::unmap_page_local(va) {
            let _ = crate::frames::free_frame(crate::frame_alloc::PhysFrame::from_address(pa));
        }
        i += 1;
    }
}

/// Boot-time sanity check that the window is canonical and disjoint from the
/// identity-mapped RAM used by this port.
pub fn self_test() {
    assert!(crate::paging_core::is_canonical(VMALLOC_BASE));
    assert!(crate::paging_core::is_canonical(VMALLOC_END - 1));
    assert!(VMALLOC_BASE > crate::frames::MEMORY_END);
    assert_eq!(VMALLOC_BASE % PAGE_SIZE, 0);
    assert_eq!(
        (VMALLOC_BASE >> 30) & 0x1ff,
        ((VMALLOC_END - 1) >> 30) & 0x1ff,
        "VMALLOC must stay inside one shared Sv39 top-level entry"
    );
}
