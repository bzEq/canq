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

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::alloc;
use crate::asid_alloc::{AsidAllocator, MAX_WORDS};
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

/// Runtime `mmap` window (well above the image and stack).
pub const USER_MMAP_BASE: usize = USER_BASE + 0x0400_0000;
pub const USER_MMAP_LIMIT: usize = USER_BASE + 0x3f00_0000;
/// Bound one `mmap` call to 1 MiB so a bad length cannot exhaust frames in
/// one syscall.
pub const MAX_MMAP_PAGES: usize = 256;

const _: () = assert!(USER_BASE == (USER_ROOT_INDEX << 30));
const _: () = assert!(USER_LIMIT <= ((USER_ROOT_INDEX + 1) << 30));
const _: () = assert!(USER_MMAP_BASE > USER_STACK_TOP);
const _: () = assert!(USER_MMAP_LIMIT > USER_MMAP_BASE && USER_MMAP_LIMIT <= USER_LIMIT);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MmapError {
    Invalid,
    NoSpace,
    AddressInUse,
    NotMapped,
}

const PROT_WRITE: usize = 1 << 1;
const PROT_EXEC: usize = 1 << 2;

fn prot_flags(prot: usize) -> Result<PteFlags, MmapError> {
    // PROT_READ (1) is implicit in every PTE we install.  PROT_NONE is not
    // supported yet (Sv39 has no accessible leaf without R/W/X).
    if prot == 0 || prot & !0x7 != 0 {
        return Err(MmapError::Invalid);
    }
    let write = prot & PROT_WRITE != 0;
    let exec = prot & PROT_EXEC != 0;
    if write && exec {
        return Err(MmapError::Invalid); // W^X
    }
    if exec {
        Ok(PteFlags::user_rx())
    } else if write {
        Ok(PteFlags::user_rw())
    } else {
        Ok(PteFlags::user_ro())
    }
}

/// ASID 0 is reserved for the shared kernel address space.  Freed ASIDs are
/// reusable because every hart flushes a non-zero ASID when it switches away
/// from that address space, and `destroy` asserts that no hart has it active.
static ASIDS: IrqSpinLock<AsidAllocator<MAX_WORDS>> = IrqSpinLock::new(AsidAllocator::new());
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
    /// Next free VA for runtime `mmap`.  This is a bump allocator: `munmap`
    /// frees frames but does not reclaim VA space yet.
    mmap_next: AtomicUsize,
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

        let asid = match alloc_asid() {
            Some(asid) => asid,
            None => {
                // Do not leak the root frame when the ASID space is full.
                let _ = frames::free_frame(root_frame);
                return None;
            }
        };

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
                    mmap_next: AtomicUsize::new(USER_MMAP_BASE),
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

    /// Map a fresh user page before it becomes visible to U-mode.  Replacing
    /// an existing mapping must go through `unmap`/shootdown first.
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

    /// Create `len` bytes of anonymous user memory at the next bump-allocated
    /// VA.  The mapping is zeroed and RW NX, read-only NX, or RX according to
    /// `prot`; W|X is rejected.
    ///
    /// The mapping is not visible to U-mode until the syscall returns, so a
    /// failure can be rolled back without a TLB shootdown.
    pub fn mmap(&self, len: usize, prot: usize) -> Result<usize, MmapError> {
        let flags = prot_flags(prot)?;
        if len == 0 || len > MAX_MMAP_PAGES * PAGE_SIZE {
            return Err(MmapError::Invalid);
        }
        let pages = (len + PAGE_SIZE - 1) / PAGE_SIZE;
        let size = pages * PAGE_SIZE;

        // Serialize the bump pointer and page-table changes with address-space
        // activation and munmap.  The lock is held across frame allocation;
        // mmap is not a latency-critical path.
        let _guard = MM_LOCK.lock();
        let start = self.mmap_next.load(Ordering::Acquire);
        let end = start.checked_add(size).ok_or(MmapError::NoSpace)?;
        if end > USER_MMAP_LIMIT {
            return Err(MmapError::NoSpace);
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut mapped = 0;
        while mapped < pages {
            let va = start + mapped * PAGE_SIZE;
            if pt.translate(&mem, va).is_some() {
                self.cleanup_mmap(start, mapped);
                return Err(MmapError::AddressInUse);
            }

            let frame = match frames::alloc_frame() {
                Some(frame) => frame,
                None => {
                    self.cleanup_mmap(start, mapped);
                    return Err(MmapError::NoSpace);
                }
            };
            let pa = frame.address();
            unsafe {
                core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
            }
            if pt.map(&mut mem, va, pa, flags).is_err() {
                let _ = frames::free_frame(frame);
                self.cleanup_mmap(start, mapped);
                return Err(MmapError::NoSpace);
            }
            mapped += 1;
        }

        self.mmap_next.store(end, Ordering::Release);
        Ok(start)
    }

    /// Remove `len` bytes previously returned by `mmap` and free their
    /// frames.  The VA range is not reclaimed (the mmap cursor is a bump
    /// allocator); only the physical memory is returned.
    ///
    /// Must be called with IRQs enabled in task context: each page uses the
    /// per-mm TLB shootdown.
    pub fn munmap(&self, addr: usize, len: usize) -> Result<(), MmapError> {
        if len == 0 || len > USER_MMAP_LIMIT - USER_MMAP_BASE || addr % PAGE_SIZE != 0 {
            return Err(MmapError::Invalid);
        }
        let pages = (len + PAGE_SIZE - 1) / PAGE_SIZE;
        let size = pages * PAGE_SIZE;
        let end = addr.checked_add(size).ok_or(MmapError::Invalid)?;
        let next = self.mmap_next.load(Ordering::Acquire);
        if addr < USER_MMAP_BASE || end > next {
            return Err(MmapError::Invalid);
        }

        // Validate the whole range before freeing anything.
        let pt = PageTable::from_root(self.root);
        let mem = KernelMem;
        let mut i = 0;
        while i < pages {
            if pt.translate(&mem, addr + i * PAGE_SIZE).is_none() {
                return Err(MmapError::NotMapped);
            }
            i += 1;
        }

        i = 0;
        while i < pages {
            let va = addr + i * PAGE_SIZE;
            let old = self.unmap(va).map_err(|_| MmapError::NotMapped)?;
            let frame = PhysFrame::from_address(pte_pa(old));
            assert!(
                frames::free_frame(frame).is_ok(),
                "mmap frame double free: {:#x}",
                frame.address()
            );
            i += 1;
        }
        Ok(())
    }

    /// Roll back a partially created mmap.  The caller holds `MM_LOCK` and
    /// the range was never returned to U-mode, so no shootdown is needed.
    fn cleanup_mmap(&self, start: usize, pages: usize) {
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut i = 0;
        while i < pages {
            if let Ok(old) = pt.unmap(&mut mem, start + i * PAGE_SIZE) {
                let frame = PhysFrame::from_address(pte_pa(old));
                let _ = frames::free_frame(frame);
            }
            i += 1;
        }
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
        // The last switch away flushed this ASID and cleared the hart's
        // active bit; other harts did the same (active == 0 above).  The
        // ASID can now be reused safely.
        free_asid(as_.asid);
        as_.root = 0;
        as_.asid = 0;
    }
}

fn alloc_asid() -> Option<u16> {
    ASIDS.lock().alloc()
}

fn free_asid(asid: u16) {
    ASIDS
        .lock()
        .free(asid)
        .expect("double-free or invalid ASID");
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
