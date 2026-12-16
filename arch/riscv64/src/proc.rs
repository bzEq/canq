//! Fixed-size RISC-V process table.
//!
//! Tasks are still scheduler slots with per-thread state (tid, kernel stack,
//! FPU, signal mask and address-space reference), but process-wide state now
//! lives here: pid, parent, process group/session, child links and the
//! exit/wait status.  A process survives its leader thread; it becomes a
//! zombie only when its last task is switched away.

use core::ptr;

use canq_common::child_table::{ChildTable, MAX_CHILDREN};
use canq_kernel_core::process::{ProcessCore, State, WaitAction, WaitOptions};

use crate::mm::AddressSpace;
use crate::sched;
use crate::signal::SigAction;
use crate::sync::IrqSpinLock;

pub const MAX_PROCS: usize = 256;
pub const KERNEL_PID: u32 = 0;

pub struct Process {
    pub core: ProcessCore,
    /// Address space snapshot.  The scheduler's per-task references own the
    /// lifetime; this pointer is cleared when the last task exits.
    pub mm: *mut AddressSpace,
    pub parent: *mut Process,
    pub children: ChildTable<Process>,
    /// Process-wide signal dispositions.  Pending masks stay per thread.
    pub sigactions: [SigAction; 32],
}

impl Process {
    const EMPTY: Self = Self {
        core: ProcessCore::EMPTY,
        mm: ptr::null_mut(),
        parent: ptr::null_mut(),
        children: ChildTable::new(),
        sigactions: [SigAction::default(); 32],
    };
}

static PROCS: IrqSpinLock<[Process; MAX_PROCS]> =
    IrqSpinLock::new([const { Process::EMPTY }; MAX_PROCS]);

fn table() -> *mut Process {
    PROCS.data_ptr().cast::<Process>()
}

unsafe fn find_free_locked() -> Option<usize> {
    let table = table();
    for slot in 0..MAX_PROCS {
        if (*table.add(slot)).core.state == State::Free {
            return Some(slot);
        }
    }
    None
}

unsafe fn find_pid_locked(pid: u32) -> *mut Process {
    if pid == KERNEL_PID {
        return ptr::null_mut();
    }
    let table = table();
    for slot in 0..MAX_PROCS {
        let process = table.add(slot);
        if (*process).core.state != State::Free && (*process).core.pid == pid as u64 {
            return process;
        }
    }
    ptr::null_mut()
}

unsafe fn unlink_child_locked(process: *mut Process) {
    let parent = (*process).parent;
    if parent.is_null() {
        return;
    }
    let mut slot = 0;
    while slot < MAX_CHILDREN {
        if (*parent).children.get(slot) == process {
            let removed = (*parent).children.take(slot);
            debug_assert_eq!(removed, process);
            return;
        }
        slot += 1;
    }
    debug_assert!(false, "process missing from parent child table");
}

/// Allocate a process and reserve the leader task id.  The caller must spawn
/// the leader with `pid` as its forced task id and then install its address
/// space with [`set_mm`].
pub unsafe fn create(parent_pid: u32) -> Option<u32> {
    let _guard = PROCS.lock();
    let slot = find_free_locked()?;
    let pid = sched::alloc_task_id();
    if pid == KERNEL_PID {
        return None;
    }
    let table = table();
    let process = table.add(slot);
    *process = Process::EMPTY;
    (*process).core = ProcessCore::new(pid as u64, parent_pid as u64);

    if parent_pid != KERNEL_PID {
        let parent = find_pid_locked(parent_pid);
        if parent.is_null() || (*parent).core.state != State::Live {
            *process = Process::EMPTY;
            return None;
        }
        (*process).parent = parent;
        (*process).core.pgid = (*parent).core.pgid;
        (*process).core.sid = (*parent).core.sid;
        (*process).sigactions = (*parent).sigactions;
        if (*parent).children.add(process).is_none() {
            *process = Process::EMPTY;
            return None;
        }
    }
    Some(pid)
}

/// Roll back a process whose leader task could not be spawned.
pub unsafe fn abort(pid: u32) {
    let _guard = PROCS.lock();
    let process = find_pid_locked(pid);
    if process.is_null() {
        return;
    }
    unlink_child_locked(process);
    *process = Process::EMPTY;
}

/// Account for a cloned thread.  Returns false when the process is gone.
pub fn thread_created(pid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            return false;
        }
        (*process).core.add_task()
    }
}

/// Undo a thread reservation when the scheduler could not spawn it.
pub fn thread_aborted(pid: u32) {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if !process.is_null()
            && (*process).core.state == State::Live
            && (*process).core.tasks > 1
        {
            (*process).core.tasks -= 1;
        }
    }
}

/// Account for one task that has fully switched away.  Returns the parent pid
/// when this was the last task and the process became a zombie.
pub unsafe fn task_exited(pid: u32, status: i64, term_signal: u64) -> Option<u32> {
    let parent_pid;
    {
        let _guard = PROCS.lock();
        let process = find_pid_locked(pid);
        if process.is_null() {
            return None;
        }
        if !(*process).core.exit_task(status, term_signal) {
            return None;
        }
        (*process).mm = ptr::null_mut();
        parent_pid = (*process).core.parent as u32;

        // A dead process cannot be a parent.  Its live children become
        // orphans; zombie children have no waiter and are reclaimed by the
        // process reaper.
        let mut slot = 0;
        while slot < MAX_CHILDREN {
            let child = (*process).children.take(slot);
            if !child.is_null() {
                (*child).parent = ptr::null_mut();
                (*child).core.parent = 0;
            }
            slot += 1;
        }
    }
    Some(parent_pid)
}

pub fn children_has_room(pid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        !process.is_null() && (*process).children.find_free().is_some()
    }
}

pub fn child_count(pid: u32) -> usize {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            0
        } else {
            (*process).children.count()
        }
    }
}

pub unsafe fn check_children(pid: u32) {
    let _guard = PROCS.lock();
    let process = find_pid_locked(pid);
    assert!(!process.is_null(), "check_children on a missing process");
    let mut seen = [ptr::null_mut::<Process>(); MAX_CHILDREN];
    let mut count = 0;
    let mut slot = 0;
    while slot < MAX_CHILDREN {
        let child = (*process).children.get(slot);
        if !child.is_null() {
            assert!(!seen[..count].contains(&child), "duplicate child slot");
            assert_eq!((*child).parent, process, "child parent link mismatch");
            assert_ne!((*child).core.state, State::Free, "free child in table");
            seen[count] = child;
            count += 1;
        }
        slot += 1;
    }
    assert_eq!((*process).children.count(), count, "child slot count mismatch");
}

pub enum WaitOutcome {
    Reaped {
        pid: u32,
        status: i64,
        term_signal: u64,
    },
    Stopped {
        pid: u32,
        signal: u64,
    },
    Continued {
        pid: u32,
    },
    Running,
    NoChild,
}

/// Try to reap a zombie child of `parent` or report a stop/continue event.
/// A non-positive `want` matches any child.
pub fn try_wait(parent_pid: u32, want: i64, options: WaitOptions) -> WaitOutcome {
    let _guard = PROCS.lock();
    unsafe {
        let parent = find_pid_locked(parent_pid);
        if parent.is_null() || (*parent).core.state != State::Live {
            return WaitOutcome::NoChild;
        }
        let mut running = false;
        let mut slot = 0;
        while slot < MAX_CHILDREN {
            let child = (*parent).children.get(slot);
            if child.is_null() {
                slot += 1;
                continue;
            }
            let pid_matches = want <= 0 || (*child).core.pid == want as u64;
            match (*child).core.wait_action(options, pid_matches) {
                WaitAction::NoChild => {}
                WaitAction::Reap => {
                    let pid = (*child).core.pid as u32;
                    let status = (*child).core.status;
                    let term_signal = (*child).core.term_signal;
                    return WaitOutcome::Reaped {
                        pid,
                        status,
                        term_signal,
                    };
                }
                WaitAction::Stopped => {
                    let signal = (*child).core.take_stop().unwrap_or(0);
                    return WaitOutcome::Stopped {
                        pid: (*child).core.pid as u32,
                        signal,
                    };
                }
                WaitAction::Continued => {
                    (*child).core.take_continued();
                    return WaitOutcome::Continued {
                        pid: (*child).core.pid as u32,
                    };
                }
                WaitAction::Running => running = true,
            }
            slot += 1;
        }
        if running {
            WaitOutcome::Running
        } else {
            WaitOutcome::NoChild
        }
    }
}

/// Release a zombie child after its status has been copied out.  Keeping the
/// reap separate lets `wait4` return EFAULT without losing the child.
pub fn reap_child(parent_pid: u32, child_pid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let parent = find_pid_locked(parent_pid);
        if parent.is_null() {
            return false;
        }
        let mut slot = 0;
        while slot < MAX_CHILDREN {
            let child = (*parent).children.get(slot);
            if !child.is_null() && (*child).core.pid == child_pid as u64 {
                let removed = (*parent).children.take(slot);
                debug_assert_eq!(removed, child);
                *child = Process::EMPTY;
                return true;
            }
            slot += 1;
        }
    }
    false
}

/// Reclaim zombie processes whose parent is gone.  Called from the reaper
/// kernel task; returns the number of entries released.
pub unsafe fn reap_orphans() -> usize {
    let mut reaped = 0;
    let _guard = PROCS.lock();
    let table = table();
    for slot in 0..MAX_PROCS {
        let process = table.add(slot);
        if (*process).core.state == State::Zombie && (*process).parent.is_null() {
            *process = Process::EMPTY;
            reaped += 1;
        }
    }
    reaped
}

pub fn orphan_count() -> usize {
    let _guard = PROCS.lock();
    let mut count = 0;
    unsafe {
        let table = table();
        for slot in 0..MAX_PROCS {
            let process = table.add(slot);
            if (*process).core.state == State::Zombie && (*process).parent.is_null() {
                count += 1;
            }
        }
    }
    count
}

/// Process pointer for immediate inspection.  Callers must keep IRQs
/// disabled or hold the process-table lock; entries are reset only here.
pub fn find(pid: u32) -> *mut Process {
    let _guard = PROCS.lock();
    unsafe { find_pid_locked(pid) }
}

pub fn set_mm(pid: u32, mm: *mut AddressSpace) {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if !process.is_null() {
            (*process).mm = mm;
        }
    }
}

pub fn pgid(pid: u32) -> u32 {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            0
        } else {
            (*process).core.pgid as u32
        }
    }
}

pub fn sid(pid: u32) -> u32 {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            0
        } else {
            (*process).core.sid as u32
        }
    }
}

pub fn set_pgid(pid: u32, pgid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() || (*process).core.state != State::Live {
            return false;
        }
        (*process).core.pgid = pgid as u64;
        true
    }
}

pub fn set_sid_pgid(pid: u32, sid: u32, pgid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() || (*process).core.state != State::Live {
            return false;
        }
        (*process).core.sid = sid as u64;
        (*process).core.pgid = pgid as u64;
        true
    }
}

pub fn is_live(pid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        !process.is_null() && (*process).core.state == State::Live
    }
}

pub fn parent_pid(pid: u32) -> u32 {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            0
        } else {
            (*process).core.parent as u32
        }
    }
}

pub fn stop(pid: u32, signal: u64) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() || (*process).core.state != State::Live {
            return false;
        }
        let was_stopped = (*process).core.stopped;
        (*process).core.stop(signal);
        !was_stopped
    }
}

pub fn resume(pid: u32) -> bool {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() || (*process).core.state != State::Live {
            return false;
        }
        (*process).core.resume()
    }
}

pub fn action(pid: u32, sig: u32) -> SigAction {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() || sig as usize >= 32 {
            SigAction::default()
        } else {
            (*process).sigactions[sig as usize]
        }
    }
}

pub fn set_action(pid: u32, sig: u32, action: SigAction) {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if !process.is_null() && (sig as usize) < 32 {
            (*process).sigactions[sig as usize] = action;
        }
    }
}

pub fn copy_group(from_pid: u32, to_pid: u32) {
    let _guard = PROCS.lock();
    unsafe {
        let from = find_pid_locked(from_pid);
        let to = find_pid_locked(to_pid);
        if !from.is_null() && !to.is_null() {
            (*to).core.pgid = (*from).core.pgid;
            (*to).core.sid = (*from).core.sid;
        }
    }
}

pub fn copy_actions(from_pid: u32, to_pid: u32) {
    let _guard = PROCS.lock();
    unsafe {
        let from = find_pid_locked(from_pid);
        let to = find_pid_locked(to_pid);
        if !from.is_null() && !to.is_null() {
            (*to).sigactions = (*from).sigactions;
        }
    }
}

pub fn reset_actions(pid: u32) {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if process.is_null() {
            return;
        }
        let mut sig = 1;
        while sig < 32 {
            if (*process).sigactions[sig].handler != crate::signal::SIG_IGN {
                (*process).sigactions[sig] = SigAction::default();
            }
            sig += 1;
        }
    }
}

pub fn set_term_signal(pid: u32, signal: u64) {
    let _guard = PROCS.lock();
    unsafe {
        let process = find_pid_locked(pid);
        if !process.is_null() {
            (*process).core.term_signal = signal;
        }
    }
}

pub fn user_pids(out: &mut [u32]) -> usize {
    let _guard = PROCS.lock();
    let mut count = 0;
    unsafe {
        let table = table();
        let mut slot = 0;
        while slot < MAX_PROCS && count < out.len() {
            let process = table.add(slot);
            if (*process).core.state == State::Live {
                out[count] = (*process).core.pid as u32;
                count += 1;
            }
            slot += 1;
        }
    }
    count
}

pub fn oom_candidates(out: &mut [canq_kernel_core::oom::Candidate]) -> usize {
    let _guard = PROCS.lock();
    let mut count = 0;
    unsafe {
        let table = table();
        let mut slot = 0;
        while slot < MAX_PROCS && count < out.len() {
            let process = table.add(slot);
            if (*process).core.state == State::Live && !(*process).mm.is_null() {
                out[count] = canq_kernel_core::oom::Candidate {
                    pid: (*process).core.pid as u32,
                    rss_bytes: (*(*process).mm).memory_stats().rss_bytes as u64,
                    protected: (*process).core.pid == 1,
                };
                count += 1;
            }
            slot += 1;
        }
    }
    count
}

pub fn total_page_table_bytes() -> usize {
    let _guard = PROCS.lock();
    let mut total = 0;
    unsafe {
        let table = table();
        for slot in 0..MAX_PROCS {
            let process = table.add(slot);
            if (*process).core.state == State::Live && !(*process).mm.is_null() {
                total += (*(*process).mm).page_table_bytes();
            }
        }
    }
    total
}

/// Snapshot processes in one process group.
pub fn pgrp_pids(pgid: u32, out: &mut [u32]) -> usize {
    let _guard = PROCS.lock();
    let mut count = 0;
    unsafe {
        let table = table();
        let mut slot = 0;
        while slot < MAX_PROCS && count < out.len() {
            let process = table.add(slot);
            if (*process).core.state == State::Live && (*process).core.pgid == pgid as u64 {
                out[count] = (*process).core.pid as u32;
                count += 1;
            }
            slot += 1;
        }
    }
    count
}
