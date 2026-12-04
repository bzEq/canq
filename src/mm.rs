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

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::alloc;
use crate::asid_alloc::{AsidAllocator, MAX_WORDS};
use crate::cpu::this_cpu;
use crate::frame_alloc::PhysFrame;
use crate::frames;
use crate::paging::{self, KernelMem};
use crate::paging_core::{
    pte_flags, pte_is_leaf, pte_pa, PageTable, PageTableMemory, PagingError, PteFlags, PAGE_SIZE,
    PTE_V,
};
use crate::refcount::RefCount;
use crate::sync::{IrqSpinLock, Mutex};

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
/// Fixed free-list capacity for reclaimed mmap VA ranges.
const MAX_MMAP_EXTENTS: usize = 64;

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

#[derive(Clone, Copy)]
struct MmapExtent {
    start: usize,
    pages: usize,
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
/// Test-only switch: verify every fork copy against the source page tables.
static VERIFY_FORK_COPY: AtomicBool = AtomicBool::new(false);

pub fn set_verify_fork_copy(enabled: bool) {
    VERIFY_FORK_COPY.store(enabled, Ordering::Release);
}

pub struct AddressSpace {
    root: usize,
    asid: u16,
    /// Task references.  Threads sharing an mm each hold one; the last
    /// release frees the root, user pages and ASID.
    refs: RefCount,
    /// Serializes whole `mmap`/`munmap`/`unmap` operations.  Unlike
    /// `MM_LOCK`, this can sleep, so a thread waiting for an overlapping
    /// range operation does not spin with IRQs disabled.
    mmap_lock: Mutex<()>,
    pub entry: usize,
    pub stack_top: usize,
    /// Next never-used VA for runtime `mmap`; freed ranges are additionally
    /// recorded in `mmap_free`.
    mmap_next: AtomicUsize,
    /// Reclaimed mmap VA extents (first-fit).  Guarded by `MM_LOCK`; `Cell`
    /// lets the shared `&self` mapping path update it without an `&mut`.
    mmap_free: [Cell<MmapExtent>; MAX_MMAP_EXTENTS],
    mmap_free_len: Cell<usize>,
    /// Harts that currently have this address space loaded (mm_cpumask).
    active: AtomicUsize,
}

/// Page-table memory used by fork: every table/leaf allocation consumes one
/// optional fault-injection budget slot.
struct ForkMem {
    inner: KernelMem,
    budget: Option<usize>,
}

impl ForkMem {
    fn new(budget: Option<usize>) -> Self {
        Self {
            inner: KernelMem,
            budget,
        }
    }

    fn consume(&mut self) -> bool {
        match self.budget {
            Some(0) => false,
            Some(n) => {
                self.budget = Some(n - 1);
                true
            }
            None => true,
        }
    }

    /// Allocate a fresh leaf frame and copy the source page into it.
    fn alloc_page(&mut self, src_pa: usize) -> Option<usize> {
        if !self.consume() {
            return None;
        }
        let frame = frames::alloc_frame()?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                src_pa as *const u8,
                frame.address() as *mut u8,
                PAGE_SIZE,
            );
        }
        Some(frame.address())
    }
}

impl PageTableMemory for ForkMem {
    fn alloc_table(&mut self) -> Option<usize> {
        if !self.consume() {
            return None;
        }
        self.inner.alloc_table()
    }

    fn read_pte(&self, table: usize, index: usize) -> u64 {
        self.inner.read_pte(table, index)
    }

    fn write_pte(&mut self, table: usize, index: usize, pte: u64) {
        self.inner.write_pte(table, index, pte);
    }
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
                    refs: RefCount::new(1),
                    mmap_lock: Mutex::new(()),
                    entry: 0,
                    stack_top: 0,
                    mmap_next: AtomicUsize::new(USER_MMAP_BASE),
                    mmap_free: [const { Cell::new(MmapExtent { start: 0, pages: 0 }) };
                        MAX_MMAP_EXTENTS],
                    mmap_free_len: Cell::new(0),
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

    /// Add a task reference.  Used by `clone` before handing the shared mm to
    /// a new task.
    pub fn retain(&self) {
        self.refs.retain();
    }

    /// Drop a task reference.  Returns `true` when this was the last one; the
    /// caller must then call `destroy` (after freeing its own resources) so
    /// that the address-space struct is not used after the root is freed.
    pub unsafe fn release(as_: *mut AddressSpace) -> bool {
        assert!(!as_.is_null());
        let as_ = unsafe { &*as_ };
        as_.refs.release()
    }

    pub fn active_mask(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub fn refs(&self) -> usize {
        self.refs.get()
    }

    /// Deep-copy this address space for `fork`.  Only valid for a
    /// single-threaded process (`refs == 1`); the caller is the sole user.
    /// Takes `mmap_lock` internally and returns a new, inactive address space
    /// with its own ASID.
    pub fn fork_copy(&self) -> Option<*mut AddressSpace> {
        self.fork_copy_impl(None)
    }

    /// Test entry point: fail the copy after `fail_after` page-table/page
    /// allocations, leaving the source untouched and rolling back the child.
    pub fn fork_copy_with_fail(&self, fail_after: usize) -> Option<*mut AddressSpace> {
        self.fork_copy_impl(Some(fail_after))
    }

    fn fork_copy_impl(&self, budget: Option<usize>) -> Option<*mut AddressSpace> {
        assert!(
            crate::cpu::irqs_enabled(),
            "fork_copy requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
        if self.refs() != 1 {
            return None;
        }

        let dst = AddressSpace::new()?;
        let mut mem = ForkMem::new(budget);
        let src_l1 = pte_pa(mem.read_pte(self.root, USER_ROOT_INDEX));
        if src_l1 != 0 {
            let dst_pt = PageTable::from_root(unsafe { (*dst).root });
            let mut i = 0;
            while i < 512 {
                let pte = mem.read_pte(src_l1, i);
                if pte & PTE_V != 0 {
                    assert!(!pte_is_leaf(pte), "2 MiB user huge page");
                    let src_l0 = pte_pa(pte);
                    let mut j = 0;
                    while j < 512 {
                        let leaf = mem.read_pte(src_l0, j);
                        if leaf & PTE_V != 0 {
                            assert!(pte_is_leaf(leaf), "non-leaf in L0 table");
                            let new_pa = match mem.alloc_page(pte_pa(leaf)) {
                                Some(pa) => pa,
                                None => {
                                    unsafe { AddressSpace::destroy(dst) };
                                    return None;
                                }
                            };
                            let va = USER_BASE + (i << 21) + (j << 12);
                            if dst_pt.copy_leaf(&mut mem, va, leaf, new_pa).is_err() {
                                let _ = frames::free_frame(PhysFrame::from_address(new_pa));
                                unsafe { AddressSpace::destroy(dst) };
                                return None;
                            }
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }

        unsafe {
            (*dst).entry = self.entry;
            (*dst).stack_top = self.stack_top;
            (*dst)
                .mmap_next
                .store(self.mmap_next.load(Ordering::Acquire), Ordering::Release);
            let len = self.mmap_free_len.get();
            let mut i = 0;
            while i < len {
                (*dst).mmap_free[i].set(self.mmap_free[i].get());
                i += 1;
            }
            (*dst).mmap_free_len.set(len);
        }
        if VERIFY_FORK_COPY.load(Ordering::Acquire) {
            self.verify_copy(dst);
        }
        Some(dst)
    }

    /// Test-only deep comparison of a forked address space: same mappings,
    /// flags and page contents, fresh leaf frames, no destination aliases,
    /// and identical mmap allocator state.
    fn verify_copy(&self, dst: *mut AddressSpace) {
        assert!(!dst.is_null());
        assert_eq!(unsafe { (*dst).refs() }, 1);
        assert_eq!(unsafe { (*dst).active.load(Ordering::Acquire) }, 0);
        assert_ne!(unsafe { (*dst).asid }, self.asid);
        let src_mem = KernelMem;
        let dst_mem = KernelMem;
        let src_l1 = pte_pa(src_mem.read_pte(self.root, USER_ROOT_INDEX));
        let dst_l1 = pte_pa(dst_mem.read_pte(unsafe { (*dst).root }, USER_ROOT_INDEX));
        let mut dst_pas = [0usize; 256];
        let mut count = 0usize;

        if src_l1 != 0 {
            let mut i = 0;
            while i < 512 {
                let pte = src_mem.read_pte(src_l1, i);
                if pte & PTE_V != 0 {
                    assert!(!pte_is_leaf(pte), "source huge page");
                    let src_l0 = pte_pa(pte);
                    let mut j = 0;
                    while j < 512 {
                        let leaf = src_mem.read_pte(src_l0, j);
                        if leaf & PTE_V != 0 {
                            assert!(pte_is_leaf(leaf), "source non-leaf");
                            let va = USER_BASE + (i << 21) + (j << 12);
                            let (pa, flags) = unsafe { (*dst).translate(va) }
                                .expect("fork_copy: destination mapping missing");
                            assert_eq!(flags, pte_flags(leaf), "fork_copy: flags changed");
                            assert_ne!(pa, pte_pa(leaf), "fork_copy: shared leaf frame");
                            let src_bytes = unsafe {
                                core::slice::from_raw_parts(pte_pa(leaf) as *const u8, PAGE_SIZE)
                            };
                            let dst_bytes = unsafe {
                                core::slice::from_raw_parts(pa as *const u8, PAGE_SIZE)
                            };
                            assert_eq!(src_bytes, dst_bytes, "fork_copy: content mismatch");
                            assert!(count < dst_pas.len(), "too many pages to verify");
                            assert!(
                                !dst_pas[..count].contains(&pa),
                                "fork_copy: duplicate destination frame"
                            );
                            dst_pas[count] = pa;
                            count += 1;
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }

        let mut dst_count = 0usize;
        if dst_l1 != 0 {
            let mut i = 0;
            while i < 512 {
                let pte = dst_mem.read_pte(dst_l1, i);
                if pte & PTE_V != 0 {
                    assert!(!pte_is_leaf(pte), "destination huge page");
                    let dst_l0 = pte_pa(pte);
                    let mut j = 0;
                    while j < 512 {
                        let leaf = dst_mem.read_pte(dst_l0, j);
                        if leaf & PTE_V != 0 {
                            assert!(pte_is_leaf(leaf), "destination non-leaf");
                            let pa = pte_pa(leaf);
                            assert!(
                                dst_pas[..count].contains(&pa),
                                "fork_copy: extra destination frame"
                            );
                            dst_count += 1;
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }
        assert_eq!(dst_count, count, "fork_copy: leaf count mismatch");
        assert_eq!(unsafe { (*dst).entry }, self.entry);
        assert_eq!(unsafe { (*dst).stack_top }, self.stack_top);
        assert_eq!(
            unsafe { (*dst).mmap_next.load(Ordering::Acquire) },
            self.mmap_next.load(Ordering::Acquire)
        );
        assert_eq!(
            unsafe { (*dst).mmap_free_len.get() },
            self.mmap_free_len.get()
        );
        let mut i = 0;
        while i < self.mmap_free_len.get() {
            let a = self.mmap_free[i].get();
            let b = unsafe { (*dst).mmap_free[i].get() };
            assert_eq!(a.start, b.start, "fork_copy: free-list start");
            assert_eq!(a.pages, b.pages, "fork_copy: free-list pages");
            i += 1;
        }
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
        assert!(
            crate::cpu::irqs_enabled(),
            "unmap requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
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

    /// Take `pages` from the first fitting free extent.  Caller holds
    /// `MM_LOCK`.
    fn take_free_extent(&self, pages: usize) -> Option<usize> {
        let len = self.mmap_free_len.get();
        let mut i = 0;
        while i < len {
            let extent = self.mmap_free[i].get();
            if extent.pages >= pages {
                let start = extent.start;
                if extent.pages == pages {
                    let last = len - 1;
                    if i != last {
                        self.mmap_free[i].set(self.mmap_free[last].get());
                    }
                    self.mmap_free_len.set(last);
                } else {
                    self.mmap_free[i].set(MmapExtent {
                        start: extent.start + pages * PAGE_SIZE,
                        pages: extent.pages - pages,
                    });
                }
                return Some(start);
            }
            i += 1;
        }
        None
    }

    /// Return a reclaimed mmap range, coalescing adjacent extents.  Caller
    /// holds `MM_LOCK`.  If the fixed table is full the range is leaked; the
    /// physical frames have already been freed.
    fn return_extent(&self, start: usize, pages: usize) {
        let mut start = start;
        let mut pages = pages;
        let mut len = self.mmap_free_len.get();
        let mut i = 0;
        while i < len {
            let extent = self.mmap_free[i].get();
            let extent_end = extent.start + extent.pages * PAGE_SIZE;
            let end = start + pages * PAGE_SIZE;
            if extent_end == start || end == extent.start {
                if extent_end == start {
                    start = extent.start;
                }
                pages += extent.pages;
                len -= 1;
                if i != len {
                    self.mmap_free[i].set(self.mmap_free[len].get());
                }
                self.mmap_free_len.set(len);
                i = 0; // rescan after coalescing
                continue;
            }
            i += 1;
        }
        if len < MAX_MMAP_EXTENTS {
            self.mmap_free[len].set(MmapExtent { start, pages });
            self.mmap_free_len.set(len + 1);
        }
    }

    /// Create `len` bytes of anonymous user memory.  A reclaimed extent from
    /// `munmap` is reused first (first-fit); otherwise the bump cursor is
    /// advanced.  The mapping is zeroed and RW NX, read-only NX, or RX
    /// according to `prot`; W|X is rejected.
    ///
    /// Another thread of the same mm can observe PTEs as they are installed,
    /// so a failed partial mapping is unmapped and shot down before its
    /// frames are freed.  Must be called with IRQs enabled in task context.
    pub fn mmap(&self, len: usize, prot: usize) -> Result<usize, MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "mmap requires IRQs enabled for rollback"
        );
        let _range = self.mmap_lock.lock();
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

        let from_free;
        let start;
        if let Some(free_start) = self.take_free_extent(pages) {
            start = free_start;
            from_free = true;
        } else {
            start = self.mmap_next.load(Ordering::Acquire);
            from_free = false;
        }

        let end = match start.checked_add(size) {
            Some(end) => end,
            None => {
                if from_free {
                    self.return_extent(start, pages);
                }
                return Err(MmapError::NoSpace);
            }
        };
        if end > USER_MMAP_LIMIT {
            if from_free {
                self.return_extent(start, pages);
            }
            return Err(MmapError::NoSpace);
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut mapped = 0;
        let mut error = None;
        while mapped < pages {
            let va = start + mapped * PAGE_SIZE;
            if pt.translate(&mem, va).is_some() {
                error = Some(MmapError::AddressInUse);
                break;
            }

            let frame = match frames::alloc_frame() {
                Some(frame) => frame,
                None => {
                    error = Some(MmapError::NoSpace);
                    break;
                }
            };
            let pa = frame.address();
            unsafe {
                core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
            }
            if pt.map(&mut mem, va, pa, flags).is_err() {
                let _ = frames::free_frame(frame);
                error = Some(MmapError::NoSpace);
                break;
            }
            mapped += 1;
        }

        if let Some(error) = error {
            drop(_guard);
            if mapped != 0 {
                self.rollback_mmap(start, mapped);
            }
            if from_free {
                let _guard = MM_LOCK.lock();
                self.return_extent(start, pages);
            }
            return Err(error);
        }

        if !from_free {
            self.mmap_next.store(end, Ordering::Release);
        }
        Ok(start)
    }

    /// Remove `len` bytes previously returned by `mmap`, free their frames,
    /// and return the VA range to the per-mm free-list for reuse.
    ///
    /// The range is split into `MAX_SHOOTDOWN_PAGES` batches; each batch is
    /// unmapped under `MM_LOCK`, shot down once, and only then are its frames
    /// freed.  Must be called with IRQs enabled in task context.
    pub fn munmap(&self, addr: usize, len: usize) -> Result<(), MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "munmap requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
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

        // Validate the whole range before freeing anything.  A concurrent
        // double-munmap from another thread may still race after this check;
        // the per-chunk unmap path handles NotMapped without panicking.
        let pt = PageTable::from_root(self.root);
        {
            let mem = KernelMem;
            let mut i = 0;
            while i < pages {
                if pt.translate(&mem, addr + i * PAGE_SIZE).is_none() {
                    return Err(MmapError::NotMapped);
                }
                i += 1;
            }
        }

        let mut mem = KernelMem;
        let mut done = 0;
        while done < pages {
            let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
            let chunk_start = addr + done * PAGE_SIZE;
            let mut old_ptes = [0u64; paging::MAX_SHOOTDOWN_PAGES];
            let mut unmapped = 0;
            let mask;
            {
                let _guard = MM_LOCK.lock();
                let me = this_cpu().id as usize;
                mask = self.active_mask() | (1usize << me);
                let mut i = 0;
                while i < n {
                    let va = chunk_start + i * PAGE_SIZE;
                    match pt.unmap(&mut mem, va) {
                        Ok(old) => {
                            old_ptes[i] = old;
                            unmapped += 1;
                            i += 1;
                        }
                        Err(_) => break,
                    }
                }
            }

            if unmapped != 0 {
                paging::shootdown_range(chunk_start, unmapped, self.asid, mask);
                let mut i = 0;
                while i < unmapped {
                    let frame = PhysFrame::from_address(pte_pa(old_ptes[i]));
                    assert!(
                        frames::free_frame(frame).is_ok(),
                        "mmap frame double free: {:#x}",
                        frame.address()
                    );
                    i += 1;
                }
            }
            if unmapped != n {
                // A concurrent munmap raced us.  The pages we did remove are
                // already flushed and freed; leave the VA extent alone.
                return Err(MmapError::NotMapped);
            }
            done += n;
        }

        {
            let _guard = MM_LOCK.lock();
            self.return_extent(addr, pages);
            self.reclaim_empty_tables(addr, pages);
        }
        Ok(())
    }

    /// Roll back a partially installed mmap.  The range may have been visible
    /// to other threads of the same mm, so remove the PTEs and shoot them down
    /// before freeing the frames.
    ///
    /// Must be called with IRQs enabled and without `MM_LOCK`.
    fn rollback_mmap(&self, start: usize, pages: usize) {
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut done = 0;
        while done < pages {
            let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
            let chunk_start = start + done * PAGE_SIZE;
            let mut old_ptes = [0u64; paging::MAX_SHOOTDOWN_PAGES];
            let mut valid = 0u64;
            let mask;
            {
                let _guard = MM_LOCK.lock();
                let me = this_cpu().id as usize;
                mask = self.active_mask() | (1usize << me);
                let mut i = 0;
                while i < n {
                    let va = chunk_start + i * PAGE_SIZE;
                    if let Ok(old) = pt.unmap(&mut mem, va) {
                        old_ptes[i] = old;
                        valid |= 1u64 << i;
                    }
                    i += 1;
                }
            }
            if valid != 0 {
                // Flush the whole chunk: a concurrent munmap may have removed
                // some entries, and flushing an absent VA is harmless.
                paging::shootdown_range(chunk_start, n, self.asid, mask);
                let mut i = 0;
                while i < n {
                    if valid & (1u64 << i) != 0 {
                        let frame = PhysFrame::from_address(pte_pa(old_ptes[i]));
                        assert!(
                            frames::free_frame(frame).is_ok(),
                            "mmap rollback double free: {:#x}",
                            frame.address()
                        );
                    }
                    i += 1;
                }
            }
            done += n;
        }

        let _guard = MM_LOCK.lock();
        self.reclaim_empty_tables(start, pages);
    }

    /// Release empty L0/L1 page-table frames covering a just-unmapped range.
    /// The caller holds `mmap_lock` and `MM_LOCK`.  If another hart still has
    /// this mm loaded, leave the empty tables for `destroy`; a remote page
    /// walk may still be reading them.
    fn reclaim_empty_tables(&self, start: usize, pages: usize) {
        let me = this_cpu().id as usize;
        if self.active_mask() & !(1usize << me) != 0 {
            return;
        }

        let mut mem = KernelMem;
        let l1 = pte_pa(mem.read_pte(self.root, USER_ROOT_INDEX));
        if l1 == 0 {
            return;
        }

        let first = start >> 21;
        let last = (start + pages * PAGE_SIZE - 1) >> 21;
        let mut l1_index = first;
        while l1_index <= last {
            let idx = l1_index & 0x1ff;
            let pte = mem.read_pte(l1, idx);
            if pte & PTE_V != 0 {
                assert!(!pte_is_leaf(pte), "2 MiB user huge page");
                let l0 = pte_pa(pte);
                let mut empty = true;
                let mut j = 0;
                while j < 512 {
                    if mem.read_pte(l0, j) & PTE_V != 0 {
                        empty = false;
                        break;
                    }
                    j += 1;
                }
                if empty {
                    mem.write_pte(l1, idx, 0);
                    let table = PhysFrame::from_address(l0);
                    assert!(
                        frames::free_frame(table).is_ok(),
                        "user L0 table double free: {:#x}",
                        table.address()
                    );
                }
            }
            l1_index += 1;
        }

        let mut l1_empty = true;
        let mut i = 0;
        while i < 512 {
            if mem.read_pte(l1, i) & PTE_V != 0 {
                l1_empty = false;
                break;
            }
            i += 1;
        }
        if l1_empty {
            mem.write_pte(self.root, USER_ROOT_INDEX, 0);
            let table = PhysFrame::from_address(l1);
            assert!(
                frames::free_frame(table).is_ok(),
                "user L1 table double free: {:#x}",
                table.address()
            );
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
        as_.refs.clear();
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
