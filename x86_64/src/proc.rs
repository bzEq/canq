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
pub const KERNEL_PID: u64 = 0;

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
    };
    Some(pid)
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
        let p = &mut *procs().add(slot);
        assert_eq!(p.pid, pid, "process slot changed during fork");
        p.root = (*child).root;
        p.aspace = child;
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
