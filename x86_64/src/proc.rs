//! Fixed-size process table: fork, exec, wait and exit bookkeeping.
//!
//! A process owns its user address space and the number of tasks attached to
//! it.  A process task that exits becomes a zombie until its parent reaps it;
//! orphaned processes are reaped when their last task is switched away.  The
//! table deliberately uses static storage so process creation never depends on
//! the kernel heap.

use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use canq_common::signal::{bit, is_stop_signal, stop_mask, SIGCHLD, SIGCONT, SIGKILL};

use crate::mm::AddressSpace;
use crate::page_table::FrameSource;
use crate::sync::{IrqSpinLock, SyncUnsafeCell};

pub const MAX_PROCS: usize = 256;
pub const MAX_FDS: usize = 512;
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
pub const KIND_EVENTFD: u8 = 3;
pub const KIND_TIMERFD: u8 = 4;
pub const KIND_INOTIFY: u8 = 5;
pub const KIND_SIGNALFD: u8 = 6;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Free,
    Live,
    Zombie,
}

#[derive(Clone, Copy)]
struct Process {
    pid: u64,
    parent: u64,
    /// Process group and session; both equal `pid` for a new leader.
    pgid: u64,
    sid: u64,
    state: State,
    tasks: u32,
    status: i64,
    /// Raw terminating signal for wait4, or 0 for a normal exit.
    term_signal: u64,
    root: u64,
    aspace: *mut AddressSpace,
    fds: [FileDesc; MAX_FDS],
    cwd: [u8; 256],
    cwd_len: u8,
    sigactions: [SigAction; 65],
    pending: u64,
    /// SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU parked the process.
    stopped: bool,
    stop_signal: u64,
    /// Unconsumed wait4(WUNTRACED) and wait4(WCONTINUED) events.
    stop_pending: bool,
    continued_pending: bool,
    comm: [u8; 16],
    ctty: i16,
}

impl Process {
    const EMPTY: Self = Self {
        pid: 0,
        parent: 0,
        pgid: 0,
        sid: 0,
        state: State::Free,
        tasks: 0,
        status: 0,
        term_signal: 0,
        root: 0,
        aspace: ptr::null_mut(),
        fds: [FileDesc::EMPTY; MAX_FDS],
        cwd: [b'/'; 256],
        cwd_len: 1,
        sigactions: [SigAction::DEFAULT; 65],
        pending: 0,
        stopped: false,
        stop_signal: 0,
        stop_pending: false,
        continued_pending: false,
        comm: [0; 16],
        ctty: -1,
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
        pgid: pid,
        sid: pid,
        state: State::Live,
        tasks: 1,
        status: 0,
        term_signal: 0,
        root,
        aspace,
        fds: console_fds(),
        cwd: [b'/'; 256],
        cwd_len: 1,
        sigactions: [SigAction::DEFAULT; 65],
        pending: 0,
        stopped: false,
        stop_signal: 0,
        stop_pending: false,
        continued_pending: false,
        comm: [0; 16],
        ctty: -1,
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
            pgid: pid,
            sid: pid,
            state: State::Live,
            tasks: 1,
            status: 0,
            term_signal: 0,
            root: 0,
            aspace: ptr::null_mut(),
            fds: console_fds(),
            cwd: [b'/'; 256],
            cwd_len: 1,
            sigactions: [SigAction::DEFAULT; 65],
            pending: 0,
            stopped: false,
            stop_signal: 0,
            stop_pending: false,
            continued_pending: false,
            comm: [0; 16],
            ctty: -1,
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
        let mut parent_cwd = [b'/'; 256];
        let mut parent_cwd_len = 1u8;
        let mut parent_comm = [0u8; 16];
        let mut parent_ctty = -1i16;
        let mut parent_pgid = pid;
        let mut parent_sid = pid;
        for parent_slot in 0..MAX_PROCS {
            let p = &*table.add(parent_slot);
            if p.state == State::Live && p.pid == parent {
                parent_fds = p.fds;
                parent_actions = p.sigactions;
                parent_cwd = p.cwd;
                parent_cwd_len = p.cwd_len;
                parent_comm = p.comm;
                parent_ctty = p.ctty;
                parent_pgid = p.pgid;
                parent_sid = p.sid;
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
        let _ = parent_comm;
        p.sigactions = parent_actions;
        p.ctty = parent_ctty;
        p.pgid = parent_pgid;
        p.sid = parent_sid;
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
pub unsafe fn task_reaped(
    pid: u64,
    status: i64,
    term_signal: u64,
) -> Option<*mut AddressSpace> {
    if pid == KERNEL_PID {
        return None;
    }

    let mut released = false;
    let mut aspace = None;
    let mut parent = 0;
    {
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
            if term_signal != 0 {
                p.term_signal = term_signal;
            }
            p.state = State::Zombie;
            LAST_EXIT.store(status as u64, Ordering::Release);
            REAPED.fetch_add(1, Ordering::Relaxed);
            released = true;
            parent = p.parent;
            if p.parent == 0 {
                aspace = take_locked(slot);
            }
            break;
        }
    }
    if released {
        release_all_fds(pid);
        if parent != 0 {
            // The parent only discovers the new zombie through wait4; wake
            // its poll loop so SIGCHLD handlers and D-Bus babysitters run.
            signal(parent, 17);
        }
    }
    aspace
}

/// Set the controlling terminal (pty slave number, or -1 for none).
pub fn set_ctty(pid: u64, ctty: i16) {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.ctty = ctty;
            return;
        }
    }
}

/// Controlling terminal of `pid`, or -1 when none is set.
pub fn ctty(pid: u64) -> i16 {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.ctty;
        }
    }
    -1
}

/// Print the process table with open descriptor counts.
pub fn dump() {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Free {
            continue;
        }
        let mut open = 0;
        let mut kinds = 0u32;
        for desc in &p.fds {
            if desc.used {
                open += 1;
                kinds |= 1 << (desc.kind as u32);
            }
        }
        let vmas = if p.aspace.is_null() {
            0
        } else {
            unsafe { (*p.aspace).vma_count() }
        };
        crate::println!(
            "canq-ps: proc pid={} comm={:?} parent={} state={:?} tasks={} fds={} kinds={:#x} vmas={} pending={:#x}",
            p.pid,
            core::str::from_utf8(&p.comm).unwrap_or("?").trim_end_matches('\0'),
            p.parent,
            p.state,
            p.tasks,
            open,
            kinds,
            vmas,
            p.pending
        );
    }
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
                crate::mm::defer_destroy(child.aspace);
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
        term_signal: u64,
        aspace: *mut AddressSpace,
    },
    Stopped {
        pid: u64,
        signal: u64,
    },
    Continued {
        pid: u64,
    },
    Running,
    NoChild,
}

/// Try to reap a zombie child of `parent` or report a stop/continue event.
/// `want` values `<= 0` match any child; a positive value matches one pid.
pub unsafe fn try_wait(parent: u64, want: i64, options: u64) -> WaitOutcome {
    const WUNTRACED: u64 = 2;
    const WCONTINUED: u64 = 8;
    let _guard = LOCK.lock();
    let table = procs();
    let mut running = false;

    for slot in 0..MAX_PROCS {
        let p = &mut *table.add(slot);
        if p.state == State::Free || p.parent != parent {
            continue;
        }
        if want > 0 && p.pid != want as u64 {
            continue;
        }
        if p.state == State::Zombie {
            let pid = p.pid;
            let status = p.status;
            let term_signal = p.term_signal;
            let aspace = p.aspace;
            *table.add(slot) = Process::EMPTY;
            WAITS.fetch_add(1, Ordering::Relaxed);
            return WaitOutcome::Reaped {
                pid,
                status,
                term_signal,
                aspace,
            };
        }
        if options & WUNTRACED != 0 && p.stop_pending {
            p.stop_pending = false;
            return WaitOutcome::Stopped {
                pid: p.pid,
                signal: p.stop_signal,
            };
        }
        if options & WCONTINUED != 0 && p.continued_pending {
            p.continued_pending = false;
            return WaitOutcome::Continued { pid: p.pid };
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
/// Record the executable basename shown by diagnostics.
pub fn note_comm(pid: u64, path: &[u8]) {
    if pid == KERNEL_PID {
        return;
    }
    let name = path
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(path, |slash| &path[slash + 1..]);
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.comm = [0; 16];
            let n = core::cmp::min(name.len(), 15);
            p.comm[..n].copy_from_slice(&name[..n]);
            return;
        }
    }
}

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

/// Collect live user processes for the OOM policy.  PID 1 is protected.
pub fn oom_candidates(out: &mut [canq_common::oom::Candidate]) -> usize {
    let _guard = LOCK.lock();
    let table = procs();
    let mut n = 0;
    let mut slot = 0;
    while slot < MAX_PROCS && n < out.len() {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live
            && p.aspace != core::ptr::null_mut()
            && p.pid != KERNEL_PID
        {
            let rss = unsafe { (*p.aspace).memory_stats().rss_bytes };
            out[n] = canq_common::oom::Candidate {
                pid: p.pid as u32,
                rss_bytes: rss,
                protected: p.pid == 1,
            };
            n += 1;
        }
        slot += 1;
    }
    n
}

/// Ask the process table to terminate an OOM victim.
pub fn oom_kill(pid: u32) -> bool {
    signal(pid as u64, SIGKILL as u64)
}

/// Queue `sig` for `pid`.
///
/// SIGCONT resumes a stopped process even when its disposition is SIG_IGN,
/// clears pending stop signals and generates a wait4(WCONTINUED) event.
/// SIGKILL wakes a stopped process so its park loop can terminate it.
pub fn signal(pid: u64, sig: u64) -> bool {
    if sig < 1 || sig > 64 {
        return false;
    }
    let mut found = false;
    let mut resumed = false;
    let mut kill_wake = false;
    let mut parent = 0;
    {
        let _guard = LOCK.lock();
        let table = procs();
        for slot in 0..MAX_PROCS {
            let p = unsafe { &mut *table.add(slot) };
            if p.state != State::Live || p.pid != pid {
                continue;
            }
            found = true;
            if is_stop_signal(sig as u32) && p.stopped {
                // Linux discards stop signals sent to a stopped process;
                // keeping the bit would re-stop it after SIGCONT.
                break;
            }
            p.pending |= bit(sig as u32);
            if sig as u32 == SIGCONT {
                p.pending &= !stop_mask();
                if p.stopped {
                    p.stopped = false;
                    p.stop_pending = false;
                    p.continued_pending = true;
                    resumed = true;
                    parent = p.parent;
                }
            } else if sig as u32 == SIGKILL && p.stopped {
                kill_wake = true;
            }
            break;
        }
    }
    if found {
        crate::task::notify();
        if resumed {
            if parent != 0 {
                signal(parent, SIGCHLD as u64);
            }
            crate::task::wake_pid(pid);
        } else if kill_wake {
            crate::task::wake_pid(pid);
        }
    }
    found
}

/// Park `pid` on a stopped-signal event.  Returns false when the process is
/// gone.  The caller blocks its own task until SIGCONT or SIGKILL.
pub fn stop_process(pid: u64, sig: u64) -> bool {
    let mut parent = 0;
    let mut found = false;
    {
        let _guard = LOCK.lock();
        let table = procs();
        for slot in 0..MAX_PROCS {
            let p = unsafe { &mut *table.add(slot) };
            if p.state != State::Live || p.pid != pid {
                continue;
            }
            found = true;
            if !p.stopped {
                p.stopped = true;
                p.stop_signal = sig;
                p.stop_pending = true;
                p.continued_pending = false;
                parent = p.parent;
            }
            break;
        }
    }
    if found {
        if parent != 0 {
            signal(parent, SIGCHLD as u64);
        }
        crate::task::notify();
    }
    found
}

/// Whether `pid` is parked on a stop signal.
pub fn is_stopped(pid: u64) -> bool {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.stopped;
        }
    }
    false
}

/// Whether `sig` is pending for `pid` without consuming it.
pub fn pending_contains(pid: u64, sig: u64) -> bool {
    if sig < 1 || sig > 64 {
        return false;
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.pending & bit(sig as u32) != 0;
        }
    }
    false
}

/// Reset caught signal dispositions for an exec.  Linux preserves ignored
/// signals and the signal mask, but every handled signal returns to SIG_DFL
/// so a new image cannot jump into a handler inherited from its parent.
pub fn reset_sigactions(pid: u64) {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            for action in p.sigactions.iter_mut() {
                if action.handler != 1 {
                    *action = SigAction::DEFAULT;
                }
            }
            return;
        }
    }
}

/// Take the lowest pending, unblocked signal for `tid`, preferring signals
/// directed at that thread over process-directed ones.
pub fn take_pending(pid: u64, tid: u64, blocked: u64) -> Option<u64> {
    if let Some(sig) = crate::task::take_thread_pending(tid, blocked) {
        return Some(sig);
    }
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

/// Whether `pid` has an unblocked signal that should interrupt a blocking
/// syscall.  Ignored/default-ignored signals are discarded at syscall exit
/// and must not turn a read or poll into `EINTR`; SIGCONT only resumes a
/// stopped process and is likewise not an interrupt.
pub fn has_interrupt(pid: u64, tid: u64, blocked: u64) -> bool {
    use canq_common::signal::{default_action, DefaultAction};
    let thread_pending = crate::task::thread_pending(tid);
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state != State::Live || p.pid != pid {
            continue;
        }
        let pending = (p.pending | thread_pending) & !blocked & !bit(SIGCONT);
        let mut sig = 1;
        while sig <= 64 {
            if pending & bit(sig) == 0 {
                sig += 1;
                continue;
            }
            let action = p.sigactions[sig as usize];
            if action.handler == 1 {
                sig += 1;
                continue;
            }
            if action.handler == 0 {
                match default_action(sig) {
                    DefaultAction::Ignore | DefaultAction::Continue => {
                        sig += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            return true;
        }
        return false;
    }
    false
}

/// Consume the lowest pending signal selected by `mask` (signalfd).
pub fn take_pending_mask(pid: u64, tid: u64, mask: u64) -> Option<u64> {
    if let Some(sig) = crate::task::take_thread_pending_mask(tid, mask) {
        return Some(sig);
    }
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            let ready = p.pending & mask;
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

/// Pending mask for `tid` (thread plus process directed), without consuming.
pub fn pending_mask(pid: u64, tid: u64) -> u64 {
    let thread_pending = crate::task::thread_pending(tid);
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.pending | thread_pending;
        }
    }
    thread_pending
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
    if path.is_empty() || path.len() >= 256 {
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

/// Process group of `pid`, or 0 when it is not live.
pub fn pgid(pid: u64) -> u64 {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.pgid;
        }
    }
    0
}

/// Session of `pid`, or 0 when it is not live.
pub fn sid(pid: u64) -> u64 {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            return p.sid;
        }
    }
    0
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PgrpError {
    NoProcess,
    Perm,
    NoGroup,
}

/// Implement `setpgid`: the caller may move itself or a direct child into a
/// process group of the same session.  `pgid == 0` selects `target`.
pub fn set_pgid(caller: u64, target: u64, pgid: u64) -> Result<(), PgrpError> {
    let _guard = LOCK.lock();
    let table = procs();
    let mut caller_sid = 0u64;
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == caller {
            caller_sid = p.sid;
            break;
        }
    }
    if caller_sid == 0 {
        return Err(PgrpError::NoProcess);
    }
    let mut target_slot = None;
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pid == target {
            target_slot = Some(slot);
            break;
        }
    }
    let Some(slot) = target_slot else {
        return Err(PgrpError::NoProcess);
    };
    let target_sid;
    {
        let p = unsafe { &*table.add(slot) };
        if target != caller && p.parent != caller {
            return Err(PgrpError::Perm);
        }
        target_sid = p.sid;
    }
    if target_sid != caller_sid {
        return Err(PgrpError::Perm);
    }
    let pgid = if pgid == 0 { target } else { pgid };
    if pgid == 0 {
        return Err(PgrpError::NoProcess);
    }
    // Setting a process to its own pid creates the group; otherwise the
    // target group must already exist in this session.
    if pgid != target {
        let mut exists = false;
        for other in 0..MAX_PROCS {
            let p = unsafe { &*table.add(other) };
            if p.state == State::Live && p.pgid == pgid && p.sid == target_sid {
                exists = true;
                break;
            }
        }
        if !exists {
            return Err(PgrpError::NoGroup);
        }
    }
    let p = unsafe { &mut *table.add(slot) };
    p.pgid = pgid;
    Ok(())
}

/// `setsid`: become a session and process-group leader, and drop the
/// controlling terminal.
pub fn setsid(pid: u64) -> Option<u64> {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &mut *table.add(slot) };
        if p.state == State::Live && p.pid == pid {
            p.pgid = pid;
            p.sid = pid;
            p.ctty = -1;
            return Some(pid);
        }
    }
    None
}

/// Whether any live process belongs to `pgid`.
pub fn pgrp_exists(pgid: u64) -> bool {
    let _guard = LOCK.lock();
    let table = procs();
    for slot in 0..MAX_PROCS {
        let p = unsafe { &*table.add(slot) };
        if p.state == State::Live && p.pgid == pgid {
            return true;
        }
    }
    false
}

/// Send `sig` to every live process in `pgid`.
pub fn signal_pgrp(pgid: u64, sig: u64) -> bool {
    if pgid == 0 {
        return false;
    }
    let mut pids = [0u64; MAX_PROCS];
    let mut count = 0;
    {
        let _guard = LOCK.lock();
        let table = procs();
        for slot in 0..MAX_PROCS {
            let p = unsafe { &*table.add(slot) };
            if p.state == State::Live && p.pgid == pgid {
                pids[count] = p.pid;
                count += 1;
            }
        }
    }
    for pid in &pids[..count] {
        signal(*pid, sig);
    }
    count != 0
}

/// Process-table occupancy split by state.
pub fn counts() -> (usize, usize, usize) {
    let _guard = LOCK.lock();
    let table = procs();
    let mut live = 0;
    let mut zombie = 0;
    let mut free = 0;
    for slot in 0..MAX_PROCS {
        match unsafe { (*table.add(slot)).state } {
            State::Live => live += 1,
            State::Zombie => zombie += 1,
            State::Free => free += 1,
        }
    }
    (live, zombie, free)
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
    fd_dup_from(pid, oldfd, 0)
}

/// Duplicate `oldfd` into the lowest free descriptor at or above `min_fd`.
pub fn fd_dup_from(pid: u64, oldfd: u64, min_fd: u64) -> Option<u64> {
    if min_fd as usize >= MAX_FDS {
        return None;
    }
    let _guard = LOCK.lock();
    let slot = find_pid_locked(pid)?;
    let p = unsafe { &mut *procs().add(slot) };
    if oldfd as usize >= MAX_FDS || !p.fds[oldfd as usize].used {
        return None;
    }
    let desc = p.fds[oldfd as usize];
    for fd in min_fd as usize..MAX_FDS {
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

/// Release one descriptor and its underlying object when this was the last
/// reference.  Console and VFS descriptors carry no shared object state.
pub fn fd_release(pid: u64, fd: u64) -> bool {
    let desc = {
        let _guard = LOCK.lock();
        let Some(slot) = find_pid_locked(pid) else {
            return false;
        };
        let p = unsafe { &mut *procs().add(slot) };
        if fd as usize >= MAX_FDS || !p.fds[fd as usize].used {
            return false;
        }
        let desc = p.fds[fd as usize];
        p.fds[fd as usize] = FileDesc::EMPTY;
        desc
    };
    crate::net::epoll_forget(pid, fd as i32);
    descriptor_release(desc);
    true
}

fn descriptor_release(desc: FileDesc) {
    if desc.console {
        return;
    }
    if desc.kind == KIND_VFS {
        if fd_refs(desc.kind, desc.index) == 0 {
            if let Some(number) = crate::vfs::pty_master(desc.index) {
                crate::pty::close_master(number);
            } else if let Some(number) = crate::vfs::pty_slave(desc.index) {
                crate::pty::close_slave(number);
            }
        }
        return;
    }
    if fd_refs(desc.kind, desc.index) != 0 {
        return;
    }
    match desc.kind {
        KIND_SOCKET => crate::net::close(desc.index),
        KIND_EPOLL => crate::net::epoll_close(desc.index),
        KIND_EVENTFD => crate::event::eventfd_close(desc.index),
        KIND_TIMERFD => crate::event::timerfd_close(desc.index),
        KIND_SIGNALFD => crate::event::signalfd_close(desc.index),
        KIND_INOTIFY => crate::event::inotify_close(desc.index),
        _ => {}
    }
}

/// Close every descriptor marked `O_CLOEXEC` after a successful exec.
pub fn close_cloexec(pid: u64) {
    const O_CLOEXEC: u64 = 0x8_0000;
    let mut pending = [FileDesc::EMPTY; MAX_FDS];
    let mut used = 0usize;
    {
        let _guard = LOCK.lock();
        let Some(slot) = find_pid_locked(pid) else {
            return;
        };
        let p = unsafe { &mut *procs().add(slot) };
        for fd in 3..MAX_FDS {
            if p.fds[fd].used && p.fds[fd].flags & O_CLOEXEC != 0 {
                pending[used] = p.fds[fd];
                used += 1;
                p.fds[fd] = FileDesc::EMPTY;
            }
        }
    }
    for desc in &pending[..used] {
        descriptor_release(*desc);
    }
}

/// Drop every descriptor when the last task of a process has exited.
pub fn release_all_fds(pid: u64) {
    let mut pending = [FileDesc::EMPTY; MAX_FDS];
    let mut used = 0usize;
    {
        let _guard = LOCK.lock();
        let Some(slot) = find_pid_locked(pid) else {
            return;
        };
        let p = unsafe { &mut *procs().add(slot) };
        for fd in 0..MAX_FDS {
            if p.fds[fd].used {
                pending[used] = p.fds[fd];
                used += 1;
                p.fds[fd] = FileDesc::EMPTY;
            }
        }
    }
    for desc in &pending[..used] {
        descriptor_release(*desc);
    }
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
