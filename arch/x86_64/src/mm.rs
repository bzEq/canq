//! Minimal x86_64 address-space core: VMAs, fork-copy and COW faults.
//!
//! This is the first port of the platform-neutral address-space logic onto
//! the x86 page tables.  It intentionally handles 4 KiB user mappings only;
//! VFS, signals, ASIDs and TLB shootdowns arrive with the core kernel port.

use core::cell::Cell;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use canq_common::fork_copy::{copy_pages, ForkBackend, Prepare, PreparedPage};
use canq_kernel_core::vma::{Region, VmaTable};

use crate::percpu;
use crate::sync::{IrqSpinLock, SyncUnsafeCell};

use crate::addr::{HHDM_BASE, USER_BRK_LIMIT, USER_MMAP_BASE, USER_MMAP_LIMIT, USER_TOP};
use crate::frames;
use crate::page_table::{
    align_up, copy_kernel_half, protect_4k, remap_4k, teardown_user, unmap_4k, walk, zero_frame,
    FrameSource, PageTableBuilder, PAGE_SIZE, PTE_ADDR_MASK, PTE_COW, PTE_NX, PTE_PCD, PTE_PRESENT,
    PTE_PWT, PTE_USER, PTE_WRITE,
};

pub const MAX_VMAS: usize = 2048;

/// Scratch space for range removal, serialized by `MM_LOCK`.  Keeping it out
/// of the per-call stack avoids a 48 KiB temporary in every unmap.
static VMA_SCRATCH: IrqSpinLock<[Cell<Vma>; MAX_VMAS]> =
    IrqSpinLock::new([const { Cell::new(Vma::EMPTY) }; MAX_VMAS]);

/// Serializes page-table and VMA mutation across every address space.
///
/// A single lock is enough for this kernel and is easy to audit: a COW fault,
/// fork copy, unmap, map and user copy never observe each other's partially
/// updated page tables.  It is a reentrant lock because public operations
/// call each other (for example `mmap_file_at` calls `unmap_range`).
///
/// Interrupts stay disabled while the lock is held, but a waiter enables
/// them.  A waiter can therefore acknowledge a cross-CPU TLB shootdown that
/// the holder is waiting for; without that, `tlb::invalidate` and this lock
/// would deadlock against each other.
struct MmLock {
    owner: AtomicUsize,
    depth: AtomicUsize,
}

const MM_LOCK_FREE: usize = usize::MAX;

impl MmLock {
    const fn new() -> Self {
        Self {
            owner: AtomicUsize::new(MM_LOCK_FREE),
            depth: AtomicUsize::new(0),
        }
    }

    fn lock(&'static self) -> MmLockGuard {
        let flags = unsafe { crate::cpu::interrupt_save_disable() };
        // Identify the owner by task index, not by CPU index.  A waiter
        // enables interrupts and can be preempted while spinning; the
        // scheduler may then move it to another CPU.  A CPU-index owner
        // would become stale and leave every CPU spinning forever.
        let owner = unsafe { crate::percpu::current_task() };
        if self.owner.load(Ordering::Acquire) == owner {
            self.depth.fetch_add(1, Ordering::Relaxed);
            return MmLockGuard {
                lock: self,
                nested: true,
                flags,
            };
        }

        // The holder may be waiting for this CPU to acknowledge a TLB
        // shootdown.  Let interrupts through while spinning.
        crate::cpu::interrupts_enable();
        while self
            .owner
            .compare_exchange_weak(MM_LOCK_FREE, owner, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        crate::cpu::interrupts_disable();
        self.depth.store(1, Ordering::Relaxed);
        MmLockGuard {
            lock: self,
            nested: false,
            flags,
        }
    }
}

struct MmLockGuard {
    lock: &'static MmLock,
    nested: bool,
    flags: u64,
}

impl Drop for MmLockGuard {
    fn drop(&mut self) {
        if self.nested {
            self.lock.depth.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        self.lock.depth.store(0, Ordering::Relaxed);
        self.lock.owner.store(MM_LOCK_FREE, Ordering::Release);
        unsafe {
            crate::cpu::interrupt_restore(self.flags);
        }
    }
}

static MM_LOCK: MmLock = MmLock::new();

/// Clear a stale lock left behind by `task`.  A task must never leave an
/// `MM_LOCK` critical section without dropping its guard; a forced thread
/// exit used to abandon the guard on the kernel stack, after which every
/// user copy on every CPU spun forever.  Recover instead of freezing the
/// machine and report whether anything was released.
pub fn release_lock_owner(task: usize) -> bool {
    if MM_LOCK.owner.load(Ordering::Acquire) != task {
        return false;
    }
    MM_LOCK.depth.store(0, Ordering::Relaxed);
    MM_LOCK.owner.store(MM_LOCK_FREE, Ordering::Release);
    true
}

const MAX_DEFERRED: usize = 128;

/// Address spaces that became unreachable while a scheduler or process-table
/// lock was held.  Destroying them there would take `MM_LOCK` with interrupts
/// disabled, which can deadlock with a TLB shootdown, so the release is
/// deferred until the caller is back in a sleepable context.
static DEFERRED: SyncUnsafeCell<[usize; MAX_DEFERRED]> =
    SyncUnsafeCell::new([0; MAX_DEFERRED]);
static DEFERRED_LEN: AtomicUsize = AtomicUsize::new(0);
static DEFERRED_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static DEFER_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// Queue an address space for destruction.  Must be called outside
/// `AddressSpace::destroy`; the actual release happens in [`run_deferred`].
///
/// # Safety
/// The address space must no longer be reachable by any task.
pub unsafe fn defer_destroy(aspace: *mut AddressSpace) {
    if aspace.is_null() {
        return;
    }
    let _guard = DEFER_LOCK.lock();
    let len = DEFERRED_LEN.load(Ordering::Relaxed);
    assert!(len < MAX_DEFERRED, "too many deferred address spaces");
    (*DEFERRED.get())[len] = aspace as usize;
    DEFERRED_LEN.store(len + 1, Ordering::Release);
}

/// Is a deferred address space queued or currently being torn down?
pub fn deferred_busy() -> bool {
    DEFERRED_LEN.load(Ordering::Acquire) != 0
        || DEFERRED_ACTIVE.load(Ordering::Acquire) != 0
}

/// Destroy queued address spaces.  Call without holding the scheduler,
/// process-table or address-space lock, from a context where interrupts may
/// be enabled while waiting for `MM_LOCK`.
pub unsafe fn run_deferred() {
    loop {
        let aspace = {
            let _guard = DEFER_LOCK.lock();
            let len = DEFERRED_LEN.load(Ordering::Acquire);
            if len == 0 {
                return;
            }
            let aspace = (*DEFERRED.get())[len - 1];
            DEFERRED_LEN.store(len - 1, Ordering::Release);
            aspace
        };
        DEFERRED_ACTIVE.fetch_add(1, Ordering::AcqRel);
        (*(aspace as *mut AddressSpace)).destroy();
        DEFERRED_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;

#[derive(Clone, Copy)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
}

impl Vma {
    const EMPTY: Self = Self {
        start: 0,
        end: 0,
        prot: 0,
    };
}

impl Region for Vma {
    const EMPTY: Self = Self {
        start: 0,
        end: 0,
        prot: 0,
    };

    fn start(&self) -> usize {
        self.start as usize
    }

    fn end(&self) -> usize {
        self.end as usize
    }

    fn with_range(&self, start: usize, end: usize) -> Self {
        Self {
            start: start as u64,
            end: end as u64,
            prot: self.prot,
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        self.prot == other.prot
    }
}

/// Fork page-copy adapter for 4-level paging.  The caller holds `MM_LOCK`
/// for the whole copy; this type only performs the x86 walk, protect and
/// child-map operations in the shared loop's order.
struct ForkOps<'a, 'b> {
    source: &'a AddressSpace,
    child: PageTableBuilder<'b>,
}

impl ForkBackend for ForkOps<'_, '_> {
    type Leaf = u64;

    fn prepare_page(&mut self, va: usize) -> Prepare<u64> {
        let Some(mapping) = (unsafe { walk(self.source.root, va as u64, HHDM_BASE) }) else {
            return Prepare::Skip;
        };
        if mapping.level != 1 {
            panic!("fork_copy: huge user page");
        }
        let pa = mapping.phys & PTE_ADDR_MASK;
        let flags = mapping.flags;
        if frames::share_frame(pa).is_err() {
            // Device or MMIO mapping: not a tracked frame, so share the
            // physical page unchanged.
            return Prepare::Ready(PreparedPage {
                pa: pa as usize,
                leaf: flags,
                shared: false,
            });
        }

        let child_flags = if flags & PTE_WRITE != 0 {
            let cow_flags = (flags & !PTE_WRITE) | PTE_COW;
            if protect_4k(self.source.root, va as u64, HHDM_BASE, cow_flags).is_none() {
                let _ = frames::free_frame(pa);
                return Prepare::Failed;
            }
            cow_flags
        } else {
            flags
        };
        Prepare::Ready(PreparedPage {
            pa: pa as usize,
            leaf: child_flags,
            shared: true,
        })
    }

    fn map_child(&mut self, va: usize, page: PreparedPage<u64>) -> bool {
        self.child
            .map_4k(va as u64, page.pa as u64, page.leaf);
        true
    }

    fn release_frame(&mut self, pa: usize) {
        let _ = frames::free_frame(pa as u64);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryStats {
    pub vm_bytes: u64,
    pub rss_bytes: u64,
}

pub struct AddressSpace {
    pub root: u64,
    vmas: VmaTable<Vma, MAX_VMAS>,
    /// Current program break, or 0 when the image does not use `brk`.
    pub brk: u64,
    /// Bitmask of CPUs that currently have this address space in CR3.
    active: AtomicU64,
}

impl AddressSpace {
    pub const EMPTY: Self = Self {
        root: 0,
        vmas: VmaTable::new(),
        brk: 0,
        active: AtomicU64::new(0),
    };

    pub fn vma_count(&self) -> usize {
        self.vmas.len()
    }

    /// Approximate VmSize and resident bytes for the OOM policy and status.
    pub fn memory_stats(&self) -> MemoryStats {
        let _mm = MM_LOCK.lock();
        let mut vm_bytes = 0u64;
        let mut rss_bytes = 0u64;
        let mut i = 0;
        while i < self.vmas.len() {
            let vma = self.vmas.get(i);
            vm_bytes += vma.end.saturating_sub(vma.start);
            let mut page = align_up(vma.start, PAGE_SIZE);
            let end = vma.end & !(PAGE_SIZE - 1);
            while page < end {
                if unsafe { walk(self.root, page, HHDM_BASE) }.is_some() {
                    rss_bytes += PAGE_SIZE;
                }
                page += PAGE_SIZE;
            }
            i += 1;
        }
        MemoryStats {
            vm_bytes,
            rss_bytes,
        }
    }

    /// CPUs with this address space currently loaded.
    pub fn active_cpus(&self) -> u64 {
        self.active.load(Ordering::Acquire)
    }

    /// Is this address space loaded on a CPU other than the caller's?
    pub fn active_elsewhere(&self) -> bool {
        let cpu = current_cpu();
        self.active_cpus() & !(1u64 << cpu) != 0
    }

    pub fn mark_cpu(&self, cpu: usize) {
        self.active.fetch_or(1u64 << cpu, Ordering::AcqRel);
    }

    pub fn unmark_cpu(&self, cpu: usize) {
        self.active.fetch_and(!(1u64 << cpu), Ordering::AcqRel);
    }

    /// Insert a VMA in address order.
    pub fn add_vma(&mut self, start: u64, end: u64, prot: u32) {
        let _mm = MM_LOCK.lock();
        assert!(start < end, "empty VMA");
        assert!(end <= USER_TOP + 1, "VMA outside the user half");
        self.vmas
            .insert(Vma { start, end, prot })
            .unwrap_or_else(|error| panic!("VMA insert failed: {error:?}"));
    }

    /// Install the standard 32 MiB heap window and reset the program break.
    pub fn map_brk_window(&mut self) {
        let _mm = MM_LOCK.lock();
        self.add_vma(
            crate::addr::USER_BRK_BASE,
            USER_BRK_LIMIT,
            PROT_READ | PROT_WRITE,
        );
        self.brk = crate::addr::USER_BRK_BASE;
    }

    fn reserve_mmap(&mut self, size: u64, prot: u32) -> Option<u64> {
        let size = align_up(size, PAGE_SIZE);
        if size == 0 || size > USER_MMAP_LIMIT - USER_MMAP_BASE {
            return None;
        }
        if self.vmas.len() == MAX_VMAS {
            return None;
        }
        let candidate = self.vmas.find_gap(
            USER_MMAP_BASE as usize,
            USER_MMAP_LIMIT as usize,
            size as usize,
        )?;
        self.add_vma(candidate as u64, candidate as u64 + size, prot);
        Some(candidate as u64)
    }

    /// Reserve an anonymous mapping in the mmap window.
    pub fn mmap_anon(&mut self, size: u64, prot: u32) -> Option<u64> {
        let _mm = MM_LOCK.lock();
        self.reserve_mmap(size, prot)
    }

    /// Populate a file mapping at a previously reserved range.
    unsafe fn map_file_pages(&mut self, va: u64, size: u64, prot: u32, data: &[u8], offset: u64) {
        let mut source = frames::PageSource;
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, &mut source, self.root, false);
        let mut page = va;
        let end = va + size;
        let mut file_offset = offset as usize;

        while page < end {
            let frame = pt.alloc_zeroed_frame();
            let n = core::cmp::min(PAGE_SIZE as usize, data.len().saturating_sub(file_offset));
            if n != 0 {
                ptr::copy_nonoverlapping(
                    data.as_ptr().add(file_offset),
                    (HHDM_BASE + frame) as *mut u8,
                    n,
                );
            }
            let mut flags = PTE_PRESENT | PTE_USER;
            if prot & PROT_WRITE != 0 {
                flags |= PTE_WRITE;
            }
            if prot & PROT_EXEC == 0 {
                flags |= PTE_NX;
            }
            pt.map_4k(page, frame, flags);
            page += PAGE_SIZE;
            file_offset = file_offset.saturating_add(PAGE_SIZE as usize);
        }
    }

    /// Reserve a private file mapping and populate it by copying `data`.
    pub unsafe fn mmap_file(
        &mut self,
        size: u64,
        prot: u32,
        data: &[u8],
        offset: u64,
    ) -> Option<u64> {
        let _mm = MM_LOCK.lock();
        let size = align_up(size, PAGE_SIZE);
        let va = self.reserve_mmap(size, prot)?;
        self.map_file_pages(va, size, prot, data, offset);
        Some(va)
    }

    /// Map a file at a fixed address, replacing any existing VMAs.
    pub unsafe fn mmap_file_at(
        &mut self,
        addr: u64,
        size: u64,
        prot: u32,
        data: &[u8],
        offset: u64,
    ) -> bool {
        let _mm = MM_LOCK.lock();
        let size = align_up(size, PAGE_SIZE);
        if addr < USER_MMAP_BASE
            || addr
                .checked_add(size)
                .map_or(true, |end| end > USER_MMAP_LIMIT)
        {
            return false;
        }
        let _ = self.unmap_range(addr, addr + size);
        self.add_vma(addr, addr + size, prot);
        self.map_file_pages(addr, size, prot, data, offset);
        true
    }

    /// Map physical memory (a device or framebuffer) into the mmap window.
    pub unsafe fn mmap_phys(&mut self, size: u64, prot: u32, phys: u64) -> Option<u64> {
        let _mm = MM_LOCK.lock();
        if phys % PAGE_SIZE != 0 {
            return None;
        }
        let size = align_up(size, PAGE_SIZE);
        let va = self.reserve_mmap(size, prot)?;
        let mut source = frames::PageSource;
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, &mut source, self.root, false);
        let mut page = va;
        let mut offset = 0u64;
        while offset < size {
            let mut flags = PTE_PRESENT | PTE_USER | PTE_NX | PTE_PCD | PTE_PWT;
            if prot & PROT_WRITE != 0 {
                flags |= PTE_WRITE;
            }
            pt.map_4k(page, phys + offset, flags);
            page += PAGE_SIZE;
            offset += PAGE_SIZE;
        }
        Some(va)
    }

    /// Reserve a fixed anonymous range, replacing any existing VMAs.
    pub fn mmap_anon_at(&mut self, addr: u64, size: u64, prot: u32) -> bool {
        let _mm = MM_LOCK.lock();
        let size = align_up(size, PAGE_SIZE);
        if addr < USER_MMAP_BASE
            || addr
                .checked_add(size)
                .map_or(true, |end| end > USER_MMAP_LIMIT)
        {
            return false;
        }
        let _ = self.unmap_range(addr, addr + size);
        self.add_vma(addr, addr + size, prot);
        true
    }

    /// Remove an mmap/brk range, freeing present leaf frames.
    pub fn unmap_range(&mut self, start: u64, end: u64) -> bool {
        let _mm = MM_LOCK.lock();
        if start >= end || start % PAGE_SIZE != 0 || end % PAGE_SIZE != 0 {
            return false;
        }
        if !self
            .vmas
            .overlaps_range(start as usize, end as usize)
        {
            return false;
        }

        let mut page = start;
        while page < end {
            if let Some(mapping) = unsafe { walk(self.root, page, HHDM_BASE) } {
                if mapping.level == 1 {
                    let pa = mapping.phys & PTE_ADDR_MASK;
                    let unmapped = unsafe { unmap_4k(self.root, page, HHDM_BASE) };
                    if self.active_elsewhere() {
                        crate::tlb::invalidate(page);
                    } else {
                        crate::cpu::invlpg(page);
                    }
                    if unmapped.is_some() {
                        let _ = frames::free_frame(pa);
                    }
                }
            }
            page += PAGE_SIZE;
        }

        let scratch = VMA_SCRATCH.lock();
        self.vmas
            .remove_range(start as usize, end as usize, &scratch[..])
            .expect("VMA table overflow while splitting");
        true
    }

    /// Change the protection of a range that lies inside one VMA.
    pub fn protect_range(&mut self, start: u64, end: u64, prot: u32) -> bool {
        let _mm = MM_LOCK.lock();
        if start >= end || start % PAGE_SIZE != 0 || end % PAGE_SIZE != 0 {
            return false;
        }
        let mut index = 0usize;
        while index < self.vmas.len() {
            let vma = self.vmas.get(index);
            if vma.end <= start || vma.start >= end {
                index += 1;
                continue;
            }
            let s = core::cmp::max(start, vma.start);
            let e = core::cmp::min(end, vma.end);

            let mut page = s;
            while page < e {
                if let Some(mapping) = unsafe { walk(self.root, page, HHDM_BASE) } {
                    if mapping.level == 1 {
                        let mut flags = mapping.flags & !(PTE_WRITE | PTE_NX);
                        if prot & PROT_WRITE != 0 && mapping.flags & PTE_COW == 0 {
                            flags |= PTE_WRITE;
                        }
                        if prot & PROT_EXEC == 0 {
                            flags |= PTE_NX;
                        }
                        let _ = protect_4k(self.root, page, HHDM_BASE, flags);
                        if self.active_elsewhere() {
                            crate::tlb::invalidate(page);
                        } else {
                            crate::cpu::invlpg(page);
                        }
                    }
                }
                page += PAGE_SIZE;
            }

            if s == vma.start && e == vma.end {
                if vma.prot != prot {
                    self.vmas.replace(
                        index,
                        Vma {
                            start: vma.start,
                            end: vma.end,
                            prot,
                        },
                    );
                }
                index += 1;
                continue;
            }
            // The overlapping part already has the requested protection;
            // splitting it would only merge the pieces back together.
            if vma.prot == prot {
                index += 1;
                continue;
            }

            let pieces = (vma.start < s) as usize + 1 + (e < vma.end) as usize;
            let remaining = self.vmas.len() - 1 + pieces;
            if remaining > MAX_VMAS {
                return false;
            }
            self.vmas.remove_index(index);
            if vma.start < s {
                self.vmas
                    .insert(Vma {
                        start: vma.start,
                        end: s,
                        prot: vma.prot,
                    })
                    .expect("VMA table overflow while splitting");
            }
            self.vmas
                .insert(Vma { start: s, end: e, prot })
                .expect("VMA table overflow while splitting");
            if e < vma.end {
                self.vmas
                    .insert(Vma {
                        start: e,
                        end: vma.end,
                        prot: vma.prot,
                    })
                    .expect("VMA table overflow while splitting");
            }
            // The next VMA now sits at `index`; process it on the next loop.
        }
        true
    }

    /// Resolve a not-present user fault by allocating a zeroed anonymous page.
    pub unsafe fn anon_fault(&mut self, va: u64) -> bool {
        let _mm = MM_LOCK.lock();
        let page = va & !(PAGE_SIZE - 1);
        let Some(vma) = self.find(page) else {
            return false;
        };
        let prot = vma.prot;
        if prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0 {
            return false;
        }
        // Another CPU may have installed the page after we started the fault.
        // The PTE now describes the mapping; do not allocate a second frame
        // and overwrite it.
        if unsafe { walk(self.root, page, HHDM_BASE) }.is_some() {
            return true;
        }
        let Some(frame) = frames::alloc_frame() else {
            return false;
        };
        zero_frame(HHDM_BASE, frame);
        let mut flags = PTE_PRESENT | PTE_USER;
        if prot & PROT_WRITE != 0 {
            flags |= PTE_WRITE;
        }
        if prot & PROT_EXEC == 0 {
            flags |= PTE_NX;
        }
        let mut source = frames::PageSource;
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, &mut source, self.root, false);
        pt.map_4k(page, frame, flags);
        true
    }

    pub fn find(&self, va: u64) -> Option<Vma> {
        self.vmas.find(va as usize)
    }

    /// Map a user page into this address space.  The caller owns the VMA.
    pub unsafe fn map_page(&mut self, source: &mut dyn FrameSource, va: u64, pa: u64, flags: u64) {
        let _mm = MM_LOCK.lock();
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, self.root, false);
        pt.map_4k(va, pa, flags);
    }

    /// Copy the user half into `child`, write-protecting writable pages and
    /// setting the software COW bit in both address spaces.
    ///
    /// The address-space lock serializes the PTE walk and update.  Another
    /// CPU may have the parent root active; its page faults wait for the
    /// lock while the copy runs.  A stale writable TLB entry on that CPU can
    /// still store to the shared frame until it faults; this only affects
    /// fork-visible user data, not the frame reference counts.
    pub unsafe fn fork_copy(
        &mut self,
        source: &mut dyn FrameSource,
        child: &mut AddressSpace,
    ) -> bool {
        let _mm = MM_LOCK.lock();
        assert!(child.root == 0, "fork_copy into a live address space");

        let child_root = source.alloc_frame();
        zero_frame(HHDM_BASE, child_root);
        copy_kernel_half(child_root, self.root, HHDM_BASE);

        *child = AddressSpace {
            root: child_root,
            vmas: VmaTable::new(),
            brk: self.brk,
            active: AtomicU64::new(0),
        };
        child.vmas.copy_from(&self.vmas);

        {
            let mut ops = ForkOps {
                source: self,
                child: PageTableBuilder::from_root(HHDM_BASE, source, child_root, false),
            };
            let mut vma_index = 0;
            while vma_index < self.vmas.len() {
                let vma = self.vmas.get(vma_index);
                if !copy_pages(&mut ops, vma.start as usize, vma.end as usize) {
                    return false;
                }
                vma_index += 1;
            }
        }

        true
    }

    /// Resolve a write fault on a COW page by copying it and making the
    /// current address space's leaf writable again.
    pub unsafe fn cow_fault(&mut self, va: u64) -> bool {
        let _mm = MM_LOCK.lock();
        let page = va & !(PAGE_SIZE - 1);
        let mapping = match walk(self.root, page, HHDM_BASE) {
            Some(mapping) => mapping,
            None => return false,
        };
        if mapping.level != 1 || mapping.flags & PTE_PRESENT == 0 {
            return false;
        }
        if mapping.flags & PTE_COW == 0 {
            // Another CPU resolved the same fault while we were waiting for
            // the address-space lock.  If the page is now private and
            // writable the write can simply retry.
            return mapping.flags & PTE_WRITE != 0;
        }

        let old_pa = mapping.phys & PTE_ADDR_MASK;
        let new_pa = match frames::alloc_frame() {
            Some(pa) => pa,
            None => return false,
        };

        ptr::copy_nonoverlapping(
            (HHDM_BASE + old_pa) as *const u8,
            (HHDM_BASE + new_pa) as *mut u8,
            PAGE_SIZE as usize,
        );

        let new_flags = (mapping.flags | PTE_WRITE) & !PTE_COW;
        if !remap_4k(self.root, page, HHDM_BASE, new_pa, new_flags) {
            let _ = frames::free_frame(new_pa);
            return false;
        }

        // The old frame may still be in another CPU's TLB.  Shoot the stale
        // writable translation down before dropping the last reference, so no
        // CPU can write the frame after it has been reused.
        if self.active_elsewhere() {
            crate::tlb::invalidate(page);
        } else {
            crate::cpu::invlpg(page);
        }
        let _ = frames::free_frame(old_pa);
        COW_FAULTS.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Free all user leaves, page-table frames and the root.
    pub unsafe fn destroy(&mut self) {
        let _mm = MM_LOCK.lock();
        assert_eq!(
            self.active.load(Ordering::Acquire),
            0,
            "destroying an address space that is still active"
        );
        if self.root != 0 {
            teardown_user(self.root, HHDM_BASE);
            self.root = 0;
        }
        self.vmas.clear();
        self.brk = 0;
    }
}

static COW_FAULTS: AtomicU64 = AtomicU64::new(0);

fn current_cpu() -> usize {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

/// Update the active-CPU masks of the outgoing and incoming address spaces.
pub fn switch_to(prev: *mut AddressSpace, next: *mut AddressSpace) {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        return;
    }
    let cpu = unsafe { (*pc).cpu_index as usize };
    if prev == next {
        return;
    }
    if !prev.is_null() {
        unsafe {
            (*prev).unmark_cpu(cpu);
        }
    }
    if !next.is_null() {
        unsafe {
            (*next).mark_cpu(cpu);
        }
    }
}

/// Address space of the running task.  Idle and kernel threads have no user
/// address space and therefore no user copies; they must not silently borrow
/// another process's mappings from a per-CPU cache.
pub fn current() -> *mut AddressSpace {
    crate::task::current_aspace()
}

pub fn cow_faults() -> u64 {
    COW_FAULTS.load(Ordering::Relaxed)
}

/// Translate one user page for a kernel write, resolving a COW page first.
/// Returns the physical address, the offset inside the page and whether the
/// mapping is device memory (PCD/PWT), which must be copied through the user
/// virtual address instead of the RAM-only HHDM.
unsafe fn user_write_page(address_space: *mut AddressSpace, va: u64) -> Option<(u64, u64, bool)> {
    let page = va & !(PAGE_SIZE - 1);
    let vma = (*address_space).find(va)?;
    if vma.prot & PROT_WRITE == 0 {
        return None;
    }
    let mut mapping = match walk((*address_space).root, page, HHDM_BASE) {
        Some(mapping) => mapping,
        None => {
            // A lazy anonymous page: fault it in before copying to user.
            if !(*address_space).anon_fault(page) {
                return None;
            }
            walk((*address_space).root, page, HHDM_BASE)?
        }
    };
    if mapping.level != 1 || mapping.flags & PTE_USER == 0 {
        return None;
    }
    if mapping.flags & PTE_WRITE == 0 {
        if mapping.flags & PTE_COW == 0 {
            return None;
        }
        if !(*address_space).cow_fault(page) {
            return None;
        }
        mapping = walk((*address_space).root, page, HHDM_BASE)?;
    }
    let device = mapping.flags & (PTE_PCD | PTE_PWT) != 0;
    Some((mapping.phys & PTE_ADDR_MASK, va - page, device))
}

/// Write bytes to a user address, validating every page before the write.
pub unsafe fn write_user_bytes(va: u64, bytes: &[u8]) -> bool {
    let address_space = current();
    if address_space.is_null() {
        return false;
    }
    // Keep the VMA/PTE and leaf frame alive for the whole copy.
    let _mm = MM_LOCK.lock();

    let mut offset_in = 0usize;
    let mut cur = va;
    while offset_in < bytes.len() {
        let Some((pa, page_offset, device)) = user_write_page(address_space, cur) else {
            return false;
        };
        let n = core::cmp::min(PAGE_SIZE - page_offset, (bytes.len() - offset_in) as u64) as usize;
        let src = bytes.as_ptr().add(offset_in);
        if device {
            // MMIO is not backed by the HHDM.  Copy through the current user
            // mapping with SMAP temporarily overridden.
            if crate::cpu::smap_active() {
                crate::cpu::stac();
            }
            ptr::copy_nonoverlapping(src, cur as *mut u8, n);
            if crate::cpu::smap_active() {
                crate::cpu::clac();
            }
        } else {
            ptr::copy_nonoverlapping(src, (HHDM_BASE + pa + page_offset) as *mut u8, n);
        }
        offset_in += n;
        cur = cur.wrapping_add(n as u64);
    }
    true
}

/// Physical page and offset for an already-mapped user page in `root`.
/// Unlike `user_page_identity`, this does not resolve a COW/lazy fault; it is
/// used by the key/teardown self-tests after both roots have been built.
pub unsafe fn user_page_identity_root(root: u64, va: u64) -> Option<(u64, u64)> {
    let page = va & !(PAGE_SIZE - 1);
    let mapping = walk(root, page, HHDM_BASE)?;
    if mapping.level != 1
        || mapping.flags & PTE_USER == 0
        || mapping.flags & PTE_PRESENT == 0
    {
        return None;
    }
    Some((mapping.phys & PTE_ADDR_MASK, va - page))
}

/// Physical page and offset backing one writable user address.  Shared
/// futexes are keyed by this identity rather than by a per-process VA.
pub unsafe fn user_page_identity(va: u64) -> Option<(u64, u64)> {
    let address_space = current();
    if address_space.is_null() {
        return None;
    }
    let _mm = MM_LOCK.lock();
    let (pa, offset, device) = user_write_page(address_space, va)?;
    if device {
        return None;
    }
    Some((pa, offset))
}

/// Atomically compare and exchange one aligned user `u32`.  The PI futex
/// path must not hold its table lock while taking `MM_LOCK` (a TLB shootdown
/// can otherwise wait forever for the lock holder), so callers use this
/// helper before/after the table critical section and retry on failure.
pub unsafe fn user_cmpxchg_u32(va: u64, expected: u32, new: u32) -> Result<u32, ()> {
    if va & 3 != 0 {
        return Err(());
    }
    let address_space = current();
    if address_space.is_null() {
        return Err(());
    }
    // Keep the VMA/PTE and leaf frame alive for the atomic access.
    let _mm = MM_LOCK.lock();
    let Some((pa, page_offset, device)) = user_write_page(address_space, va) else {
        return Err(());
    };
    if device || page_offset + 4 > PAGE_SIZE {
        return Err(());
    }
    let ptr = (HHDM_BASE + pa + page_offset) as *const AtomicU32;
    let atomic = unsafe { &*ptr };
    match atomic.compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(old) => Ok(old),
        Err(old) => Ok(old),
    }
}

/// Translate one readable user page.  The boolean marks a PCD/PWT device
/// mapping that must be copied through the user virtual address.
unsafe fn user_read_page(address_space: *mut AddressSpace, va: u64) -> Option<(u64, u64, bool)> {
    let page = va & !(PAGE_SIZE - 1);
    let vma = (*address_space).find(va)?;
    if vma.prot & PROT_READ == 0 {
        return None;
    }
    let mapping = match walk((*address_space).root, page, HHDM_BASE) {
        Some(mapping) => mapping,
        None => {
            // Fault in a lazy anonymous page so its zero contents can be read.
            if !(*address_space).anon_fault(page) {
                return None;
            }
            walk((*address_space).root, page, HHDM_BASE)?
        }
    };
    if mapping.level != 1 || mapping.flags & PTE_USER == 0 || mapping.flags & PTE_PRESENT == 0 {
        return None;
    }
    let device = mapping.flags & (PTE_PCD | PTE_PWT) != 0;
    Some((mapping.phys & PTE_ADDR_MASK, va - page, device))
}

/// Read bytes from a user address in the current address space.
pub unsafe fn read_user_bytes(va: u64, bytes: &mut [u8]) -> bool {
    let address_space = current();
    if address_space.is_null() {
        return false;
    }
    // Keep the VMA/PTE and leaf frame alive for the whole copy.
    let _mm = MM_LOCK.lock();

    let mut offset_out = 0usize;
    let mut cur = va;
    while offset_out < bytes.len() {
        let Some((pa, page_offset, device)) = user_read_page(address_space, cur) else {
            return false;
        };
        let n = core::cmp::min(PAGE_SIZE - page_offset, (bytes.len() - offset_out) as u64) as usize;
        let dst = bytes.as_mut_ptr().add(offset_out);
        if device {
            // See write_user_bytes: device mappings are not in the HHDM.
            if crate::cpu::smap_active() {
                crate::cpu::stac();
            }
            ptr::copy_nonoverlapping(cur as *const u8, dst, n);
            if crate::cpu::smap_active() {
                crate::cpu::clac();
            }
        } else {
            ptr::copy_nonoverlapping((HHDM_BASE + pa + page_offset) as *const u8, dst, n);
        }
        offset_out += n;
        cur = cur.wrapping_add(n as u64);
    }
    true
}

/// Page-fault entry for the IDT.  Returns true if the fault was resolved.
pub fn page_fault(va: u64, error: u64, _rip: u64) -> bool {
    let address_space = current();
    if address_space.is_null() {
        return false;
    }
    let address_space = unsafe { &mut *address_space };

    // Not present: allocate a zeroed anonymous page if a VMA covers it.
    if error & 0x1 == 0 {
        let ok = unsafe { address_space.anon_fault(va) };
        if !ok {
            let page = va & !(PAGE_SIZE - 1);
            match address_space.find(page) {
                Some(vma) => {
                    let (free, allocated, reserved) = frames::stats();
                    crate::println!(
                        "canq-x86: pf-fail va={va:#x} page={page:#x} error={error:#x} \
                         vma={:#x}-{:#x} prot={:#x} frames free={free} allocated={allocated} \
                         reserved={reserved}",
                        vma.start,
                        vma.end,
                        vma.prot
                    );
                }
                None => {
                    let (free, allocated, reserved) = frames::stats();
                    crate::println!(
                        "canq-x86: pf-fail va={va:#x} page={page:#x} error={error:#x} \
                         no-vma frames free={free} allocated={allocated} reserved={reserved}"
                    );
                }
            }
        }
        return ok;
    }

    // Present + write + user: a write to a read-only present user page.
    if error & 0x7 != 0x7 {
        return false;
    }
    let vma = match address_space.find(va) {
        Some(vma) => vma,
        None => return false,
    };
    if vma.prot & PROT_WRITE == 0 {
        return false;
    }
    unsafe { address_space.cow_fault(va) }
}

/// Kernel COW isolation test: fork a single data page, fault in the parent,
/// and verify that the child still sees the original frame.
pub unsafe fn self_test() {
    let before = frames::stats();
    let mut source = frames::PageSource;
    let test_va = 0x0000_0000_0100_0000u64; // 16 MiB, inside the user half

    let mut parent = AddressSpace::EMPTY;
    let mut child = AddressSpace::EMPTY;

    parent.root = source.alloc_frame();
    zero_frame(HHDM_BASE, parent.root);
    copy_kernel_half(parent.root, crate::page_table::kernel_root(), HHDM_BASE);
    parent.add_vma(test_va, test_va + PAGE_SIZE, PROT_READ | PROT_WRITE);

    let data = frames::alloc_frame().expect("mm self-test: data frame");
    zero_frame(HHDM_BASE, data);
    ptr::write_bytes((HHDM_BASE + data) as *mut u8, 0x5a, PAGE_SIZE as usize);
    parent.map_page(
        &mut source,
        test_va,
        data,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );

    assert!(
        parent.fork_copy(&mut source, &mut child),
        "mm self-test: fork_copy failed"
    );

    let p = walk(parent.root, test_va, HHDM_BASE).expect("parent PTE");
    let c = walk(child.root, test_va, HHDM_BASE).expect("child PTE");
    assert_eq!(p.phys & PTE_ADDR_MASK, data);
    assert_eq!(c.phys & PTE_ADDR_MASK, data);
    assert!(p.flags & PTE_COW != 0 && p.flags & PTE_WRITE == 0);
    assert!(c.flags & PTE_COW != 0 && c.flags & PTE_WRITE == 0);
    assert_eq!(frames::refs(data), 2);

    assert!(parent.cow_fault(test_va), "mm self-test: cow_fault failed");

    let p2 = walk(parent.root, test_va, HHDM_BASE).expect("parent PTE after COW");
    let c2 = walk(child.root, test_va, HHDM_BASE).expect("child PTE after COW");
    let new_pa = p2.phys & PTE_ADDR_MASK;
    assert_ne!(new_pa, data);
    assert!(p2.flags & PTE_WRITE != 0 && p2.flags & PTE_COW == 0);
    assert_eq!(c2.phys & PTE_ADDR_MASK, data);
    assert!(c2.flags & PTE_COW != 0);
    assert_eq!(frames::refs(data), 1);
    assert_eq!(frames::refs(new_pa), 1);

    assert_eq!(ptr::read_volatile((HHDM_BASE + new_pa) as *const u8), 0x5a);
    ptr::write_volatile((HHDM_BASE + new_pa) as *mut u8, 0x77);
    assert_eq!(ptr::read_volatile((HHDM_BASE + data) as *const u8), 0x5a);

    parent.destroy();
    child.destroy();
    assert_eq!(frames::stats(), before, "mm self-test leaked frames");

    crate::println!("canq-x86: mm COW self-test ok: old={data:#x} new={new_pa:#x} refs=1/1");
}
