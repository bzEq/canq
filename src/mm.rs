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

use crate::asid_alloc::{AsidAllocator, MAX_WORDS};
use crate::cpu::this_cpu;
use crate::frame_alloc::PhysFrame;
use crate::frames;
use crate::paging::{self, KernelMem};
use crate::paging_core::{
    pte_flags, pte_is_leaf, pte_pa, PageTable, PageTableMemory, PagingError, PteFlags, PAGE_SIZE,
    PTE_COW, PTE_V, PTE_W,
};
use crate::refcount::RefCount;
use crate::slab_kernel;
use crate::sync::{IrqSpinLock, Mutex};

/// User mappings live in this 1 GiB window (root entry 4).
pub const USER_BASE: usize = 0x1_0000_0000;
pub const USER_LIMIT: usize = USER_BASE + 0x4000_0000;
pub const USER_ROOT_INDEX: usize = USER_BASE >> 30;
pub const USER_STACK_TOP: usize = USER_BASE + 0x0100_0000;
pub const USER_STACK_PAGES: usize = 256;
/// Scratch VA used by the per-mm shootdown test.
pub const USER_SCRATCH_VA: usize = USER_BASE + 0x00a0_0000;
/// Read-execute page containing the `rt_sigreturn` trampoline.
pub const USER_VDSO_VA: usize = USER_BASE + 0x00e0_0000;

/// Runtime `mmap` window (well above the image and stack).
pub const USER_MMAP_BASE: usize = USER_BASE + 0x0400_0000;
pub const USER_MMAP_LIMIT: usize = USER_BASE + 0x3000_0000;
/// `brk` heap: the top 256 MiB of the user window, above the mmap window.
pub const USER_HEAP_BASE: usize = USER_MMAP_LIMIT;
pub const USER_HEAP_LIMIT: usize = USER_LIMIT;
/// Bound one `mmap` call to 256 MiB.  Shared libraries can be large, so the
/// old 64 MiB cap is too small for the dynamic loader; the user window and
/// physical memory still bound the final allocation.
pub const MAX_MMAP_PAGES: usize = 65536;
/// Fixed per-mm VMA capacity.  A full table fails the operation instead of
/// allocating from the bump heap, which cannot reclaim entries.
// Each dynamic shared object contributes several regions once its RELRO
// segment is protected.  Xorg with its modules and X libraries needs well
// over 64, so keep enough headroom for a full desktop client.
pub(crate) const MAX_VMAS: usize = 512;

const _: () = assert!(USER_BASE == (USER_ROOT_INDEX << 30));
const _: () = assert!(USER_LIMIT <= ((USER_ROOT_INDEX + 1) << 30));
const _: () = assert!(USER_MMAP_BASE > USER_STACK_TOP);
const _: () = assert!(USER_MMAP_LIMIT > USER_MMAP_BASE && USER_MMAP_LIMIT <= USER_LIMIT);
const _: () = assert!(USER_HEAP_BASE == USER_MMAP_LIMIT && USER_HEAP_LIMIT == USER_LIMIT);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MmapError {
    Invalid,
    NoSpace,
    AddressInUse,
    NotMapped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct VmRegion {
    start: usize,
    pages: usize,
    flags: PteFlags,
}

const VMA_EMPTY: VmRegion = VmRegion {
    start: 0,
    pages: 0,
    flags: PteFlags::new(0),
};

impl VmRegion {
    fn end(&self) -> usize {
        self.start + self.pages * PAGE_SIZE
    }
}

// Xorg keeps a socket per client plus input/device descriptors, and GTK
// clients hold many font, icon and D-Bus fds.  A full XFCE session exhausted
// the old 64-entry table, so keep enough headroom for the session manager and
// its clients.
pub const MAX_FDS: usize = 256;
const EBADF: isize = -9;
const ENOENT: isize = -2;
const EMFILE: isize = -24;
const EINVAL: isize = -22;
const ESPIPE: isize = -29;
const EISDIR: isize = -21;
const EACCES: isize = -13;
const ELOOP: isize = -40;

pub struct FdStat {
    pub mode: u32,
    pub size: usize,
    pub ino: u64,
    pub dev: u64,
}

/// `Empty` must stay the first variant: a zeroed address-space object relies
/// on a zeroed descriptor slot decoding as `Empty`.  `repr(u8)` turns that
/// declaration-order assumption into a guaranteed discriminant.
#[repr(u8)]
#[derive(Clone, Copy)]
enum FdKind {
    Empty,
    ConsoleIn,
    ConsoleOut,
    ConsoleRw,
    File {
        data: &'static [u8],
        offset: usize,
        ino: u64,
        mode: u32,
        path: [u8; 64],
        path_len: usize,
    },
    Mem {
        store: crate::vfs::MemStore,
        index: usize,
        offset: usize,
        append: bool,
        anon: bool,
    },
    Dir {
        path: [u8; 64],
        path_len: usize,
        index: usize,
        kind: crate::vfs::DirKind,
    },
    Pipe {
        index: usize,
        read: bool,
    },
    Dev {
        node: crate::devfs::Dev,
        offset: usize,
        nonblock: bool,
    },
    Proc {
        file: crate::procfs::File,
        offset: usize,
    },
    Event(usize),
    Timer(usize),
    Signal(usize),
    Epoll(usize),
    Socket(usize),
    Pidfd {
        pid: u32,
    },
}

struct FdTable {
    entries: [FdKind; MAX_FDS],
    cloexec: [bool; MAX_FDS],
}

/// Set up the standard descriptors in a zeroed `FdTable`.  The caller must
/// have cleared the whole address-space object first: zero is `FdKind::Empty`
/// and `false` for every `cloexec` entry.
#[inline(never)]
unsafe fn init_fd_table_in_place(dst: *mut FdTable) {
    let entries = core::ptr::addr_of_mut!((*dst).entries).cast::<FdKind>();
    entries.write(FdKind::ConsoleIn);
    entries.add(1).write(FdKind::ConsoleOut);
    entries.add(2).write(FdKind::ConsoleOut);
}

fn retain_entry(entry: &FdKind) {
    match *entry {
        FdKind::Pipe { index, read } => crate::pipe::retain(index, read),
        FdKind::Event(index) => crate::eventfd::retain(index),
        FdKind::Timer(index) => crate::timerfd::retain(index),
        FdKind::Signal(index) => crate::signalfd::retain(index),
        FdKind::Epoll(index) => crate::epoll::retain(index),
        FdKind::Socket(index) => crate::unix_socket::retain(index),
        FdKind::Pidfd { .. } => {}
        FdKind::Dev {
            node: crate::devfs::Dev::PtyMaster(index),
            ..
        } => crate::pty::retain_master(index),
        FdKind::Dev {
            node: crate::devfs::Dev::PtySlave(index),
            ..
        } => crate::pty::retain_slave(index),
        FdKind::Mem {
            store,
            index,
            anon: true,
            ..
        } => store.store().retain_index(index),
        _ => {}
    }
}

fn release_entry(entry: &FdKind) {
    match *entry {
        FdKind::Pipe { index, read } => crate::pipe::release(index, read),
        FdKind::Event(index) => crate::eventfd::release(index),
        FdKind::Timer(index) => crate::timerfd::release(index),
        FdKind::Signal(index) => crate::signalfd::release(index),
        FdKind::Epoll(index) => crate::epoll::release(index),
        FdKind::Socket(index) => crate::unix_socket::release(index),
        FdKind::Pidfd { .. } => {}
        FdKind::Dev {
            node: crate::devfs::Dev::PtyMaster(index),
            ..
        } => crate::pty::close_master(index),
        FdKind::Dev {
            node: crate::devfs::Dev::PtySlave(index),
            ..
        } => crate::pty::close_slave(index),
        FdKind::Mem {
            store,
            index,
            anon: true,
            ..
        } => store.store().release_index(index),
        _ => {}
    }
}

const MAX_SCM: usize = 64;
/// In-flight `SCM_RIGHTS` descriptors.  A token keeps the underlying object
/// alive between `sendmsg` and the matching `recvmsg`.  This is a sleeping
/// lock because the fd table below it can block on persistent I/O.
static SCM: Mutex<[Option<FdKind>; MAX_SCM]> = Mutex::new([None; MAX_SCM]);

/// Retain `fd` and move the reference into the in-flight table.
pub fn scm_retain_fd(fd: usize) -> Result<usize, isize> {
    let mut scm = SCM.lock();
    let token = scm.iter().position(Option::is_none).ok_or(EMFILE)?;
    let as_ = unsafe { (*crate::sched::current_task()).mm };
    if as_.is_null() {
        return Err(EBADF);
    }
    let table = unsafe { (*as_).fds.lock() };
    let entry = match table.entries.get(fd) {
        Some(FdKind::Empty) | None => return Err(EBADF),
        Some(entry) => *entry,
    };
    retain_entry(&entry);
    scm[token] = Some(entry);
    Ok(token)
}

/// Drop an in-flight descriptor that was never installed.
pub fn scm_release(token: usize) {
    let mut scm = SCM.lock();
    if let Some(entry) = scm.get_mut(token).and_then(Option::take) {
        release_entry(&entry);
    }
}

/// Install an in-flight descriptor into the current process's fd table.
pub fn scm_install(token: usize) -> Result<usize, isize> {
    let mut scm = SCM.lock();
    let entry = match scm.get_mut(token).and_then(Option::take) {
        Some(entry) => entry,
        None => return Err(EBADF),
    };
    let as_ = unsafe { (*crate::sched::current_task()).mm };
    if as_.is_null() {
        release_entry(&entry);
        return Err(EBADF);
    }
    let mut table = unsafe { (*as_).fds.lock() };
    let fd = match table.entries.iter().position(|slot| matches!(slot, FdKind::Empty)) {
        Some(fd) => fd,
        None => {
            release_entry(&entry);
            return Err(EMFILE);
        }
    };
    table.entries[fd] = entry;
    Ok(fd)
}

const PROT_WRITE: usize = 1 << 1;
const PROT_EXEC: usize = 1 << 2;

fn prot_flags(prot: usize) -> Result<PteFlags, MmapError> {
    // PROT_READ (1) is implicit in every accessible PTE we install.
    // PROT_NONE is represented by a VMA-only reservation with no leaf PTE;
    // mprotect allocates the page when it becomes accessible.
    if prot & !0x7 != 0 {
        return Err(MmapError::Invalid);
    }
    if prot == 0 {
        return Ok(PteFlags::user_none());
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

/// Anonymous mappings may request one writable and executable address.  JIT
/// compilers such as PCRE2's SLJIT receive a single pointer from mmap and
/// write code through it; file mappings and mprotect keep the W^X rule.
fn prot_flags_jit(prot: usize) -> Result<PteFlags, MmapError> {
    if prot & !0x7 != 0 {
        return Err(MmapError::Invalid);
    }
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        return Ok(PteFlags::user_rwx());
    }
    prot_flags(prot)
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

/// Scratch table for VMA removal, serialized by MM_LOCK.  Keeping it out of
/// the per-call stack avoids a 12 KiB temporary on every munmap.
static VMA_SCRATCH: IrqSpinLock<[Cell<VmRegion>; MAX_VMAS]> =
    IrqSpinLock::new([const { Cell::new(VMA_EMPTY) }; MAX_VMAS]);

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
    /// Runtime address of the ELF program headers, for `AT_PHDR`.
    pub phdr: usize,
    pub phnum: usize,
    pub phentsize: usize,
    /// Entry point of the program image, for `AT_ENTRY`.  For a dynamically
    /// linked image this differs from `entry`, which starts the interpreter.
    pub image_entry: usize,
    /// Load bias of the ELF interpreter, for `AT_BASE` (0 when static).
    pub interp_base: usize,
    /// Path of the current executable, reported by `/proc/self/exe`.
    exec_path: [u8; 64],
    exec_path_len: usize,
    /// Current working directory, empty for `/`.
    cwd: [u8; 64],
    cwd_len: usize,
    /// Current `brk` break.  Pages up to `ceil(brk)` are mapped RW but are
    /// not registered in the VMA table; `brk` is a separate fixed window.
    brk: Cell<usize>,
    /// Sorted, non-overlapping VM regions.  Guarded by `MM_LOCK`; `Cell` lets
    /// the shared `&self` mapping path update the table without an `&mut`.
    vmas: [Cell<VmRegion>; MAX_VMAS],
    vma_len: Cell<usize>,
    /// Per-process file descriptors.  Threads sharing the mm share the table.
    /// A store read/write can block on disk, so this is a sleeping lock.
    fds: Mutex<FdTable>,
    /// Harts that currently have this address space loaded (mm_cpumask).
    active: AtomicUsize,
    /// Empty page-table subtrees could not be freed while a remote hart was
    /// active; the last switch-out reclaims them.
    reclaim_pending: AtomicBool,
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

const _: () = assert!(core::mem::size_of::<AddressSpace>() <= crate::slab::MAX_BLOCK);
const _: () = assert!(core::mem::align_of::<AddressSpace>() <= 64);

/// Clear a freshly allocated address-space object in place.  A struct literal
/// would be built on the kernel stack and then memcpy'd into the slab, which
/// is too much stack during fork and exec.
#[inline(never)]
unsafe fn init_address_space_zero(p: *mut AddressSpace) {
    core::ptr::write_bytes(
        p as *mut u8,
        0,
        core::mem::size_of::<AddressSpace>(),
    );
}

/// Write the few non-zero fields after the whole-object clear.  Kept out of
/// line so the optimizer cannot merge these stores into the zeroing memset.
#[inline(never)]
unsafe fn init_address_space_scalars(p: *mut AddressSpace, root: usize, asid: u16) {
    core::ptr::addr_of_mut!((*p).root).write(root);
    core::ptr::addr_of_mut!((*p).asid).write(asid);
    core::ptr::addr_of_mut!((*p).refs).write(RefCount::new(1));
    core::ptr::addr_of_mut!((*p).mmap_lock).write(Mutex::new(()));
    core::ptr::addr_of_mut!((*p).brk).write(Cell::new(USER_HEAP_BASE));
}

/// Initialize the descriptor table.  The whole-object clear left every slot
/// empty and `cloexec` false; `Mutex::init_in_place` installs the turnstile's
/// link sentinels before the three standard descriptors are written.
#[inline(never)]
unsafe fn init_address_space_fds(p: *mut AddressSpace) {
    Mutex::init_in_place(core::ptr::addr_of_mut!((*p).fds), |dst| {
        init_fd_table_in_place(dst)
    });
}

unsafe fn init_address_space_in_place(p: *mut AddressSpace, root: usize, asid: u16) {
    init_address_space_zero(p);
    init_address_space_scalars(p, root, asid);
    init_address_space_fds(p);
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

        let p = slab_kernel::alloc(
            core::mem::size_of::<AddressSpace>(),
            core::mem::align_of::<AddressSpace>(),
        ) as *mut AddressSpace;
        unsafe {
            init_address_space_in_place(p, root, asid);
        }
        Some(p)
    }

    #[allow(dead_code)]
    pub fn root(&self) -> usize {
        self.root
    }

    /// Record the path of the current executable for `/proc/self/exe`.
    pub fn set_exec_path(&mut self, path: &[u8]) {
        let len = core::cmp::min(path.len(), self.exec_path.len());
        self.exec_path[..len].copy_from_slice(&path[..len]);
        self.exec_path_len = len;
    }

    pub fn exec_path(&self) -> &[u8] {
        &self.exec_path[..self.exec_path_len]
    }

    fn release_fds(&self) {
        let mut table = self.fds.lock();
        for entry in &mut table.entries {
            if !matches!(entry, FdKind::Empty) {
                release_entry(entry);
                *entry = FdKind::Empty;
            }
        }
    }

    pub fn cwd(&self) -> &[u8] {
        if self.cwd_len == 0 {
            b"/"
        } else {
            &self.cwd[..self.cwd_len]
        }
    }

    pub fn set_cwd(&mut self, path: &[u8]) {
        let len = core::cmp::min(path.len(), self.cwd.len());
        self.cwd[..len].copy_from_slice(&path[..len]);
        self.cwd_len = len;
    }

    /// Copy the path of an open directory fd, for relative path resolution.
    pub fn dir_path(&self, fd: usize) -> Option<([u8; 64], usize)> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Dir { path, path_len, .. }) => {
                let mut out = [0u8; 64];
                out[..*path_len].copy_from_slice(&path[..*path_len]);
                Some((out, *path_len))
            }
            _ => None,
        }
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

    /// Insert a region into the sorted VMA table.  The caller holds
    /// `MM_LOCK`; adjacent regions with identical flags are coalesced.
    fn vma_insert_locked(&self, region: VmRegion) -> Result<(), MmapError> {
        assert!(region.pages > 0);
        assert!(region.start.is_multiple_of(PAGE_SIZE), "unaligned VMA");
        assert!(region.end() > region.start && region.end() <= USER_LIMIT);

        let len = self.vma_len.get();
        assert!(len <= MAX_VMAS);

        // Work directly on the VMA table; a full [VmRegion; MAX_VMAS]
        // scratch list is 12 KiB of kernel stack on every mmap.
        let mut pos = 0;
        while pos < len && self.vmas[pos].get().start < region.start {
            pos += 1;
        }
        if pos > 0 && self.vmas[pos - 1].get().end() > region.start {
            return Err(MmapError::AddressInUse);
        }
        if pos < len && region.end() > self.vmas[pos].get().start {
            return Err(MmapError::AddressInUse);
        }

        // Extend the previous region, optionally swallowing the next one too.
        if pos > 0 {
            let mut prev = self.vmas[pos - 1].get();
            if prev.end() == region.start && prev.flags == region.flags {
                prev.pages += region.pages;
                if pos < len {
                    let next = self.vmas[pos].get();
                    if prev.end() == next.start && prev.flags == next.flags {
                        prev.pages += next.pages;
                        let mut j = pos;
                        while j + 1 < len {
                            self.vmas[j].set(self.vmas[j + 1].get());
                            j += 1;
                        }
                        self.vmas[pos - 1].set(prev);
                        self.vma_len.set(len - 1);
                        return Ok(());
                    }
                }
                self.vmas[pos - 1].set(prev);
                return Ok(());
            }
        }

        // Extend the next region backwards.
        if pos < len {
            let mut next = self.vmas[pos].get();
            if region.end() == next.start && next.flags == region.flags {
                next.start = region.start;
                next.pages += region.pages;
                self.vmas[pos].set(next);
                return Ok(());
            }
        }

        if len == MAX_VMAS {
            return Err(MmapError::NoSpace);
        }
        let mut j = len;
        while j > pos {
            self.vmas[j].set(self.vmas[j - 1].get());
            j -= 1;
        }
        self.vmas[pos].set(region);
        self.vma_len.set(len + 1);
        Ok(())
    }

    /// Number of regions left after removing `[start, end)`.
    fn vma_remove_len_locked(&self, start: usize, end: usize) -> usize {
        let len = self.vma_len.get();
        let mut count = 0;
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            if region.end() <= start || region.start >= end {
                count += 1;
            } else {
                if region.start < start {
                    count += 1;
                }
                if region.end() > end {
                    count += 1;
                }
            }
            i += 1;
        }
        count
    }

    /// Remove `[start, end)` from every overlapping VMA, splitting boundary
    /// regions as needed.  The caller holds `MM_LOCK` and has checked that
    /// the resulting table fits.
    fn vma_remove_range_locked(&self, start: usize, end: usize) -> Result<(), MmapError> {
        assert!(start < end && start.is_multiple_of(PAGE_SIZE) && end.is_multiple_of(PAGE_SIZE));
        if self.vma_remove_len_locked(start, end) > MAX_VMAS {
            return Err(MmapError::NoSpace);
        }
        let len = self.vma_len.get();
        let scratch = VMA_SCRATCH.lock();
        let mut n = 0;
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            if region.end() <= start || region.start >= end {
                scratch[n].set(region);
                n += 1;
            } else {
                if region.start < start {
                    scratch[n].set(VmRegion {
                        start: region.start,
                        pages: (start - region.start) / PAGE_SIZE,
                        flags: region.flags,
                    });
                    n += 1;
                }
                if region.end() > end {
                    scratch[n].set(VmRegion {
                        start: end,
                        pages: (region.end() - end) / PAGE_SIZE,
                        flags: region.flags,
                    });
                    n += 1;
                }
            }
            i += 1;
        }
        if n > MAX_VMAS {
            return Err(MmapError::NoSpace);
        }
        i = 0;
        while i < n {
            self.vmas[i].set(scratch[i].get());
            i += 1;
        }
        self.vma_len.set(n);
        Ok(())
    }

    /// True when every page in `[start, end)` is covered by a VMA.
    fn vma_contains_range_locked(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        let len = self.vma_len.get();
        let mut cursor = start;
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            if region.end() <= start {
                i += 1;
                continue;
            }
            if region.start > cursor {
                return false;
            }
            if region.end() > cursor {
                cursor = region.end();
                if cursor >= end {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    fn vma_flags_at_locked(&self, va: usize) -> Option<PteFlags> {
        let len = self.vma_len.get();
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            if va >= region.start && va < region.end() {
                return Some(region.flags);
            }
            if region.start > va {
                break;
            }
            i += 1;
        }
        None
    }

    /// First-fit gap in the runtime mmap window.  The caller holds `MM_LOCK`.
    fn vma_find_gap_locked(&self, pages: usize) -> Option<usize> {
        let size = pages * PAGE_SIZE;
        let len = self.vma_len.get();
        let mut cursor = USER_MMAP_BASE;
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            if region.end() <= USER_MMAP_BASE {
                i += 1;
                continue;
            }
            if region.start >= USER_MMAP_LIMIT {
                break;
            }
            if region.start > cursor && region.start - cursor >= size {
                return Some(cursor);
            }
            if region.end() > cursor {
                cursor = region.end();
            }
            i += 1;
        }
        if cursor.checked_add(size).is_some_and(|end| end <= USER_MMAP_LIMIT) {
            Some(cursor)
        } else {
            None
        }
    }

    /// Replace the flags of every page in `[start, end)`.  The range must
    /// already be covered by VMAs.  Caller holds `MM_LOCK`.
    fn vma_set_flags_locked(
        &self,
        start: usize,
        end: usize,
        flags: PteFlags,
    ) -> Result<(), MmapError> {
        if self.vma_remove_len_locked(start, end) > MAX_VMAS {
            return Err(MmapError::NoSpace);
        }
        self.vma_remove_range_locked(start, end)?;
        self.vma_insert_locked(VmRegion {
            start,
            pages: (end - start) / PAGE_SIZE,
            flags,
        })
    }

    /// Check VMA ordering, coverage and PTE/VMA flag agreement.  Test/debug;
    /// runs in task context and takes the per-mm locks.
    pub fn check_vmas(&self) {
        let _range = self.mmap_lock.lock();
        let _guard = MM_LOCK.lock();
        self.vma_check_locked();
    }

    fn vma_check_locked(&self) {
        let len = self.vma_len.get();
        assert!(len <= MAX_VMAS, "VMA table overflow");
        let mut previous_end = 0usize;
        let mut previous_flags = PteFlags::new(0);
        let pt = PageTable::from_root(self.root);
        let mem = KernelMem;
        let mut i = 0;
        while i < len {
            let region = self.vmas[i].get();
            assert!(region.pages > 0, "empty VMA");
            assert!(region.start.is_multiple_of(PAGE_SIZE), "unaligned VMA");
            assert!(region.end() > region.start, "empty VMA range");
            assert!(region.end() <= USER_LIMIT, "VMA outside user window");
            assert!(region.flags.user(), "non-user VMA");
            assert!(
                region.flags.is_none() || region.flags.valid(),
                "invalid VMA flags"
            );
            if i != 0 {
                assert!(region.start >= previous_end, "overlapping VMAs");
                assert!(
                    region.start != previous_end || region.flags != previous_flags,
                    "adjacent VMAs not coalesced"
                );
            }
            previous_end = region.end();
            previous_flags = region.flags;

            let mut va = region.start;
            while va < region.end() {
                if region.flags.is_none() {
                    assert!(
                        pt.translate(&mem, va).is_none(),
                        "PROT_NONE VMA page has a PTE"
                    );
                } else {
                    let (_, flags) = pt
                        .translate(&mem, va)
                        .expect("VMA page has no PTE");
                    // A writable VMA may be represented by a read-only COW
                    // PTE after fork; the first store copies the page.
                    let expected = if region.flags.writable() && flags.cow() {
                        PteFlags::new((region.flags.bits() & !PTE_W) | PTE_COW)
                    } else {
                        region.flags
                    };
                    assert_eq!(flags, expected, "PTE/VMA flags disagree");
                }
                va += PAGE_SIZE;
            }
            i += 1;
        }

        // Every user leaf must be represented by a VMA.
        let l1 = pte_pa(mem.read_pte(self.root, USER_ROOT_INDEX));
        if l1 != 0 {
            let mut i = 0;
            while i < 512 {
                let pte = mem.read_pte(l1, i);
                if pte & PTE_V != 0 {
                    assert!(!pte_is_leaf(pte), "user huge page");
                    let l0 = pte_pa(pte);
                    let mut j = 0;
                    while j < 512 {
                        let leaf = mem.read_pte(l0, j);
                        if leaf & PTE_V != 0 {
                            let va = USER_BASE + (i << 21) + (j << 12);
                            // The brk heap is a fixed window outside the VMA
                            // table; set_brk owns those PTEs.
                            if va < USER_HEAP_BASE {
                                assert!(
                                    self.vma_flags_at_locked(va).is_some(),
                                    "user PTE outside every VMA"
                                );
                            }
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }
    }

    /// Register a fixed loader mapping in the VMA table.  Used while an
    /// address space is being built, before it is visible to the scheduler.
    pub(crate) fn add_region(
        &self,
        start: usize,
        pages: usize,
        flags: PteFlags,
    ) -> Result<(), MmapError> {
        let _guard = MM_LOCK.lock();
        self.vma_insert_locked(VmRegion {
            start,
            pages,
            flags,
        })
    }

    fn copy_vmas_to(&self, dst: *mut AddressSpace) {
        let len = self.vma_len.get();
        assert!(len <= MAX_VMAS);
        let mut i = 0;
        while i < len {
            unsafe { (*dst).vmas[i].set(self.vmas[i].get()) };
            i += 1;
        }
        unsafe { (*dst).vma_len.set(len) };
    }

    /// Deep-copy this address space for `fork`/`vfork`.  Plain `fork` only
    /// calls it for a single-threaded process; `vfork` may call it while
    /// other threads share the mm, and the child immediately execs.  Takes
    /// `mmap_lock` internally and returns a new, inactive address space with
    /// its own ASID.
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
                        let va = USER_BASE + (i << 21) + (j << 12);
                        // Take MM_LOCK for the parent-side transition so a
                        // concurrent COW fault cannot change the leaf between
                        // the read, the refcount bump and the write-back.
                        let leaf;
                        let child_leaf;
                        let pa;
                        let shared;
                        {
                            let _guard = MM_LOCK.lock();
                            leaf = mem.read_pte(src_l0, j);
                            if leaf & PTE_V == 0 {
                                j += 1;
                                continue;
                            }
                            assert!(pte_is_leaf(leaf), "non-leaf in L0 table");
                            pa = pte_pa(leaf);
                            shared =
                                crate::ramfb::is_fb_phys(pa) || crate::tmpfs::is_phys(pa);
                            child_leaf = if shared {
                                leaf
                            } else {
                                if frames::share_frame(PhysFrame::from_address(pa)).is_err() {
                                    drop(_guard);
                                    unsafe { AddressSpace::destroy(dst) };
                                    return None;
                                }
                                if leaf & PTE_W != 0 {
                                    // Both sides become read-only; the first
                                    // store copies the page.
                                    let cow = (leaf & !PTE_W) | PTE_COW;
                                    mem.write_pte(src_l0, j, cow);
                                    cow
                                } else {
                                    leaf
                                }
                            };
                        }

                        if dst_pt.copy_leaf(&mut mem, va, child_leaf, pa).is_err() {
                            if !shared {
                                let _ = frames::free_frame(PhysFrame::from_address(pa));
                            }
                            unsafe { AddressSpace::destroy(dst) };
                            return None;
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }

        // The parent's writable mappings are read-only now.  Flush stale
        // writable TLB entries on every hart that has this mm loaded before
        // the fork can return to user mode.
        let me = this_cpu().id as usize;
        let mask = {
            let _guard = MM_LOCK.lock();
            self.active_mask() | (1usize << me)
        };
        paging::shootdown_all(mask);

        unsafe {
            (*dst).entry = self.entry;
            (*dst).stack_top = self.stack_top;
            (*dst).phdr = self.phdr;
            (*dst).phnum = self.phnum;
            (*dst).phentsize = self.phentsize;
            (*dst).image_entry = self.image_entry;
            (*dst).interp_base = self.interp_base;
            (*dst).exec_path = self.exec_path;
            (*dst).exec_path_len = self.exec_path_len;
            (*dst).cwd = self.cwd;
            (*dst).cwd_len = self.cwd_len;
            (*dst).brk.set(self.brk.get());
        }
        self.copy_vmas_to(dst);
        unsafe {
            // Copy entry by entry: with 256 fds the table is too large to
            // stage on the kernel stack during fork.
            let src = self.fds.lock();
            let mut dst_table = (*dst).fds.lock();
            let mut fd = 0;
            while fd < MAX_FDS {
                let entry = src.entries[fd];
                if !matches!(entry, FdKind::Empty) {
                    retain_entry(&entry);
                }
                dst_table.entries[fd] = entry;
                dst_table.cloexec[fd] = src.cloexec[fd];
                fd += 1;
            }
        }
        if VERIFY_FORK_COPY.load(Ordering::Acquire) {
            self.verify_copy(dst);
        }
        Some(dst)
    }

    /// Resolve a user store fault on a copy-on-write page.  Returns true
    /// when the fault was handled and the store can be retried.
    pub fn cow_fault(&self, stval: usize) -> bool {
        let va = stval & !(PAGE_SIZE - 1);
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mask;
        let mut old_pa = 0usize;
        let mut new_pa = 0usize;
        let mut cow = false;
        {
            let _guard = MM_LOCK.lock();
            let (table, index, pte) = match pt.walk_leaf(&mem, va) {
                Ok(value) => value,
                Err(_) => return false,
            };
            if pte & crate::paging_core::PTE_U == 0 {
                return false;
            }
            let me = this_cpu().id as usize;
            mask = self.active_mask() | (1usize << me);
            if pte & PTE_COW == 0 {
                // A writable PTE that still faults is a stale TLB entry from
                // before the fork write-protected the page.  A read-only PTE
                // without COW is a genuine protection fault.
                if pte & PTE_W == 0 {
                    return false;
                }
            } else {
                cow = true;
                old_pa = pte_pa(pte);
                let frame = match frames::alloc_frame() {
                    Some(frame) => frame,
                    None => return false,
                };
                let fresh_pa = frame.address();
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        old_pa as *const u8,
                        fresh_pa as *mut u8,
                        PAGE_SIZE,
                    );
                }
                let flags = pte_flags(pte);
                let new_pte = crate::paging_core::pte_from_pa(
                    fresh_pa,
                    PteFlags::new((flags.bits() & !PTE_COW) | PTE_W),
                );
                mem.write_pte(table, index, new_pte);
                new_pa = fresh_pa;
            }
        }

        // Flush every hart that has this mm loaded before the old frame can
        // be released; a stale read TLB entry must not outlive the frame.
        let irq = crate::cpu::irq_save();
        crate::cpu::enable_irqs();
        paging::shootdown(va, self.asid, mask);
        crate::cpu::irq_restore(irq);

        if cow {
            let _ = frames::free_frame(PhysFrame::from_address(old_pa));
            crate::trace::record(
                crate::trace::MM_COW,
                va as u64,
                old_pa as u64,
                new_pa as u64,
            );
        }
        true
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
                            assert_eq!(
                                pa,
                                pte_pa(leaf),
                                "fork_copy: COW page was copied eagerly"
                            );
                            assert_eq!(
                                flags, pte_flags(leaf),
                                "fork_copy: destination flags changed"
                            );
                            if !crate::ramfb::is_fb_phys(pa)
                                && !crate::tmpfs::is_phys(pa)
                            {
                                assert!(
                                    frames::refs(PhysFrame::from_address(pa)) >= 2,
                                    "fork_copy: shared frame refcount not raised"
                                );
                            }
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
        assert_eq!(unsafe { (*dst).vma_len.get() }, self.vma_len.get());
        let mut i = 0;
        while i < self.vma_len.get() {
            let a = self.vmas[i].get();
            let b = unsafe { (*dst).vmas[i].get() };
            assert_eq!(a, b, "fork_copy: VMA mismatch");
            i += 1;
        }
    }

    /// Open a path through the VFS and install a descriptor.
    pub fn open_path(&self, path: &[u8], flags: u32) -> Result<usize, isize> {
        let opened = crate::vfs::open(path, flags)?;
        let mut node = opened.node;
        if let crate::vfs::Node::Dev(crate::devfs::Dev::Tty) = node {
            if let Some(crate::devfs::Dev::PtySlave(index)) = self.dev_fd(0) {
                crate::pty::open_slave(index)?;
                node = crate::vfs::Node::Dev(crate::devfs::Dev::PtySlave(index));
            }
        }
        if let crate::vfs::Node::Dev(crate::devfs::Dev::Ptmx) = node {
            let index = crate::pty::create_master()?;
            node = crate::vfs::Node::Dev(crate::devfs::Dev::PtyMaster(index));
        }
        if let crate::vfs::Node::Dev(crate::devfs::Dev::PtySlave(index)) = node {
            crate::pty::open_slave(index)?;
        }
        let entry = match node {
            crate::vfs::Node::InitFile { data, ino, mode } => FdKind::File {
                data,
                offset: 0,
                ino,
                mode,
                path: opened.path,
                path_len: opened.path_len,
            },
            crate::vfs::Node::MemFile { store, index } => FdKind::Mem {
                store,
                index,
                offset: 0,
                append: flags & 0x400 != 0,
                anon: false,
            },
            crate::vfs::Node::Dir(kind) => FdKind::Dir {
                path: opened.path,
                path_len: opened.path_len,
                index: 0,
                kind,
            },
            crate::vfs::Node::Dev(node) => match node {
                crate::devfs::Dev::Console | crate::devfs::Dev::Tty => match flags & 0x3 {
                    0x0 => FdKind::ConsoleIn,
                    0x1 => FdKind::ConsoleOut,
                    _ => FdKind::ConsoleRw,
                },
                _ => FdKind::Dev {
                    node,
                    offset: 0,
                    nonblock: flags & 0x800 != 0,
                },
            },
            crate::vfs::Node::ProcFile(file) => FdKind::Proc { file, offset: 0 },
            crate::vfs::Node::MemLink { .. } | crate::vfs::Node::ProcLink(_)
            | crate::vfs::Node::SysLink(_) => return Err(ELOOP),
            crate::vfs::Node::UnixSocket => return Err(EACCES),
        };
        let mut table = self.fds.lock();
        let fd = table
            .entries
            .iter()
            .position(|entry| matches!(entry, FdKind::Empty))
            .ok_or(EMFILE)?;
        table.entries[fd] = entry;
        Ok(fd)
    }

    /// Write to an open tmpfs fd.  The source is a kernel buffer already
    /// copied from user space by the syscall layer.
    pub fn write_fd(&self, fd: usize, src: &[u8]) -> Result<usize, isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::Mem {
                store,
                index,
                offset,
                append,
                ..
            }) => {
                let n = store.store().write(*index, *offset, src, *append)?;
                if !*append {
                    *offset += n;
                } else {
                    *offset = store.store().len(*index).ok_or(ENOENT)?;
                }
                Ok(n)
            }
            Some(FdKind::ConsoleOut) | Some(FdKind::ConsoleRw) => {
                crate::console::write_bytes(src);
                Ok(src.len())
            }
            Some(FdKind::File { .. }) => Err(EBADF),
            Some(FdKind::Dir { .. }) => Err(EISDIR),
            Some(FdKind::Pipe { index, read: false }) => crate::pipe::write(*index, src),
            Some(FdKind::Pipe { read: true, .. }) => Err(EBADF),
            Some(FdKind::Dev { node, .. }) => crate::devfs::write(*node, src),
            Some(FdKind::Proc { .. }) => Err(EACCES),
            Some(FdKind::Event(index)) => crate::eventfd::write(*index, src),
            Some(FdKind::Socket(index)) => crate::unix_socket::write(*index, src),
            Some(FdKind::Timer(_)) | Some(FdKind::Signal(_)) | Some(FdKind::Epoll(_)) => {
                Err(EINVAL)
            }
            Some(FdKind::ConsoleIn) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }

    /// Move the descriptor table across `execve`, retaining shared pipes.
    pub fn inherit_fds(&self, old: &AddressSpace) {
        // Avoid staging the whole FdTable on the kernel stack; XFCE's larger
        // descriptor table would otherwise crowd the trap frame.
        let src = old.fds.lock();
        let mut dst = self.fds.lock();
        for entry in &mut dst.entries {
            if !matches!(entry, FdKind::Empty) {
                release_entry(entry);
            }
        }
        let mut fd = 0;
        while fd < MAX_FDS {
            if matches!(src.entries[fd], FdKind::Empty) || src.cloexec[fd] {
                dst.entries[fd] = FdKind::Empty;
            } else {
                retain_entry(&src.entries[fd]);
                dst.entries[fd] = src.entries[fd];
            }
            dst.cloexec[fd] = false;
            fd += 1;
        }
    }

    pub fn fd_cloexec(&self, fd: usize) -> Result<bool, isize> {
        let table = self.fds.lock();
        if matches!(table.entries.get(fd), Some(FdKind::Empty) | None) {
            return Err(EBADF);
        }
        Ok(table.cloexec[fd])
    }

    pub fn set_fd_cloexec(&self, fd: usize, cloexec: bool) -> Result<(), isize> {
        let mut table = self.fds.lock();
        if matches!(table.entries.get(fd), Some(FdKind::Empty) | None) {
            return Err(EBADF);
        }
        table.cloexec[fd] = cloexec;
        Ok(())
    }

    pub fn create_pipe(&self) -> Result<(usize, usize), isize> {
        let index = crate::pipe::create().ok_or(EMFILE)?;
        let mut table = self.fds.lock();
        let mut read_fd = None;
        let mut write_fd = None;
        let mut i = 0;
        while i < MAX_FDS {
            if matches!(table.entries[i], FdKind::Empty) {
                if read_fd.is_none() {
                    read_fd = Some(i);
                } else if write_fd.is_none() {
                    write_fd = Some(i);
                    break;
                }
            }
            i += 1;
        }
        match (read_fd, write_fd) {
            (Some(read_fd), Some(write_fd)) => {
                table.entries[read_fd] = FdKind::Pipe { index, read: true };
                table.entries[write_fd] = FdKind::Pipe { index, read: false };
                table.cloexec[read_fd] = false;
                table.cloexec[write_fd] = false;
                Ok((read_fd, write_fd))
            }
            _ => {
                crate::pipe::release(index, true);
                crate::pipe::release(index, false);
                Err(EMFILE)
            }
        }
    }

    fn install_entry(&self, entry: FdKind) -> Result<usize, isize> {
        let mut table = self.fds.lock();
        let fd = table
            .entries
            .iter()
            .position(|slot| matches!(slot, FdKind::Empty))
            .ok_or(EMFILE)?;
        table.entries[fd] = entry;
        table.cloexec[fd] = false;
        Ok(fd)
    }

    pub fn create_eventfd(&self, init: u32, flags: u32) -> Result<usize, isize> {
        let index = crate::eventfd::create(init, flags).ok_or(EMFILE)?;
        self.install_entry(FdKind::Event(index))
    }

    pub fn create_timerfd(&self, clockid: u32, flags: u32) -> Result<usize, isize> {
        let index = crate::timerfd::create(clockid, flags).ok_or(EMFILE)?;
        self.install_entry(FdKind::Timer(index))
    }

    pub fn create_signalfd(&self, mask: u32, flags: u32) -> Result<usize, isize> {
        let index = crate::signalfd::create(mask, flags).ok_or(EMFILE)?;
        self.install_entry(FdKind::Signal(index))
    }

    pub fn create_memfd(&self) -> Result<usize, isize> {
        let index = crate::tmpfs::TMP.create_anon()?;
        self.install_entry(FdKind::Mem {
            store: crate::vfs::MemStore::Tmp,
            index,
            offset: 0,
            append: false,
            anon: true,
        })
    }

    pub fn create_epoll(&self, flags: u32) -> Result<usize, isize> {
        let index = crate::epoll::create(flags).ok_or(EMFILE)?;
        self.install_entry(FdKind::Epoll(index))
    }

    pub fn update_signalfd(&self, fd: usize, mask: u32) -> Result<(), isize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Signal(index)) => crate::signalfd::set_mask(*index, mask),
            _ => Err(EBADF),
        }
    }


    pub fn timer_fd(&self, fd: usize) -> Option<usize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Timer(index)) => Some(*index),
            _ => None,
        }
    }


    pub fn epoll_fd(&self, fd: usize) -> Option<usize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Epoll(index)) => Some(*index),
            _ => None,
        }
    }

    pub fn socket_fd(&self, fd: usize) -> Option<usize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Socket(index)) => Some(*index),
            _ => None,
        }
    }

    pub fn install_pidfd(&self, pid: u32) -> Result<usize, isize> {
        self.install_entry(FdKind::Pidfd { pid })
    }

    pub fn install_socket(&self, index: usize) -> Result<usize, isize> {
        match self.install_entry(FdKind::Socket(index)) {
            Ok(fd) => Ok(fd),
            Err(error) => {
                crate::unix_socket::release(index);
                Err(error)
            }
        }
    }

    pub fn mem_fd(&self, fd: usize) -> Option<(crate::vfs::MemStore, usize)> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Mem { store, index, .. }) => Some((*store, *index)),
            _ => None,
        }
    }

    pub fn is_nonblock(&self, fd: usize) -> bool {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Event(index)) => crate::eventfd::nonblock(*index),
            Some(FdKind::Timer(index)) => crate::timerfd::nonblock(*index),
            Some(FdKind::Signal(index)) => crate::signalfd::nonblock(*index),
            Some(FdKind::Socket(index)) => crate::unix_socket::nonblock(*index),
            Some(FdKind::Pipe { index, .. }) => crate::pipe::nonblock(*index),
            Some(FdKind::Dev { nonblock, .. }) => *nonblock,
            _ => false,
        }
    }

    pub fn set_nonblock(&self, fd: usize, nonblock: bool) -> Result<(), isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::Event(index)) => {
                crate::eventfd::set_nonblock(*index, nonblock);
                Ok(())
            }
            Some(FdKind::Timer(index)) => {
                crate::timerfd::set_nonblock(*index, nonblock);
                Ok(())
            }
            Some(FdKind::Signal(index)) => {
                crate::signalfd::set_nonblock(*index, nonblock);
                Ok(())
            }
            Some(FdKind::Epoll(_)) => Ok(()),
            Some(FdKind::Pipe { index, .. }) => {
                crate::pipe::set_nonblock(*index, nonblock);
                Ok(())
            }
            Some(FdKind::Socket(index)) => {
                crate::unix_socket::set_nonblock(*index, nonblock);
                Ok(())
            }
            // O_NONBLOCK is accepted and ignored for ordinary files,
            // directories, devices and procfs entries.
            Some(FdKind::File { .. })
            | Some(FdKind::Mem { .. })
            | Some(FdKind::Dir { .. })
            | Some(FdKind::Proc { .. })
            | Some(FdKind::ConsoleIn)
            | Some(FdKind::ConsoleOut)
            | Some(FdKind::ConsoleRw) => Ok(()),
            Some(FdKind::Dev { nonblock: nb, .. }) => {
                *nb = nonblock;
                Ok(())
            }
            _ => Err(EBADF),
        }
    }

    /// True for descriptors whose reads should return as soon as some data
    /// is available instead of filling the whole user buffer.
    pub fn is_short_read(&self, fd: usize) -> bool {
        let table = self.fds.lock();
        matches!(
            table.entries.get(fd),
            Some(FdKind::Event(_))
                | Some(FdKind::Timer(_))
                | Some(FdKind::Signal(_))
                | Some(FdKind::Socket(_))
                | Some(FdKind::Pipe { .. })
                | Some(FdKind::Dev { .. })
        )
    }

    /// Poll one descriptor.  Returns Linux POLL* bits.
    pub fn poll_fd(&self, fd: usize, events: u16) -> u16 {
        const POLLIN: u16 = 0x1;
        const POLLOUT: u16 = 0x4;
        const POLLERR: u16 = 0x8;
        const POLLHUP: u16 = 0x10;
        const POLLNVAL: u16 = 0x20;
        let table = self.fds.lock();
        let entry = match table.entries.get(fd) {
            Some(entry) => entry,
            None => return POLLNVAL,
        };
        let revents = match entry {
            FdKind::Empty => POLLNVAL,
            FdKind::Pipe { index, read } => {
                let (ready, gone) = crate::pipe::poll(*index, *read);
                let mut revents = 0;
                if *read {
                    if ready {
                        revents |= POLLIN;
                    }
                    if gone {
                        revents |= POLLHUP;
                    }
                } else {
                    if ready {
                        revents |= POLLOUT;
                    }
                    if gone {
                        revents |= POLLERR;
                    }
                }
                revents
            }
            FdKind::Event(index) => {
                let (ready, gone) = crate::eventfd::poll(*index);
                let mut revents = if ready { POLLIN } else { 0 };
                if gone {
                    revents |= POLLERR;
                }
                revents
            }
            FdKind::Timer(index) => {
                let (ready, gone) = crate::timerfd::poll(*index);
                let mut revents = if ready { POLLIN } else { 0 };
                if gone {
                    revents |= POLLERR;
                }
                revents
            }
            FdKind::Signal(index) => {
                let (ready, gone) = crate::signalfd::poll(*index);
                let mut revents = if ready { POLLIN } else { 0 };
                if gone {
                    revents |= POLLERR;
                }
                revents
            }
            FdKind::Epoll(index) => {
                let mm = self as *const AddressSpace as *mut AddressSpace;
                if crate::epoll::any_ready(mm, *index) {
                    POLLIN
                } else {
                    0
                }
            }
            FdKind::ConsoleIn | FdKind::ConsoleRw => {
                let mut revents = 0;
                if crate::console::data_ready() {
                    revents |= POLLIN;
                }
                if matches!(entry, FdKind::ConsoleRw) {
                    revents |= POLLOUT;
                }
                revents
            }
            FdKind::ConsoleOut => POLLOUT,
            FdKind::Dev { node, .. } => match node {
                crate::devfs::Dev::Input(index) => {
                    if crate::virtio_input::has_event(*index) {
                        POLLIN
                    } else {
                        0
                    }
                }
                crate::devfs::Dev::Fb => events & (POLLIN | POLLOUT),
                crate::devfs::Dev::PtyMaster(index) => {
                    crate::pty::poll_master(*index, events)
                }
                crate::devfs::Dev::PtySlave(index) => {
                    crate::pty::poll_slave(*index, events)
                }
                _ => events & (POLLIN | POLLOUT),
            },
            FdKind::File { .. }
            | FdKind::Mem { .. }
            | FdKind::Dir { .. }
            | FdKind::Proc { .. } => events & (POLLIN | POLLOUT),
            FdKind::Socket(index) => crate::unix_socket::poll(*index, events),
            FdKind::Pidfd { .. } => 0,
        };
        // POLLERR/POLLHUP/POLLNVAL are always reported; readiness bits
        // (POLLIN/POLLOUT) only when the caller asked for them.
        revents & (events | POLLERR | POLLHUP | POLLNVAL)
    }

    pub fn is_console_in(&self, fd: usize) -> bool {
        let table = self.fds.lock();
        matches!(
            table.entries.get(fd),
            Some(FdKind::ConsoleIn) | Some(FdKind::ConsoleRw)
        )
    }


    pub fn dev_fd(&self, fd: usize) -> Option<crate::devfs::Dev> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::Dev { node, .. }) => Some(*node),
            _ => None,
        }
    }

    pub fn is_fb_fd(&self, fd: usize) -> bool {
        self.dev_fd(fd) == Some(crate::devfs::Dev::Fb)
    }

    pub fn is_tty_fd(&self, fd: usize) -> bool {
        let table = self.fds.lock();
        matches!(
            table.entries.get(fd),
            Some(FdKind::ConsoleIn) | Some(FdKind::ConsoleOut) | Some(FdKind::ConsoleRw)
        )
    }

    /// Return the pipe index and direction when `fd` is a pipe end.

    /// Return the next dirent for an open directory and advance its offset.
    pub fn read_dir_entry(&self, fd: usize) -> Result<Option<crate::fs::DirEntry>, isize> {
        let (path, path_len, mut index, kind) = {
            let table = self.fds.lock();
            match table.entries.get(fd) {
                Some(FdKind::Dir {
                    path,
                    path_len,
                    index,
                    kind,
                }) => {
                    let mut out = [0u8; 64];
                    out[..*path_len].copy_from_slice(&path[..*path_len]);
                    (out, *path_len, *index, *kind)
                }
                _ => return Err(EBADF),
            }
        };
        let entry = crate::vfs::dir_entry(&path[..path_len], kind, index);
        if entry.is_some() {
            index += 1;
            let mut table = self.fds.lock();
            if let Some(FdKind::Dir {
                index: slot,
                kind: slot_kind,
                ..
            }) = table.entries.get_mut(fd)
            {
                if *slot_kind == kind {
                    *slot = index;
                }
            }
        }
        Ok(entry)
    }

    /// Return the nth open descriptor, for `/proc/<pid>/fd` listings.
    pub fn nth_fd(&self, index: usize) -> Option<usize> {
        let table = self.fds.lock();
        let mut n = 0;
        let mut fd = 0;
        while fd < MAX_FDS {
            if !matches!(table.entries[fd], FdKind::Empty) {
                if n == index {
                    return Some(fd);
                }
                n += 1;
            }
            fd += 1;
        }
        None
    }

    /// Format a symlink target for `/proc/<pid>/fd/<n>`.
    pub fn fd_link(&self, fd: usize, out: &mut [u8]) -> Option<usize> {
        let table = self.fds.lock();
        let entry = table.entries.get(fd)?;
        let mut buf = [0u8; 64];
        let len = match entry {
            FdKind::Empty => return None,
            FdKind::ConsoleIn | FdKind::ConsoleOut | FdKind::ConsoleRw => {
                buf[..12].copy_from_slice(b"/dev/console");
                12
            }
            FdKind::File { path, path_len, .. } => {
                let n = core::cmp::min(*path_len, buf.len());
                buf[..n].copy_from_slice(&path[..n]);
                n
            }
            FdKind::Mem { .. } => {
                buf[..5].copy_from_slice(b"/anon");
                5
            }
            FdKind::Pidfd { pid } => {
                let mut n = 0;
                buf[..5].copy_from_slice(b"pidfd");
                n += 5;
                let mut value = *pid as u64;
                let mut tmp = [0u8; 20];
                let mut i = tmp.len();
                if value == 0 {
                    tmp[19] = b'0';
                    i = 19;
                }
                while value != 0 {
                    i -= 1;
                    tmp[i] = b'0' + (value % 10) as u8;
                    value /= 10;
                }
                let digits = tmp.len() - i;
                buf[n..n + digits].copy_from_slice(&tmp[i..]);
                n + digits
            }
            FdKind::Dir { path, path_len, .. } => {
                let n = core::cmp::min(*path_len, buf.len());
                buf[..n].copy_from_slice(&path[..n]);
                n
            }
            FdKind::Pipe { index, .. } => {
                let mut n = 0;
                buf[..5].copy_from_slice(b"pipe:");
                n += 5;
                let mut value = *index as u64;
                let mut tmp = [0u8; 20];
                let mut i = tmp.len();
                if value == 0 {
                    tmp[19] = b'0';
                    i = 19;
                }
                while value != 0 {
                    i -= 1;
                    tmp[i] = b'0' + (value % 10) as u8;
                    value /= 10;
                }
                let digits = 20 - i;
                buf[n..n + digits].copy_from_slice(&tmp[i..]);
                n += digits;
                n
            }
            FdKind::Dev { node, .. } => match node {
                crate::devfs::Dev::PtyMaster(_) => {
                    buf[..9].copy_from_slice(b"/dev/ptmx");
                    9
                }
                crate::devfs::Dev::PtySlave(index) => {
                    buf[..9].copy_from_slice(b"/dev/pts/");
                    let mut value = *index;
                    let mut digits = [0u8; 20];
                    let mut i = digits.len();
                    if value == 0 {
                        i -= 1;
                        digits[i] = b'0';
                    }
                    while value != 0 {
                        i -= 1;
                        digits[i] = b'0' + (value % 10) as u8;
                        value /= 10;
                    }
                    let n = digits.len() - i;
                    buf[9..9 + n].copy_from_slice(&digits[i..]);
                    9 + n
                }
                _ => {
                    buf[..5].copy_from_slice(b"/dev/");
                    let name = crate::devfs::name(*node);
                    buf[5..5 + name.len()].copy_from_slice(name);
                    5 + name.len()
                }
            },
            FdKind::Proc { .. } => {
                buf[..5].copy_from_slice(b"proc:");
                5
            }
            FdKind::Event(_) => {
                buf[..9].copy_from_slice(b"anon:event");
                9
            }
            FdKind::Timer(_) => {
                buf[..9].copy_from_slice(b"anon:timer");
                9
            }
            FdKind::Signal(_) => {
                buf[..10].copy_from_slice(b"anon:signal");
                10
            }
            FdKind::Epoll(_) => {
                buf[..9].copy_from_slice(b"anon:epoll");
                9
            }
            FdKind::Socket(_) => {
                buf[..7].copy_from_slice(b"socket:");
                7
            }
        };
        let n = core::cmp::min(out.len(), len);
        out[..n].copy_from_slice(&buf[..n]);
        Some(n)
    }

    pub fn rewind_dir_entry(&self, fd: usize) -> Result<(), isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::Dir { index, .. }) => {
                *index = index.saturating_sub(1);
                Ok(())
            }
            _ => Err(EBADF),
        }
    }

    pub fn read_fd(&self, fd: usize, dst: &mut [u8]) -> Result<usize, isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::File { data, offset, .. }) => {
                let n = core::cmp::min(dst.len(), data.len().saturating_sub(*offset));
                dst[..n].copy_from_slice(&data[*offset..*offset + n]);
                *offset += n;
                Ok(n)
            }
            Some(FdKind::Mem {
                store,
                index,
                offset,
                ..
            }) => store.store().read(*index, *offset, dst).map(|n| {
                *offset += n;
                n
            }),
            Some(FdKind::Dir { .. }) => Err(EISDIR),
            Some(FdKind::Pipe { index, read: true }) => crate::pipe::read(*index, dst),
            Some(FdKind::Pipe { read: false, .. }) => Err(EBADF),
            Some(FdKind::Dev { node, .. }) => crate::devfs::read(*node, 0, dst),
            Some(FdKind::Proc { file, offset }) => {
                let n = crate::procfs::read(*file, *offset, dst)?;
                *offset += n;
                Ok(n)
            }
            Some(FdKind::Event(index)) => crate::eventfd::read(*index, dst),
            Some(FdKind::Timer(index)) => crate::timerfd::read(*index, dst),
            Some(FdKind::Signal(index)) => crate::signalfd::read(*index, dst),
            Some(FdKind::Socket(index)) => crate::unix_socket::read(*index, dst),
            Some(FdKind::Epoll(_)) => Err(EINVAL),
            Some(FdKind::ConsoleIn) | Some(FdKind::ConsoleRw) => Ok(0),
            Some(FdKind::ConsoleOut) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }

    pub fn truncate_fd(&self, fd: usize, len: usize) -> Result<(), isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::Mem {
                store,
                index,
                offset,
                ..
            }) => {
                store.store().truncate(*index, len)?;
                if *offset > len {
                    *offset = len;
                }
                Ok(())
            }
            Some(FdKind::File { .. }) => Err(EINVAL),
            Some(FdKind::Dir { .. }) => Err(EISDIR),
            Some(FdKind::Pipe { .. }) => Err(EINVAL),
            Some(FdKind::Dev { .. }) | Some(FdKind::Proc { .. }) => Err(EINVAL),
            Some(FdKind::Event(_))
            | Some(FdKind::Timer(_))
            | Some(FdKind::Signal(_))
            | Some(FdKind::Epoll(_))
            | Some(FdKind::Socket(_)) => Err(EINVAL),
            Some(FdKind::ConsoleIn)
            | Some(FdKind::ConsoleOut)
            | Some(FdKind::ConsoleRw) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }

    pub fn stat_fd(&self, fd: usize) -> Result<FdStat, isize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::File {
                data, ino, mode, ..
            }) => Ok(FdStat {
                mode: *mode,
                size: data.len(),
                ino: *ino,
                dev: 1,
            }),
            Some(FdKind::Mem { store, index, .. }) => Ok(FdStat {
                mode: 0o100644,
                size: store.store().len(*index).ok_or(ENOENT)?,
                ino: store.store().inode(*index)?,
                dev: match store {
                    crate::vfs::MemStore::Tmp => 2,
                    crate::vfs::MemStore::Persist => 5,
                    crate::vfs::MemStore::Run => 6,
                    crate::vfs::MemStore::Shm => 7,
                },
            }),
            Some(FdKind::Dir { path, path_len, .. }) => Ok(match crate::vfs::stat(&path[..*path_len], true) {
                Ok(stat) => FdStat {
                    mode: stat.mode,
                    size: stat.size,
                    ino: stat.ino,
                    dev: stat.dev as u64,
                },
                Err(_) => FdStat {
                    mode: 0o040755,
                    size: 4096,
                    ino: 1,
                    dev: 0,
                },
            }),
            Some(FdKind::Pipe { index, .. }) => Ok(FdStat {
                mode: 0o010600,
                size: 0,
                ino: 0x3000 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::Dev { node, .. }) => Ok(FdStat {
                mode: crate::devfs::mode(*node),
                size: 0,
                ino: crate::devfs::inode(*node),
                dev: 3,
            }),
            Some(FdKind::Proc { file, .. }) => Ok(FdStat {
                mode: 0o100444,
                size: crate::procfs::len(*file),
                ino: crate::procfs::inode(*file),
                dev: 4,
            }),
            Some(FdKind::Event(index)) => Ok(FdStat {
                mode: 0o100600,
                size: 8,
                ino: 0x7000 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::Timer(index)) => Ok(FdStat {
                mode: 0o100600,
                size: 8,
                ino: 0x7100 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::Signal(index)) => Ok(FdStat {
                mode: 0o100600,
                size: 128,
                ino: 0x7200 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::Epoll(index)) => Ok(FdStat {
                mode: 0o100600,
                size: 0,
                ino: 0x7300 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::Socket(index)) => Ok(FdStat {
                mode: 0o140777,
                size: 0,
                ino: 0x7400 + *index as u64,
                dev: 0,
            }),
            Some(FdKind::ConsoleIn)
            | Some(FdKind::ConsoleOut)
            | Some(FdKind::ConsoleRw) => Ok(FdStat {
                mode: 0o020666,
                size: 0,
                ino: 0,
                dev: 0,
            }),
            _ => Err(EBADF),
        }
    }

    /// Borrow a file's bytes for a page mapping.  The slice is limited to
    /// the bytes actually present; the caller zero-fills the rest.
    fn file_bytes(&self, fd: usize, offset: usize, len: usize) -> Result<&'static [u8], isize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::File { data, .. }) => {
                if offset >= data.len() {
                    return Ok(&[]);
                }
                let end = core::cmp::min(data.len(), offset.saturating_add(len));
                Ok(&data[offset..end])
            }
            Some(FdKind::Mem { .. }) => Err(EINVAL),
            Some(FdKind::Dir { .. }) => Err(EISDIR),
            Some(FdKind::Pipe { .. }) => Err(EINVAL),
            Some(FdKind::Dev { .. }) | Some(FdKind::Proc { .. }) => Err(EINVAL),
            Some(FdKind::Event(_))
            | Some(FdKind::Timer(_))
            | Some(FdKind::Signal(_))
            | Some(FdKind::Epoll(_))
            | Some(FdKind::Socket(_)) => Err(EINVAL),
            Some(FdKind::ConsoleIn)
            | Some(FdKind::ConsoleOut)
            | Some(FdKind::ConsoleRw) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }

    /// Read at an explicit offset without changing the file position.
    pub fn pread_fd(&self, fd: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
        let table = self.fds.lock();
        match table.entries.get(fd) {
            Some(FdKind::File { data, .. }) => {
                if offset >= data.len() {
                    return Ok(0);
                }
                let n = core::cmp::min(dst.len(), data.len() - offset);
                dst[..n].copy_from_slice(&data[offset..offset + n]);
                Ok(n)
            }
            Some(FdKind::Mem { store, index, .. }) => store.store().read(*index, offset, dst),
            Some(FdKind::Dir { .. }) => Err(EISDIR),
            Some(FdKind::Pipe { index, read: true }) => crate::pipe::read(*index, dst),
            Some(FdKind::Pipe { read: false, .. }) => Err(EBADF),
            Some(FdKind::Dev { node, .. }) => crate::devfs::read(*node, offset, dst),
            Some(FdKind::Proc { file, .. }) => crate::procfs::read(*file, offset, dst),
            Some(FdKind::Event(index)) => crate::eventfd::read(*index, dst),
            Some(FdKind::Timer(index)) => crate::timerfd::read(*index, dst),
            Some(FdKind::Signal(index)) => crate::signalfd::read(*index, dst),
            Some(FdKind::Socket(_)) => Err(ESPIPE),
            Some(FdKind::Epoll(_)) => Err(EINVAL),
            Some(FdKind::ConsoleIn) | Some(FdKind::ConsoleRw) => Ok(0),
            Some(FdKind::ConsoleOut) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }

    /// Duplicate `fd` into the lowest free slot at or above `min_fd`.
    pub fn dup_fd(&self, fd: usize, min_fd: usize) -> Result<usize, isize> {
        let mut table = self.fds.lock();
        let entry = match table.entries.get(fd) {
            Some(entry) if !matches!(entry, FdKind::Empty) => *entry,
            _ => return Err(EBADF),
        };
        let target = table
            .entries
            .iter()
            .enumerate()
            .skip(min_fd)
            .position(|(_, slot)| matches!(slot, FdKind::Empty))
            .map(|offset| offset + min_fd)
            .ok_or(EMFILE)?;
        retain_entry(&entry);
        table.entries[target] = entry;
        table.cloexec[target] = false;
        Ok(target)
    }

    /// Duplicate `fd` to exactly `target`, replacing any previous entry.
    pub fn dup_fd_at(&self, fd: usize, target: usize) -> Result<usize, isize> {
        if target >= MAX_FDS {
            return Err(EBADF);
        }
        let mut table = self.fds.lock();
        let entry = match table.entries.get(fd) {
            Some(entry) if !matches!(entry, FdKind::Empty) => *entry,
            _ => return Err(EBADF),
        };
        release_entry(&table.entries[target]);
        retain_entry(&entry);
        table.entries[target] = entry;
        table.cloexec[target] = false;
        Ok(target)
    }

    pub fn close_fd(&self, fd: usize) -> Result<(), isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(entry) if !matches!(entry, FdKind::Empty) => {
                release_entry(entry);
                *entry = FdKind::Empty;
                table.cloexec[fd] = false;
                Ok(())
            }
            _ => Err(EBADF),
        }
    }

    pub fn lseek_fd(&self, fd: usize, offset: isize, whence: usize) -> Result<usize, isize> {
        let mut table = self.fds.lock();
        match table.entries.get_mut(fd) {
            Some(FdKind::File {
                data, offset: pos, ..
            }) => {
                let base = match whence {
                    0 => 0isize,
                    1 => *pos as isize,
                    2 => data.len() as isize,
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(offset).ok_or(EINVAL)?;
                if new < 0 {
                    return Err(EINVAL);
                }
                *pos = new as usize;
                Ok(new as usize)
            }
            Some(FdKind::Dir { index, .. }) => {
                let base = match whence {
                    0 => 0isize,
                    1 => *index as isize,
                    2 => return Err(EINVAL),
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(offset).ok_or(EINVAL)?;
                if new < 0 {
                    return Err(EINVAL);
                }
                *index = new as usize;
                Ok(new as usize)
            }
            Some(FdKind::Mem {
                store,
                index,
                offset: pos,
                append,
                ..
            }) => {
                let len = store.store().len(*index).ok_or(ENOENT)?;
                let base = match whence {
                    0 => 0isize,
                    1 => *pos as isize,
                    2 => len as isize,
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(offset).ok_or(EINVAL)?;
                if new < 0 {
                    return Err(EINVAL);
                }
                *pos = new as usize;
                *append = false;
                Ok(new as usize)
            }
            Some(FdKind::Dev { offset: pos, .. }) => {
                let base = match whence {
                    0 => 0isize,
                    1 => *pos as isize,
                    2 => *pos as isize,
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(offset).ok_or(EINVAL)?;
                if new < 0 {
                    return Err(EINVAL);
                }
                *pos = new as usize;
                Ok(new as usize)
            }
            Some(FdKind::Proc {
                file,
                offset: pos,
            }) => {
                let len = crate::procfs::len(*file);
                let base = match whence {
                    0 => 0isize,
                    1 => *pos as isize,
                    2 => len as isize,
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(offset).ok_or(EINVAL)?;
                if new < 0 {
                    return Err(EINVAL);
                }
                *pos = new as usize;
                Ok(new as usize)
            }
            Some(FdKind::Event(_))
            | Some(FdKind::Timer(_))
            | Some(FdKind::Signal(_))
            | Some(FdKind::Epoll(_))
            | Some(FdKind::Socket(_)) => Err(ESPIPE),
            Some(FdKind::Empty) | None => Err(EBADF),
            _ => Err(ESPIPE),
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
        {
            let _guard = MM_LOCK.lock();
            if self.vma_flags_at_locked(va).is_some() {
                self.vma_remove_range_locked(va, va + PAGE_SIZE)
                    .expect("unmap VMA split");
            }
            self.reclaim_empty_tables(va, 1);
        }
        Ok(old)
    }

    /// Create `len` bytes of anonymous user memory in the first VMA gap.
    /// The mapping is zeroed and RW NX, read-only NX, or RX according to
    /// `prot`; W|X is rejected.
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
        let flags = prot_flags_jit(prot)?;
        if len == 0 || len > MAX_MMAP_PAGES * PAGE_SIZE {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;

        // Serialize the VMA table and page-table changes with address-space
        // activation and munmap.
        let _guard = MM_LOCK.lock();
        let start = match self.vma_find_gap_locked(pages) {
            Some(start) => start,
            None => return Err(MmapError::NoSpace),
        };
        let end = start + size;

        if flags.is_none() {
            let region = VmRegion {
                start,
                pages,
                flags,
            };
            return match self.vma_insert_locked(region) {
                Ok(()) => Ok(start),
                Err(error) => Err(error),
            };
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
            let mapped_page = if flags.writable() && flags.executable() {
                pt.map_jit(&mut mem, va, pa, flags)
            } else {
                pt.map(&mut mem, va, pa, flags)
            };
            if mapped_page.is_err() {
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
            return Err(error);
        }

        let region = VmRegion {
            start,
            pages,
            flags,
        };
        if let Err(error) = self.vma_insert_locked(region) {
            drop(_guard);
            self.rollback_mmap(start, pages);
            return Err(error);
        }
        assert!(start + size == end);
        Ok(start)
    }

    /// Map the ramfb physical pages directly into the first free gap.
    pub fn mmap_fb(
        &self,
        len: usize,
        prot: usize,
        offset: usize,
    ) -> Result<usize, MmapError> {
        assert!(crate::cpu::irqs_enabled(), "mmap_fb requires IRQs enabled");
        let _range = self.mmap_lock.lock();
        let flags = prot_flags(prot)?;
        if !crate::ramfb::present()
            || len == 0
            || !offset.is_multiple_of(PAGE_SIZE)
            || offset.checked_add(len).map_or(true, |end| end > crate::ramfb::SIZE)
        {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        if offset.checked_add(size).map_or(true, |end| end > crate::ramfb::SIZE) {
            return Err(MmapError::Invalid);
        }
        let _guard = MM_LOCK.lock();
        let start = match self.vma_find_gap_locked(pages) {
            Some(start) => start,
            None => return Err(MmapError::NoSpace),
        };
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut mapped = 0;
        while mapped < pages {
            let va = start + mapped * PAGE_SIZE;
            let pa = crate::ramfb::phys_base() + offset + mapped * PAGE_SIZE;
            if pt.map(&mut mem, va, pa, flags).is_err() {
                let mut i = 0;
                while i < mapped {
                    let _ = pt.unmap(&mut mem, start + i * PAGE_SIZE);
                    i += 1;
                }
                return Err(MmapError::NoSpace);
            }
            mapped += 1;
        }
        if let Err(error) = self.vma_insert_locked(VmRegion {
            start,
            pages,
            flags,
        }) {
            let mut i = 0;
            while i < pages {
                let _ = pt.unmap(&mut mem, start + i * PAGE_SIZE);
                i += 1;
            }
            return Err(error);
        }
        Ok(start)
    }

    /// Map the stable backing pages of a tmpfs/memfd file directly.
    pub fn mmap_shared(
        &self,
        len: usize,
        prot: usize,
        fd: usize,
        offset: usize,
    ) -> Result<usize, MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "mmap_shared requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
        let flags = prot_flags(prot)?;
        if len == 0 || len > MAX_MMAP_PAGES * PAGE_SIZE || !offset.is_multiple_of(PAGE_SIZE) {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        let (store, index) = self.mem_fd(fd).ok_or(MmapError::Invalid)?;
        let backend = store.store();
        if offset
            .checked_add(size)
            .map_or(true, |end| end > backend.file_cap())
        {
            return Err(MmapError::Invalid);
        }
        let base = backend
            .shared_base(index, offset)
            .map_err(|_| MmapError::Invalid)?;
        let _guard = MM_LOCK.lock();
        let start = match self.vma_find_gap_locked(pages) {
            Some(start) => start,
            None => return Err(MmapError::NoSpace),
        };
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut mapped = 0;
        while mapped < pages {
            let va = start + mapped * PAGE_SIZE;
            let pa = base + mapped * PAGE_SIZE;
            if pt.map(&mut mem, va, pa, flags).is_err() {
                let mut i = 0;
                while i < mapped {
                    let _ = pt.unmap(&mut mem, start + i * PAGE_SIZE);
                    i += 1;
                }
                return Err(MmapError::NoSpace);
            }
            mapped += 1;
        }
        if let Err(error) = self.vma_insert_locked(VmRegion {
            start,
            pages,
            flags,
        }) {
            let mut i = 0;
            while i < pages {
                let _ = pt.unmap(&mut mem, start + i * PAGE_SIZE);
                i += 1;
            }
            return Err(error);
        }
        Ok(start)
    }

    /// Map file-backed pages into the first free gap.
    pub fn mmap_file(
        &self,
        len: usize,
        prot: usize,
        fd: usize,
        offset: usize,
    ) -> Result<usize, MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "mmap_file requires IRQs enabled"
        );
        // A read-only MAP_PRIVATE mapping of a tmpfs/memfd file is
        // observationally equivalent to a read-only shared mapping.  glycin
        // uses this to inspect its sealed shared-memory buffer.
        if prot & 0x2 == 0 && self.mem_fd(fd).is_some() {
            return self.mmap_shared(len, prot, fd, offset);
        }
        let _range = self.mmap_lock.lock();
        let flags = prot_flags(prot)?;
        if len == 0 || len > MAX_MMAP_PAGES * PAGE_SIZE || !offset.is_multiple_of(PAGE_SIZE) {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        let data = self
            .file_bytes(fd, offset, size)
            .map_err(|_| MmapError::Invalid)?;

        let _guard = MM_LOCK.lock();
        let start = match self.vma_find_gap_locked(pages) {
            Some(start) => start,
            None => return Err(MmapError::NoSpace),
        };
        if flags.is_none() {
            return self
                .vma_insert_locked(VmRegion {
                    start,
                    pages,
                    flags,
                })
                .map(|_| start);
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut mapped = 0;
        while mapped < pages {
            let va = start + mapped * PAGE_SIZE;
            let frame = match frames::alloc_frame() {
                Some(frame) => frame,
                None => {
                    drop(_guard);
                    if mapped != 0 {
                        self.rollback_mmap(start, mapped);
                    }
                    return Err(MmapError::NoSpace);
                }
            };
            let pa = frame.address();
            unsafe {
                core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
            }
            let off = mapped * PAGE_SIZE;
            let n = core::cmp::min(PAGE_SIZE, data.len().saturating_sub(off));
            if n != 0 {
                unsafe {
                    core::ptr::copy_nonoverlapping(data.as_ptr().add(off), pa as *mut u8, n);
                }
            }
            if pt.map(&mut mem, va, pa, flags).is_err() {
                let _ = frames::free_frame(frame);
                drop(_guard);
                if mapped != 0 {
                    self.rollback_mmap(start, mapped);
                }
                return Err(MmapError::NoSpace);
            }
            mapped += 1;
        }
        if let Err(error) = self.vma_insert_locked(VmRegion {
            start,
            pages,
            flags,
        }) {
            drop(_guard);
            self.rollback_mmap(start, pages);
            return Err(error);
        }
        Ok(start)
    }

    /// Map a range at a fixed address.  The caller must have removed any
    /// previous mapping; this function refuses to overwrite a live VMA.
    pub fn mmap_at(
        &self,
        addr: usize,
        len: usize,
        prot: usize,
        fd: Option<usize>,
        offset: usize,
    ) -> Result<usize, MmapError> {
        assert!(crate::cpu::irqs_enabled(), "mmap_at requires IRQs enabled");
        let _range = self.mmap_lock.lock();
        let flags = prot_flags(prot)?;
        if len == 0
            || len > MAX_MMAP_PAGES * PAGE_SIZE
            || !addr.is_multiple_of(PAGE_SIZE)
            || !offset.is_multiple_of(PAGE_SIZE)
        {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        let end = addr.checked_add(size).ok_or(MmapError::Invalid)?;
        if addr < USER_BASE || end > USER_LIMIT {
            return Err(MmapError::Invalid);
        }
        let data = if let Some(fd) = fd {
            self.file_bytes(fd, offset, size)
                .map_err(|_| MmapError::Invalid)?
        } else {
            &[]
        };

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut i = 0;
        while i < pages {
            let va = addr + i * PAGE_SIZE;
            let free = {
                let _guard = MM_LOCK.lock();
                self.vma_flags_at_locked(va).is_none() && pt.translate(&mem, va).is_none()
            };
            if !free {
                return Err(MmapError::AddressInUse);
            }
            i += 1;
        }

        if flags.is_none() {
            let _guard = MM_LOCK.lock();
            self.vma_insert_locked(VmRegion {
                start: addr,
                pages,
                flags,
            })?;
            return Ok(addr);
        }

        let mut mapped = 0;
        while mapped < pages {
            let frame = match frames::alloc_frame() {
                Some(frame) => frame,
                None => {
                    self.rollback_lazy(addr, mapped);
                    return Err(MmapError::NoSpace);
                }
            };
            let pa = frame.address();
            unsafe {
                core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
            }
            let off = mapped * PAGE_SIZE;
            let n = core::cmp::min(PAGE_SIZE, data.len().saturating_sub(off));
            if n != 0 {
                unsafe {
                    core::ptr::copy_nonoverlapping(data.as_ptr().add(off), pa as *mut u8, n);
                }
            }
            let result = {
                let _guard = MM_LOCK.lock();
                pt.map(&mut mem, addr + mapped * PAGE_SIZE, pa, flags)
            };
            if result.is_err() {
                let _ = frames::free_frame(frame);
                self.rollback_lazy(addr, mapped);
                return Err(MmapError::NoSpace);
            }
            mapped += 1;
        }
        let _guard = MM_LOCK.lock();
        self.vma_insert_locked(VmRegion {
            start: addr,
            pages,
            flags,
        })?;
        Ok(addr)
    }

    /// Map a PROT_NONE reservation at a fixed address.  This is the subset
    /// of Linux `MAP_FIXED` that musl's mallocng needs for its heap guard
    /// page.  The range must not overlap a tracked VMA; untracked `brk`
    /// pages are unmapped first.
    pub fn mmap_fixed_none(&self, addr: usize, len: usize) -> Result<usize, MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "mmap_fixed_none requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
        if len == 0 || len > MAX_MMAP_PAGES * PAGE_SIZE || !addr.is_multiple_of(PAGE_SIZE) {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        let end = addr.checked_add(size).ok_or(MmapError::Invalid)?;
        if addr < USER_BASE || end > USER_LIMIT {
            return Err(MmapError::Invalid);
        }

        {
            let _guard = MM_LOCK.lock();
            let mut i = 0;
            while i < pages {
                if self
                    .vma_flags_at_locked(addr + i * PAGE_SIZE)
                    .is_some()
                {
                    return Err(MmapError::AddressInUse);
                }
                i += 1;
            }
        }

        // `brk` pages are outside the VMA table; remove any leaf PTEs so the
        // reservation really is inaccessible.
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut i = 0;
        while i < pages {
            let va = addr + i * PAGE_SIZE;
            let old;
            let mask;
            {
                let _guard = MM_LOCK.lock();
                match pt.unmap(&mut mem, va) {
                    Ok(pte) => {
                        old = pte;
                        let me = this_cpu().id as usize;
                        mask = self.active_mask() | (1usize << me);
                    }
                    Err(PagingError::NotMapped) => {
                        i += 1;
                        continue;
                    }
                    Err(_) => return Err(MmapError::Invalid),
                }
            }
            paging::shootdown(va, self.asid, mask);
            let frame = PhysFrame::from_address(pte_pa(old));
            let _ = frames::free_frame(frame);
            i += 1;
        }

        let _guard = MM_LOCK.lock();
        self.vma_insert_locked(VmRegion {
            start: addr,
            pages,
            flags: PteFlags::user_none(),
        })?;
        Ok(addr)
    }

    /// Move the break to `addr`.  Linux returns the old break when the
    /// request cannot be satisfied; this method does the same and never
    /// shrinks the mapping (mallocng only grows it).
    pub fn set_brk(&self, addr: usize) -> usize {
        assert!(crate::cpu::irqs_enabled(), "brk requires IRQs enabled");
        let _range = self.mmap_lock.lock();
        let current = self.brk.get();
        if addr == 0 {
            return current;
        }
        if addr < USER_HEAP_BASE || addr > USER_HEAP_LIMIT {
            return current;
        }
        if addr <= current {
            self.brk.set(addr);
            return addr;
        }

        let start = (current + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let end = match addr.checked_add(PAGE_SIZE - 1) {
            Some(v) => v & !(PAGE_SIZE - 1),
            None => return current,
        };
        if end > USER_HEAP_LIMIT || end < start {
            return current;
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut va = start;
        while va < end {
            let mut done = false;
            {
                let _guard = MM_LOCK.lock();
                if pt.translate(&mem, va).is_some() {
                    done = true;
                }
            }
            if !done {
                let frame = match frames::alloc_frame() {
                    Some(frame) => frame,
                    None => {
                        self.rollback_brk(start, va);
                        return current;
                    }
                };
                let pa = frame.address();
                unsafe {
                    core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
                }
                let _guard = MM_LOCK.lock();
                if let Err(error) = pt.map(&mut mem, va, pa, PteFlags::user_rw()) {
                    let _ = frames::free_frame(frame);
                    drop(_guard);
                    if error != PagingError::AlreadyMapped {
                        self.rollback_brk(start, va);
                        return current;
                    }
                }
            }
            va += PAGE_SIZE;
        }
        self.brk.set(addr);
        addr
    }

    /// Free pages installed by a failed `set_brk`.  The pages were never
    /// exposed to U-mode through a completed brk call.
    fn rollback_brk(&self, start: usize, end: usize) {
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut va = start;
        while va < end {
            let _guard = MM_LOCK.lock();
            if let Ok(old) = pt.unmap(&mut mem, va) {
                let frame = PhysFrame::from_address(pte_pa(old));
                let _ = frames::free_frame(frame);
            }
            va += PAGE_SIZE;
        }
    }

    /// Remove `len` bytes previously returned by `mmap`, free their frames,
    /// and split/coalesce the VMA table.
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
        if len == 0
            || len > USER_MMAP_LIMIT - USER_MMAP_BASE
            || !addr.is_multiple_of(PAGE_SIZE)
        {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let size = pages * PAGE_SIZE;
        let end = addr.checked_add(size).ok_or(MmapError::Invalid)?;
        if addr < USER_MMAP_BASE || end > USER_MMAP_LIMIT {
            return Err(MmapError::Invalid);
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        {
            let _guard = MM_LOCK.lock();
            if !self.vma_contains_range_locked(addr, end) {
                return Err(MmapError::NotMapped);
            }
            let mut i = 0;
            while i < pages {
                let va = addr + i * PAGE_SIZE;
                let vflags = self
                    .vma_flags_at_locked(va)
                    .ok_or(MmapError::NotMapped)?;
                let mapped = pt.translate(&mem, va).is_some();
                if mapped == vflags.is_none() {
                    return Err(MmapError::NotMapped);
                }
                i += 1;
            }
            if self.vma_remove_len_locked(addr, end) > MAX_VMAS {
                return Err(MmapError::NoSpace);
            }
        }

        let mut done = 0;
        while done < pages {
            let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
            let chunk_start = addr + done * PAGE_SIZE;
            let mut old_ptes = [0u64; paging::MAX_SHOOTDOWN_PAGES];
            let mut any = false;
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
                            any = true;
                        }
                        Err(PagingError::NotMapped) => {}
                        Err(_) => break,
                    }
                    i += 1;
                }
            }

            if any {
                paging::shootdown_range(chunk_start, n, self.asid, mask);
            }
            let mut i = 0;
            while i < n {
                if old_ptes[i] != 0 {
                    let frame = PhysFrame::from_address(pte_pa(old_ptes[i]));
                    if !crate::ramfb::is_fb_phys(frame.address()) && !crate::tmpfs::is_phys(frame.address()) {
                        assert!(
                            frames::free_frame(frame).is_ok(),
                            "mmap frame double free: {:#x}",
                            frame.address()
                        );
                    }
                }
                i += 1;
            }
            done += n;
        }

        {
            let _guard = MM_LOCK.lock();
            self.vma_remove_range_locked(addr, end)
                .expect("munmap VMA table changed after precheck");
            self.reclaim_empty_tables(addr, pages);
        }
        Ok(())
    }

    /// Change the protection of `[addr, addr + len)` and shoot down the
    /// changed translations on every active hart.
    ///
    /// The whole range must be covered by one VMA.  A `PROT_NONE` VMA has no
    /// leaf PTEs; changing it to an accessible protection allocates frames,
    /// and changing accessible pages to `PROT_NONE` frees them.  This is the
    /// subset musl's mallocng uses for its guarded meta areas.
    pub fn mprotect(&self, addr: usize, len: usize, prot: usize) -> Result<(), MmapError> {
        assert!(
            crate::cpu::irqs_enabled(),
            "mprotect requires IRQs enabled"
        );
        let _range = self.mmap_lock.lock();
        let flags = prot_flags(prot)?;
        if len == 0
            || len > USER_LIMIT - USER_BASE
            || !addr.is_multiple_of(PAGE_SIZE)
        {
            return Err(MmapError::Invalid);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let end = addr
            .checked_add(pages * PAGE_SIZE)
            .ok_or(MmapError::Invalid)?;
        if addr < USER_BASE || end > USER_LIMIT {
            return Err(MmapError::Invalid);
        }

        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let old_flags;
        let mut any_none = false;
        {
            let _guard = MM_LOCK.lock();
            if !self.vma_contains_range_locked(addr, end) {
                return Err(MmapError::NotMapped);
            }
            let first = self
                .vma_flags_at_locked(addr)
                .ok_or(MmapError::NotMapped)?;
            let mut uniform = true;
            let mut i = 0;
            while i < pages {
                let va = addr + i * PAGE_SIZE;
                let vflags = self
                    .vma_flags_at_locked(va)
                    .ok_or(MmapError::NotMapped)?;
                if vflags != first {
                    uniform = false;
                }
                if vflags.is_none() {
                    any_none = true;
                }
                let mapped = pt.translate(&mem, va).is_some();
                if vflags.is_none() {
                    if mapped {
                        return Err(MmapError::Invalid);
                    }
                } else if !mapped {
                    return Err(MmapError::NotMapped);
                }
                i += 1;
            }
            old_flags = first;
            if (any_none || flags.is_none()) && !uniform {
                return Err(MmapError::Invalid);
            }
            // A successful vma_set_flags_locked removes the covered range and
            // inserts exactly one replacement region, so the post-remove count
            // must leave room for that insert.
            if self.vma_remove_len_locked(addr, end) >= MAX_VMAS {
                return Err(MmapError::NoSpace);
            }
        }

        if any_none || flags.is_none() {
            return self.mprotect_lazy(addr, pages, old_flags, flags, pt, mem);
        }

        let mut done = 0;
        while done < pages {
            let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
            let chunk_start = addr + done * PAGE_SIZE;
            let mask;
            {
                let _guard = MM_LOCK.lock();
                let me = this_cpu().id as usize;
                mask = self.active_mask() | (1usize << me);
                let mut i = 0;
                while i < n {
                    let va = chunk_start + i * PAGE_SIZE;
                    pt.protect(&mut mem, va, flags)
                        .expect("mprotect lost a validated PTE");
                    if flags.writable() {
                        let (pa, _) = pt
                            .translate(&mem, va)
                            .expect("mprotect lost a validated PTE");
                        if !crate::ramfb::is_fb_phys(pa)
                            && !crate::tmpfs::is_phys(pa)
                            && frames::refs(PhysFrame::from_address(pa)) > 1
                        {
                            // The page is still shared with another address
                            // space.  Keep W clear and let the first store
                            // copy it.
                            pt.protect(
                                &mut mem,
                                va,
                                PteFlags::new((flags.bits() & !PTE_W) | PTE_COW),
                            )
                            .expect("mprotect COW write");
                        }
                    }
                    i += 1;
                }
            }
            paging::shootdown_range(chunk_start, n, self.asid, mask);
            done += n;
        }

        {
            let _guard = MM_LOCK.lock();
            self.vma_set_flags_locked(addr, end, flags)
                .expect("mprotect VMA table changed after precheck");
        }
        Ok(())
    }

    fn mprotect_lazy(
        &self,
        addr: usize,
        pages: usize,
        old: PteFlags,
        new: PteFlags,
        pt: PageTable,
        mut mem: KernelMem,
    ) -> Result<(), MmapError> {
        if old == new {
            return Ok(());
        }
        let end = addr + pages * PAGE_SIZE;

        if old.is_none() {
            // PROT_NONE -> accessible: allocate and map every page.
            let mut mapped = 0;
            while mapped < pages {
                let frame = match frames::alloc_frame() {
                    Some(frame) => frame,
                    None => {
                        self.rollback_lazy(addr, mapped);
                        return Err(MmapError::NoSpace);
                    }
                };
                let pa = frame.address();
                unsafe {
                    core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
                }
                let result = {
                    let _guard = MM_LOCK.lock();
                    pt.map(&mut mem, addr + mapped * PAGE_SIZE, pa, new)
                };
                if result.is_err() {
                    let _ = frames::free_frame(frame);
                    self.rollback_lazy(addr, mapped);
                    return Err(MmapError::Invalid);
                }
                mapped += 1;
            }
        } else {
            // accessible -> PROT_NONE: remove the leaf PTEs and free frames.
            let mut done = 0;
            while done < pages {
                let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
                let chunk_start = addr + done * PAGE_SIZE;
                let mut old_ptes = [0u64; paging::MAX_SHOOTDOWN_PAGES];
                let mut any = false;
                let mask;
                {
                    let _guard = MM_LOCK.lock();
                    let me = this_cpu().id as usize;
                    mask = self.active_mask() | (1usize << me);
                    let mut i = 0;
                    while i < n {
                        if let Ok(old) = pt.unmap(&mut mem, chunk_start + i * PAGE_SIZE) {
                            old_ptes[i] = old;
                            any = true;
                        }
                        i += 1;
                    }
                }
                if any {
                    paging::shootdown_range(chunk_start, n, self.asid, mask);
                }
                let mut i = 0;
                while i < n {
                    if old_ptes[i] != 0 {
                        let frame = PhysFrame::from_address(pte_pa(old_ptes[i]));
                        if !crate::ramfb::is_fb_phys(frame.address()) && !crate::tmpfs::is_phys(frame.address()) {
                            let _ = frames::free_frame(frame);
                        }
                    }
                    i += 1;
                }
                done += n;
            }
        }

        let _guard = MM_LOCK.lock();
        self.vma_set_flags_locked(addr, end, new)
            .expect("mprotect VMA table changed after precheck");
        Ok(())
    }

    fn rollback_lazy(&self, start: usize, pages: usize) {
        if pages == 0 {
            return;
        }
        let pt = PageTable::from_root(self.root);
        let mut mem = KernelMem;
        let mut old_ptes = [0u64; paging::MAX_SHOOTDOWN_PAGES];
        let mut done = 0;
        while done < pages {
            let n = core::cmp::min(paging::MAX_SHOOTDOWN_PAGES, pages - done);
            let chunk_start = start + done * PAGE_SIZE;
            let mask;
            {
                let _guard = MM_LOCK.lock();
                let me = this_cpu().id as usize;
                mask = self.active_mask() | (1usize << me);
                let mut i = 0;
                while i < n {
                    if let Ok(old) = pt.unmap(&mut mem, chunk_start + i * PAGE_SIZE) {
                        old_ptes[i] = old;
                    }
                    i += 1;
                }
            }
            paging::shootdown_range(chunk_start, n, self.asid, mask);
            let mut i = 0;
            while i < n {
                if old_ptes[i] != 0 {
                    let frame = PhysFrame::from_address(pte_pa(old_ptes[i]));
                    if !crate::ramfb::is_fb_phys(frame.address()) && !crate::tmpfs::is_phys(frame.address()) {
                        let _ = frames::free_frame(frame);
                    }
                }
                i += 1;
            }
            done += n;
        }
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
            // A remote hart may still be walking the user page table.  Mark
            // it for the last switch-out, which has MM_LOCK and sees an
            // empty active mask.
            self.reclaim_pending.store(true, Ordering::Release);
            return;
        }

        if self.reclaim_pending.swap(false, Ordering::AcqRel) {
            self.reclaim_all_empty_locked();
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

    /// Reclaim every empty user L0/L1 subtree.  Called on the last switch-out
    /// while `MM_LOCK` is held, or by `reclaim_empty_tables` when a pending
    /// range can be handled locally.
    fn reclaim_all_empty_locked(&self) {
        let mut mem = KernelMem;
        let l1 = pte_pa(mem.read_pte(self.root, USER_ROOT_INDEX));
        if l1 == 0 {
            return;
        }

        let mut i = 0;
        while i < 512 {
            let pte = mem.read_pte(l1, i);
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
                    mem.write_pte(l1, i, 0);
                    let table = PhysFrame::from_address(l0);
                    assert!(
                        frames::free_frame(table).is_ok(),
                        "user L0 table double free: {:#x}",
                        table.address()
                    );
                }
            }
            i += 1;
        }

        let mut empty = true;
        let mut i = 0;
        while i < 512 {
            if mem.read_pte(l1, i) & PTE_V != 0 {
                empty = false;
                break;
            }
            i += 1;
        }
        if empty {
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

/// Physical page and offset backing `va` in `mm`.  Shared futex keys use
/// this identity, so two address spaces mapping the same frame agree even
/// when the virtual addresses differ.
pub fn user_page_identity(mm: *mut AddressSpace, va: usize) -> Option<(u64, u64)> {
    if mm.is_null() {
        return None;
    }
    let (pa, _) = unsafe { (*mm).translate(va)? };
    Some(((pa & !(PAGE_SIZE - 1)) as u64, (va & (PAGE_SIZE - 1)) as u64))
}

    /// Free every user leaf page and page-table frame, then the root.  The
    /// address space must be inactive and its struct is left zeroed.
    pub unsafe fn destroy(as_: *mut AddressSpace) {
        assert!(!as_.is_null());
        let as_ = &mut *as_;
        assert_eq!(as_.active.load(Ordering::Acquire), 0, "destroy active mm");
        as_.release_fds();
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
                    if !crate::ramfb::is_fb_phys(frame.address()) && !crate::tmpfs::is_phys(frame.address()) {
                        assert!(
                            frames::free_frame(frame).is_ok(),
                            "user page double free: {:#x}",
                            frame.address()
                        );
                    }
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
        slab_kernel::free(
            as_ as *mut AddressSpace as *mut u8,
            core::mem::size_of::<AddressSpace>(),
            core::mem::align_of::<AddressSpace>(),
        );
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
    let mut reclaim_prev = false;

    if !prev.is_null() {
        let old = unsafe { &*prev };
        // Flush only this process's ASID; the shared kernel mappings are
        // global and must stay cached.
        paging::flush_asid(old.asid);
        old.active.fetch_and(!bit, Ordering::Release);
        // The last hart leaving this mm can now free empty subtrees that
        // could not be reclaimed while a remote page walk was possible.
        reclaim_prev = old.active.load(Ordering::Acquire) == 0
            && old.reclaim_pending.swap(false, Ordering::AcqRel);
    }

    if next.is_null() {
        paging::load_as(paging::kernel_root(), 0);
    } else {
        let new = unsafe { &*next };
        assert!(
            new.root != 0 && new.root & (PAGE_SIZE - 1) == 0,
            "invalid address-space root: mm={:#x} root={:#x}", next as usize,
            new.root
        );
        paging::load_as(new.root, new.asid);
        new.active.fetch_or(bit, Ordering::Release);
    }

    // The old page tables are no longer installed on this hart.  Freeing
    // them after the satp switch keeps the freeing path off the old tree.
    if reclaim_prev {
        unsafe { (*prev).reclaim_all_empty_locked() };
    }
}
