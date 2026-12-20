//! POSIX signal state, delivery and the user signal-return trampoline.

use core::mem::size_of;
use core::sync::atomic::Ordering;

use canq_common::signal::{
    default_action as policy_action, sanitize_block_mask, DefaultAction,
};

use crate::cpu;
use crate::sched::{self, current_task, Task, TASK_STOPPED};
use crate::trap::TrapFrame;

pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGKILL: u32 = 9;
pub const SIGSEGV: u32 = 11;
pub const SIGPIPE: u32 = 13;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;

pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;
pub const SA_SIGINFO: u32 = 0x0000_0004;
pub const SA_RESTART: u32 = 0x1000_0000;
pub const SA_NODEFER: u32 = 0x4000_0000;
pub const SA_RESETHAND: u32 = 0x8000_0000;

const EINVAL: isize = -22;
const EFAULT: isize = -14;
const SIGFRAME_MAGIC: u64 = 0x4341_4e51_5349_4746; // "CANQSIGF"
const SIGFRAME_SIZE: usize = size_of::<SignalFrame>();

#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: usize,
    pub flags: u32,
    pub mask: u32,
}

impl SigAction {
    pub const fn default() -> Self {
        Self {
            handler: SIG_DFL,
            flags: 0,
            mask: 0,
        }
    }
}

#[repr(C)]
struct SignalFrame {
    magic: u64,
    regs: [u64; 32],
    sepc: u64,
    sstatus: u64,
    blocked: u32,
    _pad: u32,
    siginfo: [u8; 128],
}

const _: () = assert!(SIGFRAME_SIZE == 416);

fn bit(sig: u32) -> u32 {
    1u32 << (sig - 1)
}

pub fn action(t: *mut Task, sig: u32) -> SigAction {
    if t.is_null() {
        return SigAction::default();
    }
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    crate::proc::action(tgid, sig)
}

pub fn set_action(t: *mut Task, sig: u32, action: SigAction) {
    if t.is_null() {
        return;
    }
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    crate::proc::set_action(tgid, sig, action);
}

pub fn copy_state(parent: *mut Task, child: *mut Task) {
    unsafe {
        (*child)
            .blocked
            .store((*parent).blocked.load(Ordering::Acquire), Ordering::Release);
        (*child).pending.store(0, Ordering::Release);
        (*child).term_signal.store(0, Ordering::Release);
    }
}

pub fn reset_on_exec(t: *mut Task) {
    if t.is_null() {
        return;
    }
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    crate::proc::reset_actions(tgid);
    unsafe {
        (*t).pending.store(0, Ordering::Release);
    }
}

pub fn pending_unblocked(t: *mut Task) -> bool {
    if t.is_null() {
        return false;
    }
    if crate::sched::group_exit_pending(t) {
        return true;
    }
    unsafe {
        // SIGCONT is delivered at trap exit but must not make blocking
        // syscalls return EINTR (otherwise `bg` would make `sleep` exit).
        let p = (*t).pending.load(Ordering::Acquire) & !(*t).blocked.load(Ordering::Acquire);
        (p & !bit(SIGCONT)) != 0
    }
}

/// True when every pending unblocked signal has a handler installed with
/// `SA_RESTART`.  Trap exit uses this to re-execute a restartable ecall
/// after the handler returns.
pub fn restart_pending(t: *mut Task) -> bool {
    if t.is_null() {
        return false;
    }
    let pending = unsafe {
        (*t).pending.load(Ordering::Acquire) & !(*t).blocked.load(Ordering::Acquire)
    } & !bit(SIGCONT);
    if pending == 0 {
        return false;
    }
    let mut sig = 1;
    while sig < 32 {
        if pending & bit(sig) != 0 {
            let act = action(t, sig);
            if act.handler <= 1 || act.flags & SA_RESTART == 0 {
                return false;
            }
        }
        sig += 1;
    }
    true
}

/// True when a blocking syscall should return `EINTR` instead of being
/// restarted after a signal handler.
pub fn interrupted(t: *mut Task) -> bool {
    pending_unblocked(t) && !restart_pending(t)
}

pub fn send(t: *mut Task, sig: u32) -> bool {
    if t.is_null() || sig == 0 || sig >= 32 {
        return false;
    }
    // SIGCONT resumes a stopped task even when its disposition is SIG_IGN.
    if sig == SIGCONT {
        unsafe { (*t).pending.fetch_or(bit(sig), Ordering::Release) };
        continue_task(t);
        return true;
    }
    let action = action(t, sig);
    if action.handler == SIG_IGN && sig != SIGKILL && sig != SIGSTOP {
        return true;
    }
    unsafe {
        (*t).pending.fetch_or(bit(sig), Ordering::Release);
        if sig == SIGKILL && (*t).state.load(Ordering::Acquire) == TASK_STOPPED {
            sched::make_runnable(t);
        }
    }
    true
}

/// Deliver a process-directed signal.  Stop/continue signals must reach every
/// stopped thread; ordinary signals are queued on one live thread and the
/// group-exit or handler path takes it from there.
pub fn send_process(pid: u32, sig: u32) -> bool {
    // tgid_tasks returns raw Task pointers after dropping the table lock;
    // keep local IRQs disabled so no scheduling point can reclaim them.
    let flags = cpu::irq_save();
    let mut tasks = [core::ptr::null_mut(); 64];
    let n = sched::tgid_tasks(pid, &mut tasks);
    if n == 0 {
        cpu::irq_restore(flags);
        return false;
    }
    let all = sig == SIGCONT
        || matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU);
    if all {
        let mut i = 0;
        while i < n {
            send(tasks[i], sig);
            i += 1;
        }
    } else {
        send(tasks[0], sig);
    }
    cpu::irq_restore(flags);
    true
}

pub fn send_pgrp(pgid: u32, sig: u32) -> bool {
    let flags = cpu::irq_save();
    let mut tasks = [core::ptr::null_mut(); 64];
    let n = sched::pgrp_tasks(pgid, &mut tasks);
    let mut i = 0;
    while i < n {
        send(tasks[i], sig);
        i += 1;
    }
    cpu::irq_restore(flags);
    n != 0
}

pub fn send_current(sig: u32) -> bool {
    let flags = cpu::irq_save();
    let ok = send(current_task(), sig);
    cpu::irq_restore(flags);
    ok
}

pub fn terminate(t: *mut Task, sig: u32) -> ! {
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    crate::proc::set_term_signal(tgid, sig as u64);
    let leader = sched::tgid_leader(tgid);
    if !leader.is_null() {
        unsafe { (*leader).term_signal.store(sig, Ordering::Release) };
    }
    unsafe { (*t).term_signal.store(sig, Ordering::Release) };
    sched::mark_group_exit(tgid, 128 + sig as usize);
    sched::task_exit_with_status(128 + sig as usize)
}

pub fn stop(t: *mut Task, sig: u32) {
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    let first = crate::proc::stop(tgid, sig as u64);
    unsafe {
        (*t).state.store(TASK_STOPPED, Ordering::Release);
    }
    if first {
        let parent = crate::proc::parent_pid(tgid);
        if parent != 0 {
            send_process(parent, SIGCHLD);
        }
    }
    cpu::this_cpu().need_resched.store(true, Ordering::Relaxed);
}

pub fn continue_task(t: *mut Task) {
    let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
    unsafe {
        if (*t).state.load(Ordering::Acquire) == TASK_STOPPED {
            let resumed = crate::proc::resume(tgid);
            sched::make_runnable(t);
            if resumed {
                let parent = crate::proc::parent_pid(tgid);
                if parent != 0 {
                    send_process(parent, SIGCHLD);
                }
            }
        }
    }
}

fn setup_frame(frame: &mut TrapFrame, t: *mut Task, sig: u32, act: SigAction) -> Result<(), isize> {
    let sp = frame.regs[2];
    if sp <= crate::mm::USER_BASE + SIGFRAME_SIZE {
        return Err(EFAULT);
    }
    let addr = (sp - SIGFRAME_SIZE) & !0xf;
    let sf = SignalFrame {
        magic: SIGFRAME_MAGIC,
        regs: {
            let mut r = [0u64; 32];
            let mut i = 0;
            while i < 32 {
                r[i] = frame.regs[i] as u64;
                i += 1;
            }
            r
        },
        sepc: frame.sepc as u64,
        sstatus: frame.sstatus as u64,
        blocked: unsafe { (*t).blocked.load(Ordering::Acquire) },
        _pad: 0,
        siginfo: {
            let mut info = [0u8; 128];
            info[0..4].copy_from_slice(&sig.to_ne_bytes());
            // SI_USER with an unknown sender.
            info[8..12].copy_from_slice(&0i32.to_ne_bytes());
            info
        },
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(&sf as *const SignalFrame as *const u8, SIGFRAME_SIZE)
    };
    crate::user::copy_to_user(addr, bytes)?;

    let mut blocked = act.mask;
    if act.flags & SA_NODEFER == 0 {
        blocked |= bit(sig);
    }
    unsafe {
        (*t).blocked.fetch_or(blocked, Ordering::Release);
        if act.flags & SA_RESETHAND != 0 {
            set_action(t, sig, SigAction::default());
        }
    }
    frame.regs[1] = crate::mm::USER_VDSO_VA;
    frame.regs[2] = addr;
    frame.regs[10] = sig as usize;
    frame.regs[11] = if act.flags & SA_SIGINFO != 0 {
        addr + core::mem::offset_of!(SignalFrame, siginfo)
    } else {
        0
    };
    frame.regs[12] = 0;
    frame.sepc = act.handler;
    Ok(())
}

fn default_action(sig: u32) -> u8 {
    match policy_action(sig) {
        DefaultAction::Ignore => 0,
        DefaultAction::Continue => 3,
        DefaultAction::Stop => 2,
        DefaultAction::Terminate => 1,
    }
}

/// Return the first pending stop signal that has its default action, if any.
/// Blocking syscalls use this to park the task inline: the sleep must not
/// return EINTR, otherwise BusyBox's sleep exits on Ctrl-Z instead of
/// continuing after `bg`.
pub fn take_stop_signal(t: *mut Task) -> Option<u32> {
    let pending =
        unsafe { (*t).pending.load(Ordering::Acquire) & !(*t).blocked.load(Ordering::Acquire) };
    let mut sig = 1;
    while sig < 32 {
        if pending & bit(sig) != 0 {
            let default_stop = matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU);
            // SIGSTOP cannot be caught; the other stop signals only stop
            // when their disposition is the default.
            if default_stop && action(t, sig).handler == SIG_DFL {
                return Some(sig);
            }
        }
        sig += 1;
    }
    None
}

/// Park the current task until SIGCONT.  Called from blocking syscalls with
/// IRQs enabled; the matching SIGCONT wake makes us runnable again.
pub fn stop_now(t: *mut Task, sig: u32) {
    let flags = cpu::irq_save();
    unsafe { (*t).pending.fetch_and(!bit(sig), Ordering::Release) };
    stop(t, sig);
    // SIGCONT may already be pending (or arrive on another hart between the
    // state store and schedule()); treat that as an immediate resume instead
    // of parking forever.
    let continued = unsafe { (*t).pending.fetch_and(!bit(SIGCONT), Ordering::Release) } & bit(SIGCONT)
        != 0;
    if continued {
        let tgid = unsafe { (*t).tgid.load(Ordering::Acquire) };
        crate::proc::resume(tgid);
        unsafe {
            (*t).state.store(crate::sched::TASK_RUNNING, Ordering::Release);
        }
        cpu::irq_restore(flags);
        return;
    }
    sched::schedule();
    cpu::irq_restore(flags);
}

/// Deliver one pending unblocked signal to the current user trap frame.
pub fn deliver_pending(frame: &mut TrapFrame) {
    let t = current_task();
    if t.is_null() || unsafe { (*t).mm.is_null() } {
        return;
    }
    loop {
        let pending =
            unsafe { (*t).pending.load(Ordering::Acquire) & !(*t).blocked.load(Ordering::Acquire) };
        if pending == 0 {
            return;
        }
        let sig = pending.trailing_zeros() + 1;
        unsafe { (*t).pending.fetch_and(!bit(sig), Ordering::Release) };

        if sig == SIGKILL {
            terminate(t, SIGKILL);
        }
        if sig == SIGSTOP {
            stop(t, SIGSTOP);
            return;
        }

        let act = action(t, sig);
        if act.handler > 1 {
            if setup_frame(frame, t, sig, act).is_err() {
                terminate(t, SIGSEGV);
            }
            return;
        }
        if act.handler == SIG_IGN {
            continue;
        }
        match default_action(sig) {
            0 => {}
            3 => continue_task(t),
            2 => {
                stop(t, sig);
                return;
            }
            _ => terminate(t, sig),
        }
    }
}

/// Linux rt_sigreturn: restore the frame saved by `setup_frame`.
pub fn rt_sigreturn(frame: &mut TrapFrame) -> isize {
    let addr = frame.regs[2];
    let mut sf = SignalFrame {
        magic: 0,
        regs: [0; 32],
        sepc: 0,
        sstatus: 0,
        blocked: 0,
        _pad: 0,
        siginfo: [0; 128],
    };
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(&mut sf as *mut SignalFrame as *mut u8, SIGFRAME_SIZE)
    };
    if crate::user::copy_from_user(addr, bytes).is_err() || sf.magic != SIGFRAME_MAGIC {
        let t = current_task();
        terminate(t, SIGSEGV);
    }
    let mut i = 0;
    while i < 32 {
        frame.regs[i] = sf.regs[i] as usize;
        i += 1;
    }
    frame.sepc = sf.sepc as usize;
    frame.sstatus = sf.sstatus as usize & !crate::trap::SSTATUS_SPP;
    let t = current_task();
    unsafe { (*t).blocked.store(sf.blocked, Ordering::Release) };
    0
}

pub fn set_mask(t: *mut Task, how: usize, set: u32) -> Result<(), isize> {
    unsafe {
        let old = (*t).blocked.load(Ordering::Acquire);
        let new = match how {
            0 => old | set,
            1 => old & !set,
            2 => set,
            _ => return Err(EINVAL),
        };
        (*t)
            .blocked
            .store(sanitize_block_mask(new as u64) as u32, Ordering::Release);
    }
    Ok(())
}

pub fn blocked(t: *mut Task) -> u32 {
    unsafe { (*t).blocked.load(Ordering::Acquire) }
}

/// True when a signal is ignored or blocked, so terminal access checks can
/// let a background process through instead of stopping it forever.
pub fn ignored_or_blocked(t: *mut Task, sig: u32) -> bool {
    action(t, sig).handler == SIG_IGN || (blocked(t) & bit(sig)) != 0
}
