//! Per-process Sv39 address spaces.
//!
//! Every process gets a private root page table.  The shared kernel mappings
//! (root entries 0 and 2: devices and RAM) are copied into it, so the kernel
//! keeps running identity-mapped while user code executes.  The user window
//! is root entry 4 (4 GiB .. 5 GiB), which the kernel page table leaves
//! empty; user leaf PTEs carry the U bit, kernel PTEs do not.
//!
//! Address-space switches use a non-zero ASID (ASID 0 is the kernel).  On a
//! switch away the old ASID is flushed and the hart is removed from the
//! process's active mask; on a switch in the hart is added.  TLB shootdown
//! for a process therefore targets exactly the harts in that mask.

use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use crate::alloc;
use crate::cpu::this_cpu;
use crate::frame_alloc::PhysFrame;
use crate::frames;
use crate::paging::{self, KernelMem};
use crate::paging_core::{
    pte_is_leaf, pte_pa, PageTable, PageTableMemory, PagingError, PteFlags, PAGE_SIZE, PTE_V,
};
use crate::sync::IrqSpinLock;

/// User mappings live in this 1 GiB window (root entry 4).
pub const USER_BASE: usize = 0x1_0000_0000;
pub const USER_LIMIT: usize = USER_BASE + 0x4000_0000;
pub const USER_ROOT_INDEX: usize = USER_BASE >> 30;
pub const USER_STACK_TOP: usize = USER_BASE + 0x0100_0000;
pub const USER_STACK_PAGES: usize = 4;
/// Scratch VA used by the per-mm shootdown test.
pub const USER_SCRATCH_VA: usize = USER_BASE + 0x00a0_0000;

const _: () = assert!(USER_BASE == (USER_ROOT_INDEX << 30));
const _: () = assert!(USER_LIMIT <= ((USER_ROOT_INDEX + 1) << 30));

/// ASID 0 is reserved for the shared kernel address space.
static NEXT_ASID: AtomicU16 = AtomicU16::new(1);
static REAPED: AtomicUsize = AtomicUsize::new(0);

/// Serializes address-space activation with PTE removal and the active-mask
/// snapshot.  It is a leaf lock: it is never held while waiting for a
/// shootdown acknowledgement.
static MM_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

pub struct AddressSpace {
    root: usize,
    asid: u16,
    pub entry: usize,
    pub stack_top: usize,
    /// Harts that currently have this address space loaded (mm_cpumask).
    active: AtomicUsize,
}

impl AddressSpace {
    /// Allocate a root table, copy the kernel's root entries into it, and
    /// leave the user window empty.  Must run after `paging::init()`.
    pub fn new() -> Option<*mut AddressSpace> {
        let root_frame = frames::alloc_frame()?;
        let root = root_frame.address();
        unsafe {
            core::ptr::write_bytes(root as *mut u8, 0, PAGE_SIZE);
        }

        let kroot = paging::kernel_root();
        assert!(kroot != 0, "address space created before paging init");
        let mut mem = KernelMem;
        assert_eq!(
            mem.read_pte(kroot, USER_ROOT_INDEX),
            0,
            "kernel uses the user root slot"
        );
        for i in 0..512 {
            if i == USER_ROOT_INDEX {
                continue;
            }
            let pte = mem.read_pte(kroot, i);
            if pte != 0 {
                mem.write_pte(root, i, pte);
            }
        }

        let asid = NEXT_ASID.fetch_add(1, Ordering::Relaxed);
        assert!(asid != 0, "ASID space exhausted");

        let p = alloc::alloc_bytes(
            core::mem::size_of::<AddressSpace>(),
            core::mem::align_of::<AddressSpace>(),
        ) as *mut AddressSpace;
        unsafe {
            core::ptr::write(
                p,
                AddressSpace {
                    root,
                    asid,
                    entry: 0,
                    stack_top: 0,
                    active: AtomicUsize::new(0),
                },
            );
        }
        Some(p)
    }

    #[allow(dead_code)]
    pub fn root(&self) -> usize {
        self.root
    }

    pub fn asid(&self) -> u16 {
        self.asid
    }

    pub fn active_mask(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Map a user page.  Call before the address space is loaded on any hart
    /// (runtime mappings would need their own shootdown).
    pub fn map(&self, va: usize, pa: usize, flags: PteFlags) -> Result<(), PagingError> {
        assert!(va >= USER_BASE && va < USER_LIMIT, "user VA outside window");
        assert!(flags.user(), "user mapping without PTE_U");
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        pt.map(&mut mem, va, pa, flags)
    }

    /// Unmap a user page and shoot down the translation on every hart that
    /// has this address space loaded (plus the initiator).
    ///
    /// Must be called in task context with IRQs enabled.  The caller may
    /// free the frame only after this returns.
    pub fn unmap(&self, va: usize) -> Result<u64, PagingError> {
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let me = this_cpu().id as usize;

        // The PTE update and the active-mask snapshot are atomic with
        // respect to switch_to().  A hart that switches in after this
        // critical section sees the new PTE and, because it flushed the ASID
        // when it switched out, has no stale translation to reuse.
        let old;
        let mask;
        {
            let _guard = MM_LOCK.lock();
            old = pt.unmap(&mut mem, va)?;
            mask = self.active_mask() | (1usize << me);
        }

        paging::shootdown(va, self.asid, mask);
        Ok(old)
    }

    pub fn translate(&self, va: usize) -> Option<(usize, PteFlags)> {
        let pt = PageTable::from_root(self.root);
        pt.translate(&KernelMem, va)
    }

    /// Free every user leaf page and page-table frame, then the root.  The
    /// address space must be inactive and its struct is left zeroed.
    pub unsafe fn destroy(as_: *mut AddressSpace) {
        assert!(!as_.is_null());
        let as_ = &mut *as_;
        assert_eq!(as_.active.load(Ordering::Acquire), 0, "destroy active mm");
        assert!(as_.asid != 0, "destroy kernel mm");
        paging::flush_asid(as_.asid);

        let mem = KernelMem;
        let l1 = pte_pa(mem.read_pte(as_.root, USER_ROOT_INDEX));
        if l1 != 0 {
            for i in 0..512 {
                let pte = mem.read_pte(l1, i);
                if pte & PTE_V == 0 {
                    continue;
                }
                assert!(!pte_is_leaf(pte), "2 MiB user huge page");
                let l0 = pte_pa(pte);
                for j in 0..512 {
                    let leaf = mem.read_pte(l0, j);
                    if leaf & PTE_V == 0 {
                        continue;
                    }
                    assert!(pte_is_leaf(leaf), "non-leaf in L0 table");
                    let frame = PhysFrame::from_address(pte_pa(leaf));
                    assert!(
                        frames::free_frame(frame).is_ok(),
                        "user page double free: {:#x}",
                        frame.address()
                    );
                }
                let table = PhysFrame::from_address(l0);
                assert!(
                    frames::free_frame(table).is_ok(),
                    "user L0 table double free: {:#x}",
                    table.address()
                );
            }
            let table = PhysFrame::from_address(l1);
            assert!(
                frames::free_frame(table).is_ok(),
                "user L1 table double free: {:#x}",
                table.address()
            );
        }

        let root = PhysFrame::from_address(as_.root);
        assert!(
            frames::free_frame(root).is_ok(),
            "user root double free: {:#x}",
            root.address()
        );
        as_.root = 0;
        as_.asid = 0;
    }
}

pub fn reaped_count() -> usize {
    REAPED.load(Ordering::Acquire)
}

pub(crate) fn note_reaped() {
    REAPED.fetch_add(1, Ordering::Release);
}

/// Switch `satp` from `prev` to `next`.  Null means the shared kernel
/// address space.  Called from `schedule()` with IRQs disabled.
pub fn switch_to(prev: *mut AddressSpace, next: *mut AddressSpace) {
    if prev == next {
        return;
    }
    debug_assert!(!crate::cpu::irqs_enabled());

    let me = this_cpu().id as usize;
    let bit = 1usize << me;

    let _guard = MM_LOCK.lock_raw();

    if !prev.is_null() {
        let old = unsafe { &*prev };
        // Flush only this process's ASID; the shared kernel mappings are
        // global and must stay cached.
        paging::flush_asid(old.asid);
        old.active.fetch_and(!bit, Ordering::Release);
    }

    if next.is_null() {
        paging::load_as(paging::kernel_root(), 0);
    } else {
        let new = unsafe { &*next };
        paging::load_as(new.root, new.asid);
        new.active.fetch_or(bit, Ordering::Release);
    }
}
