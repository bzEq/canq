// Verus model of the RISC-V syscall interrupt contract.
//
// This is a standalone proof model because the bare-metal kernel crate uses
// inline assembly, raw user pointers and `no_std` dependencies that the Verus
// frontend does not compile directly.  The state/mode names mirror
// arch/riscv64/src/trap.rs, arch/riscv64/src/user.rs and
// arch/riscv64/src/sched.rs:
//
//   TrapEnter          trap.S saves the frame and hardware clears SIE
//   SyscallDispatch    the unified handle_ecall wrapper enables IRQs
//   WaitPoll           wait loops yield without changing the syscall mask
//   SyscallExit        the wrapper masks IRQs before returning to trap exit
//   TimerTick          the timer interrupt is deliverable only with SIE set
//
// Run with:
//   verus verify/verus/syscall_irq.rs

use vstd::prelude::*;

verus! {

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    User,
    Trap,
    Syscall,
    Kernel,
}

pub struct Context {
    pub mode: Mode,
    pub irq_enabled: bool,
}

/// The invariant the unified RISC-V policy maintains for syscall bodies:
/// every instruction in a syscall body runs with SIE set.  A trap-entry
/// context, by contrast, is the short assembly-to-dispatch window with SIE
/// clear after hardware saved the frame.
pub open spec fn syscall_irq_invariant(c: Context) -> bool {
    match c.mode {
        Mode::User => c.irq_enabled,
        Mode::Trap => !c.irq_enabled,
        Mode::Syscall => c.irq_enabled,
        Mode::Kernel => true,
    }
}

/// Trap entry saves the full frame and clears SIE.
fn trap_enter(user: Context) -> (trap: Context)
    requires
        user.mode == Mode::User,
        user.irq_enabled,
    ensures
        trap.mode == Mode::Trap,
        !trap.irq_enabled,
        syscall_irq_invariant(trap),
{
    Context { mode: Mode::Trap, irq_enabled: false }
}

/// Unified syscall entry: one central enable after the frame is saved.
fn syscall_dispatch(trap: Context) -> (sys: Context)
    requires
        trap.mode == Mode::Trap,
        !trap.irq_enabled,
    ensures
        sys.mode == Mode::Syscall,
        sys.irq_enabled,
        syscall_irq_invariant(sys),
{
    Context { mode: Mode::Syscall, irq_enabled: true }
}

/// One polling wait iteration (yield_now).  The syscall mask is preserved.
fn wait_poll(sys: Context) -> (next: Context)
    requires
        sys.mode == Mode::Syscall,
        sys.irq_enabled,
    ensures
        next.mode == Mode::Syscall,
        next.irq_enabled,
        next == sys,
{
    Context { mode: sys.mode, irq_enabled: sys.irq_enabled }
}

/// The legacy per-call policy left wait loops with SIE clear after trap entry.
fn legacy_syscall_dispatch(trap: Context) -> (sys: Context)
    requires
        trap.mode == Mode::Trap,
        !trap.irq_enabled,
    ensures
        sys.mode == Mode::Syscall,
        !sys.irq_enabled,
{
    Context { mode: Mode::Syscall, irq_enabled: false }
}

/// The timer interrupt can only be delivered while SIE is set.
fn timer_tick(sys: Context, now: u64) -> (next_now: u64)
    requires
        sys.irq_enabled,
        now < u64::MAX,
    ensures
        next_now == now + 1,
{
    now + 1
}

/// Old wait loop: yielding preserves the cleared mask, so no number of polls
/// can make the timer interrupt deliverable.
fn legacy_wait_poll(sys: Context) -> (next: Context)
    requires
        sys.mode == Mode::Syscall,
        !sys.irq_enabled,
    ensures
        next.mode == Mode::Syscall,
        !next.irq_enabled,
        next == sys,
{
    Context { mode: sys.mode, irq_enabled: sys.irq_enabled }
}

/// One modeled syscall: dispatch enables IRQs, an arbitrary bounded number
/// of polling iterations run with IRQs enabled, then the wrapper masks them
/// before trap exit.
fn handle_ecall_model(trap: Context, polls: u64) -> (exit: Context)
    requires
        trap.mode == Mode::Trap,
        !trap.irq_enabled,
        syscall_irq_invariant(trap),
    ensures
        exit.mode == Mode::Trap,
        !exit.irq_enabled,
        syscall_irq_invariant(exit),
{
    let mut sys = syscall_dispatch(trap);
    let mut i: u64 = 0;
    while i < polls
        invariant
            i <= polls,
            sys.mode == Mode::Syscall,
            sys.irq_enabled,
            syscall_irq_invariant(sys),
        decreases polls - i,
    {
        sys = wait_poll(sys);
        i = i + 1;
    }
    // Trap exit expects IRQs masked because trap_handler may call schedule().
    Context { mode: Mode::Trap, irq_enabled: false }
}

/// Model an arbitrary number of wait-poll iterations.  A poll preserves the
/// saved SIE state, so the key property is invariant under any value of `n`.
pub open spec fn poll_once(sys: Context) -> Context {
    Context { mode: Mode::Syscall, irq_enabled: sys.irq_enabled }
}

pub open spec fn poll_n(sys: Context, n: nat) -> Context
    decreases n,
{
    if n == 0 {
        sys
    } else {
        poll_n(poll_once(sys), (n - 1) as nat)
    }
}

/// `AddressSpace::switch_to` / `sys_execve` critical section: installing a
/// new mm must mask IRQs across the task.mm assignment and the satp switch,
/// then restore the syscall body's enabled mask before returning.
fn switch_to_masked(sys: Context) -> (out: Context)
    requires
        sys.mode == Mode::Syscall,
        !sys.irq_enabled,
    ensures
        out == sys,
{
    Context { mode: sys.mode, irq_enabled: sys.irq_enabled }
}

fn sys_execve_mm_install(sys: Context) -> (out: Context)
    requires
        sys.mode == Mode::Syscall,
        sys.irq_enabled,
    ensures
        out == sys,
        out.mode == Mode::Syscall,
        out.irq_enabled,
{
    let saved = sys.irq_enabled;
    let masked = Context { mode: sys.mode, irq_enabled: false };
    let masked_out = switch_to_masked(masked);
    assert(!masked_out.irq_enabled);
    Context { mode: masked_out.mode, irq_enabled: saved }
}

proof fn lemma_unified_poll_keeps_irq_enabled(sys: Context, polls: nat)
    requires
        sys.mode == Mode::Syscall,
        sys.irq_enabled,
        syscall_irq_invariant(sys),
    ensures
        poll_n(sys, polls).mode == Mode::Syscall,
        poll_n(sys, polls).irq_enabled,
        syscall_irq_invariant(poll_n(sys, polls)),
    decreases polls,
{
    if polls > 0 {
        assert(poll_once(sys) == sys);
        lemma_unified_poll_keeps_irq_enabled(poll_once(sys), (polls - 1) as nat);
    }
}

proof fn lemma_legacy_poll_cannot_tick(sys: Context, polls: nat)
    requires
        sys.mode == Mode::Syscall,
        !sys.irq_enabled,
    ensures
        poll_n(sys, polls).mode == Mode::Syscall,
        !poll_n(sys, polls).irq_enabled,
    decreases polls,
{
    if polls > 0 {
        assert(poll_once(sys) == sys);
        lemma_legacy_poll_cannot_tick(poll_once(sys), (polls - 1) as nat);
    }
}

fn main() {}
}
