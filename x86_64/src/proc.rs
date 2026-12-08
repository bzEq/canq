//! Fixed-size process table: fork, exec, wait and exit bookkeeping.
//!
//! A process owns its user address space and the number of tasks attached to
//! it.  A process task that exits becomes a zombie until its parent reaps it;
//! orphaned processes are reaped when their last task is switched away.  The
//! table deliberately uses static storage so process creation never depends on
//! the kernel heap.

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::mm::AddressSpace;
use crate::page_table::FrameSource;
use crate::sync::{IrqSpinLock, SyncUnsafeCell};

pub const MAX_PROCS: usize = 16;
pub const MAX_FDS: usize = 32;
pub const KERNEL_PID: u64 = 0;

/// One entry of a process descriptor table.  Descriptors 0..2 start as the
/// console; file descriptors point at read-only VFS nodes.
/// Kernel copy of `struct sigaction` for x86_64 Linux.
#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAction {
    pub const DEFAULT: Self = Self {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
}

pub const KIND_VFS: u8 = 0;
pub const KIND_SOCKET: u8 = 1;
pub const KIND_EPOLL: u8 = 2;

#[derive(Clone, Copy)]
pub struct FileDesc {
    pub used: bool,
    pub console: bool,
    pub kind: u8,
    /// VFS node, socket id or epoll id depending on `kind`.
    pub index: u16,
    pub offset: u64,
    pub flags: u64,
}

impl FileDesc {
    pub const EMPTY: Self = Self {
        used: false,
        console: false,
        kind: KIND_VFS,
        index: 0,
        offset: 0,
        flags: 0,
    };
    pub const CONSOLE: Self = Self {
        used: true,
        console: true,
        kind: KIND_VFS,
        index: 0,
        offset: 0,
        flags: 0,
    };
}

fn console_fds() -> [FileDesc; MAX_FDS] {
    let mut fds = [FileDesc::EMPTY; MAX_FDS];
    fds[0] = FileDesc::CONSOLE;
    fds[1] = FileDesc::CONSOLE;
    fds[2] = FileDesc::CONSOLE;
    fds
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Live,
    Zombie,
}

#[derive(Clone, Copy)]
struct Process {
    pid: u64,
    parent: u64,
    state: State,
    tasks: u32,
    status: i64,
    root: u64,
    aspace: *mut AddressSpace,
    fds: [FileDesc; MAX_FDS],
    cwd: [u8; 128],
    cwd_len: u8,
    sigactions: [SigAction; 65],
    pending: u64,
}

impl Process {
    const EMPTY: Self = Self {
        pid: 0,
        parent: 0,
        state: State::Free,
        tasks: 0,
        status: 0,
        root: 0,
        aspace: ptr::null_mut(),
        fds: [FileDesc::EMPTY; MAX_FDS],
        cwd: [b'/'; 128],
        cwd_len: 1,
        sigactions: [SigAction::DEFAULT; 65],
        pending: 0,
    };
}

static PROCS: SyncUnsafeCell<[Process; MAX_PROCS]> =
    SyncUnsafeCell::new([Process::EMPTY; MAX_PROCS]);

/// Stable storage for address spaces owned by processes.
static ADDRESS_SPACES: SyncUnsafeCell<[AddressSpace; MAX_PROCS]> =
    SyncUnsafeCell::new([const { AddressSpace::EMPTY }; MAX_PROCS]);

static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static NEXT_PID: AtomicU64 = AtomicU64::new(1);

static FORKS: AtomicU64 = AtomicU64::new(0);
static EXECS: AtomicU64 = AtomicU64::new(0);
static WAITS: AtomicU64 = AtomicU64::new(0);
static REAPED: AtomicU64 = AtomicU64::new(0);
static LAST_EXIT: AtomicU64 = AtomicU64::new(0);

fn procs() -> *mut Process {
    PROCS.get().cast::<Process>()
}

fn aspace_slot(slot: usize) -> *mut AddressSpace {
    assert!(slot < MAX_PROCS, "address-space slot out of range");
    unsafe { ADDRESS_SPACES.get().cast::<AddressSpace>().add(slot) }
}

fn find_free_locked() -> Option<usize> {
    let table = procs();
    for slot in 0..MAX_PROCS {
        if unsafe { (*table.add(slot)).state } == State::Free {
            return Some(slot);
        }
    }
    None
}

/// Create a process around an address space the caller has already built.
///
/// The process starts with one expected task; the caller must spawn it with
/// [`crate::task::spawn_user_process_on`].  Returns `None` when the table is
/// full.
///
/// # Safety
/// `root` must be a live user page table and `aspace` must remain valid until
/// the process is reaped.
pub unsafe fn create(parent: u64, root: u64, aspace: *mut AddressSpace) -> Option<u64> {
    assert!(root != 0, "process without a page-table root");
    assert!(!aspace.is_null(), "process without an address space");
    let _guard = LOCK.lock();
    let slot = find_free_locked()?;
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    *procs().add(slot) = Process {
        pid,
        parent,
        state: State::Live,
        tasks: 1,
        status: 0,
        root,
        aspace,
        fds: console_fds(),
        cwd: [b'/'; 128],
        cwd_len: 1,
        sigactions: [SigAction::DEFAULT; 65],
        pending: 0,
    };
    Some(pid)
}

/// Account for a new thread in `pid`.  Returns false when the process is
/// not live.
pub fn thread_create(pid: u64) -> bool {
    if pid == KERNEL_PID {
        return false;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.tasks = p.tasks.saturating_add(1);
            return true;
        }
    }
    false
}

/// Fork `parent_as` into a new process owned by `parent`.
///
/// Returns the new pid and its address space, or `None` when the process
/// table is full or the copy fails.
///
/// # Safety
/// The parent address space must not be active on another CPU.  The caller
/// must spawn exactly one task for the child (or call [`abort`]).
pub unsafe fn fork_child(
    parent: u64,
    parent_as: *mut AddressSpace,
    source: &mut dyn FrameSource,
) -> Option<(u64, *mut AddressSpace)> {
    assert!(parent != 0, "fork from the kernel process");
    assert!(!parent_as.is_null(), "fork without an address space");

    let (slot, pid) = {
        let _guard = LOCK.lock();
        let slot = find_free_locked()?;
        let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        *procs().add(slot) = Process {
            pid,
            parent,
            state: State::Live,
            tasks: 1,
            status: 0,
            root: 0,
            aspace: ptr::null_mut(),
            fds: console_fds(),
            cwd: [b'/'; 128],
            cwd_len: 1,
            sigactions: [SigAction::DEFAULT; 65],
            pending: 0,
        };
        (slot, pid)
    };

    let child = aspace_slot(slot);
    *child = AddressSpace::EMPTY;
    if !(*parent_as).fork_copy(source, &mut *child) {
        (*child).destroy();
        let _guard = LOCK.lock();
        *procs().add(slot) = Process::EMPTY;
        return None;
    }

    {
        let _guard = LOCK.lock();
        let table = procs();
        let mut parent_fds = console_fds();
        let mut parent_actions = [SigAction::DEFAULT; 65];
        let mut parent_cwd = [b'/'; 128];
        let mut parent_cwd_len = 1u8;
        for parent_slot in 0..MAX_PROCS {
            let p = &*table.add(parent_slot);
            if p.state == State::Live && p.pid == parent {
                parent_fds = p.fds;
                parent_actions = p.sigactions;
                parent_cwd = p.cwd;
                parent_cwd_len = p.cwd_len;
                break;
            }
        }
        let p = &mut *table.add(slot);
        assert_eq!(p.pid, pid, "process slot changed during fork");
        p.root = (*child).root;
        p.aspace = child;
        p.fds = parent_fds;
        p.cwd = parent_cwd;
        p.cwd_len = parent_cwd_len;
        p.sigactions = parent_actions;
    }

    FORKS.fetch_add(1, Ordering::Relaxed);
    Some((pid, child))
}

/// Record that one task of `pid` has been switched away with `status`.
/// Returns an address space the caller must destroy when the process was
/// orphaned and its last task is gone.
///
/// # Safety
/// Must be called after the exiting task has switched off its address space.
pub unsafe fn task_reaped(pid: u64, status: i64) -> Option<*mut AddressSpace> {
    if pid == KERNEL_PID {
        return None;
    }

    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = &mut *table.add(slot);
        if p.state != State::Live || p.pid != pid {
            continue;
        }
        p.tasks = p.tasks.saturating_sub(1);
        if p.tasks != 0 {
            return None;
        }
        p.status = status;
        p.state = State::Zombie;
        LAST_EXIT.store(status as u64, Ordering::Release);
        REAPED.fetch_add(1, Ordering::Relaxed);
        if p.parent == 0 {
            return take_locked(slot);
        }
        return None;
    }
    None
}

/// Remove a process entry and return the address space it owned.
unsafe fn take_locked(slot: usize) -> Option<*mut AddressSpace> {
    let table = procs();
    let p = &mut *table.add(slot);
    let aspace = if p.aspace.is_null() {
        None
    } else {
        Some(p.aspace)
    };
    let pid = p.pid;
    *p = Process::EMPTY;

    // Orphan the children; a zombie child has no parent left to wait for it.
    for child_slot in 0..MAX_PROCS {
        let child = &mut *table.add(child_slot);
        if child.state == State::Free || child.parent != pid {
            continue;
        }
        if child.state == State::Zombie {
            if !child.aspace.is_null() {
                (*child.aspace).destroy();
            }
            *child = Process::EMPTY;
        } else {
            child.parent = 0;
        }
    }

    aspace
}

#[derive(Clone, Copy)]
pub enum WaitOutcome {
    Reaped {
        pid: u64,
        status: i64,
        aspace: *mut AddressSpace,
    },
    Running,
    NoChild,
}

/// Try to reap a zombie child of `parent`.  `want` values `<= 0` match any
/// child; a positive value matches one pid.
pub unsafe fn try_wait(parent: u64, want: i64) -> WaitOutcome {
    let _guard = LOCK.lock();
    let table = procs();
    let mut running = false;

    for slot in 0..MAX_PROCS {
        let p = &*table.add(slot);
        if p.state == State::Free || p.parent != parent {
            continue;
        }
        if want > 0 && p.pid != want as u64 {
            continue;
        }
        if p.state == State::Zombie {
            let pid = p.pid;
            let status = p.status;
            let aspace = p.aspace;
            *table.add(slot) = Process::EMPTY;
            WAITS.fetch_add(1, Ordering::Relaxed);
            return WaitOutcome::Reaped {
                pid,
                status,
                aspace,
            };
        }
        running = true;
    }

    if running {
        WaitOutcome::Running
    } else {
        WaitOutcome::NoChild
    }
}

/// Prepare for an exec: the process must be live with exactly one task.
pub fn can_exec(pid: u64) -> bool {
    if pid == KERNEL_PID {
        return false;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.tasks == 1;
        }
    }
    false
}

/// Update the recorded root after an exec replaced the page tables.
pub fn note_exec(pid: u64, root: u64) {
    if pid == KERNEL_PID {
        return;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.root = root;
            EXECS.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

/// Number of tasks currently attached to `pid`.
pub fn task_count(pid: u64) -> u32 {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.tasks;
        }
    }
    0
}

pub fn reset_stats() {
    FORKS.store(0, Ordering::Relaxed);
    EXECS.store(0, Ordering::Relaxed);
    WAITS.store(0, Ordering::Relaxed);
    REAPED.store(0, Ordering::Relaxed);
    LAST_EXIT.store(0, Ordering::Relaxed);
}

pub fn forks() -> u64 {
    FORKS.load(Ordering::Relaxed)
}

pub fn execs() -> u64 {
    EXECS.load(Ordering::Relaxed)
}

pub fn waits() -> u64 {
    WAITS.load(Ordering::Relaxed)
}

pub fn reaped() -> u64 {
    REAPED.load(Ordering::Relaxed)
}

pub fn last_exit() -> i64 {
    LAST_EXIT.load(Ordering::Relaxed) as i64
}

/// Whether `pid` names a live process.
pub fn exists(pid: u64) -> bool {
    if pid == KERNEL_PID {
        return true;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return true;
        }
    }
    false
}

/// Read a process's signal disposition.
pub fn sigaction(pid: u64, sig: u64) -> SigAction {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            if sig >= 1 && sig <= 64 {
                return p.sigactions[sig as usize];
            }
            break;
        }
    }
    SigAction::DEFAULT
}

/// Install a signal disposition and return the previous one.
pub fn set_sigaction(pid: u64, sig: u64, action: SigAction) -> Option<SigAction> {
    if sig < 1 || sig > 64 || sig == 9 || sig == 19 {
        return None;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            let old = p.sigactions[sig as usize];
            p.sigactions[sig as usize] = action;
            return Some(old);
        }
    }
    None
}

/// Queue `sig` for `pid`.
pub fn signal(pid: u64, sig: u64) -> bool {
    if sig < 1 || sig > 64 {
        return false;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.pending |= 1u64 << (sig - 1);
            return true;
        }
    }
    false
}

/// Take the lowest pending, unblocked signal for `pid`.
pub fn take_pending(pid: u64, blocked: u64) -> Option<u64> {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            let ready = p.pending & !blocked;
            if ready == 0 {
                return None;
            }
            let sig = ready.trailing_zeros() as u64 + 1;
            p.pending &= !(1u64 << (sig - 1));
            return Some(sig);
        }
    }
    None
}

/// Copy the current working directory of `pid` into `out`.
pub fn getcwd(pid: u64, out: &mut [u8]) -> usize {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            let len = core::cmp::min(p.cwd_len as usize, out.len());
            out[..len].copy_from_slice(&p.cwd[..len]);
            return len;
        }
    }
    out[0] = b'/';
    1
}

/// Set the current working directory of `pid`.
pub fn setcwd(pid: u64, path: &[u8]) -> bool {
    if path.is_empty() || path.len() >= 128 {
        return false;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.cwd[..path.len()].copy_from_slice(path);
            p.cwd_len = path.len() as u8;
            return true;
        }
    }
    false
}

/// Parent pid of `pid`, or 0.
pub fn parent_of(pid: u64) -> u64 {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state != State::Free && p.pid == pid {
            return p.parent;
        }
    }
    0
}

/// Number of live or zombie process entries (test helper).
pub fn live_count() -> usize {
    let _guard = LOCK.lock();
    let table = procs();
    let mut count = 0;
    for slot in 0..MAX_PROCS {
        if unsafe { (*table.add(slot)).state } != State::Free {
            count += 1;
        }
    }
    count
}

fn find_pid_locked(pid: u64) -> Option<usize> {
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state != State::Free && p.pid == pid {
            return Some(slot);
        }
    }
    None
}

/// Look up a descriptor in `pid`'s table.
pub fn fd_get(pid: u64, fd: u64) -> Option<FileDesc> {
    let _guard = LOCK.lock();
    let slot = find_pid_locked(pid)?;
    let p = unsafe { &*procs().add(slot) };
    if fd as usize >= MAX_FDS || !p.fds[fd as usize].used {
        return None;
    }
    Some(p.fds[fd as usize])
}

/// Allocate a descriptor for VFS node `index`.  Returns the new fd number.
pub fn fd_alloc(pid: u64, index: u16) -> Option<u64> {
    let _guard = LOCK.lock();
    let slot = find_pid_locked(pid)?;
    let p = unsafe { &mut *procs().add(slot) };
    for fd in 3..MAX_FDS {
        if !p.fds[fd].used {
            p.fds[fd] = FileDesc {
                used: true,
                console: false,
                kind: KIND_VFS,
                index,
                offset: 0,
                flags: 0,
            };
            return Some(fd as u64);
        }
    }
    None
}

/// Allocate a descriptor for a socket or epoll id.
pub fn fd_alloc_kind(pid: u64, index: u16, kind: u8) -> Option<u64> {
    let _guard = LOCK.lock();
    let slot = find_pid_locked(pid)?;
    let p = unsafe { &mut *procs().add(slot) };
    for fd in 3..MAX_FDS {
        if !p.fds[fd].used {
            p.fds[fd] = FileDesc {
                used: true,
                console: false,
                kind,
                index,
                offset: 0,
                flags: 0,
            };
            return Some(fd as u64);
        }
    }
    None
}

/// Count open descriptors referring to `index` of `kind` in live processes.
pub fn fd_refs(kind: u8, index: u16) -> usize {
    let _guard = LOCK.lock();
    let table = procs();
    let mut count = 0;
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Free {
            continue;
        }
        for desc in &p.fds {
            if desc.used && desc.kind == kind && desc.index == index && !desc.console {
                count += 1;
            }
        }
    }
    count
}

/// Replace the flags of an open descriptor.
pub fn fd_set_flags(pid: u64, fd: u64, flags: u64) -> bool {
    let _guard = LOCK.lock();
    let Some(slot) = find_pid_locked(pid) else {
        return false;
    };
    let p = unsafe { &mut *procs().add(slot) };
    if fd as usize >= MAX_FDS || !p.fds[fd as usize].used {
        return false;
    }
    p.fds[fd as usize].flags = flags;
    true
}

/// Close a descriptor.  Returns false when it was not open.
pub fn fd_close(pid: u64, fd: u64) -> bool {
    let _guard = LOCK.lock();
    let Some(slot) = find_pid_locked(pid) else {
        return false;
    };
    let p = unsafe { &mut *procs().add(slot) };
    if fd as usize >= MAX_FDS || !p.fds[fd as usize].used {
        return false;
    }
    p.fds[fd as usize] = FileDesc::EMPTY;
    true
}

/// Duplicate `oldfd` into the lowest free descriptor.
pub fn fd_dup(pid: u64, oldfd: u64) -> Option<u64> {
    let _guard = LOCK.lock();
    let slot = find_pid_locked(pid)?;
    let p = unsafe { &mut *procs().add(slot) };
    if oldfd as usize >= MAX_FDS || !p.fds[oldfd as usize].used {
        return None;
    }
    let desc = p.fds[oldfd as usize];
    for fd in 0..MAX_FDS {
        if !p.fds[fd].used {
            p.fds[fd] = desc;
            return Some(fd as u64);
        }
    }
    None
}

/// Duplicate `oldfd` onto `newfd`, closing it first when necessary.
pub fn fd_dup2(pid: u64, oldfd: u64, newfd: u64) -> bool {
    if oldfd == newfd {
        return fd_get(pid, oldfd).is_some();
    }
    if newfd as usize >= MAX_FDS {
        return false;
    }
    let _guard = LOCK.lock();
    let Some(slot) = find_pid_locked(pid) else {
        return false;
    };
    let p = unsafe { &mut *procs().add(slot) };
    if oldfd as usize >= MAX_FDS || !p.fds[oldfd as usize].used {
        return false;
    }
    p.fds[newfd as usize] = p.fds[oldfd as usize];
    true
}

/// Store a new file offset after a read, write or seek.
pub fn fd_set_offset(pid: u64, fd: u64, offset: u64) -> bool {
    let _guard = LOCK.lock();
    let Some(slot) = find_pid_locked(pid) else {
        return false;
    };
    let p = unsafe { &mut *procs().add(slot) };
    if fd as usize >= MAX_FDS || !p.fds[fd as usize].used {
        return false;
    }
    p.fds[fd as usize].offset = offset;
    true
}
