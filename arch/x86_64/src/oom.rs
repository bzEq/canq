//! Kernel OOM policy for the x86 port.
//!
//! The x86 process table supplies RSS candidates; SIGKILL is delivered
//! through the existing process signal path.  PID 1 is protected.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use canq_kernel_core::oom::{choose_victim, Candidate};

use crate::sync::IrqSpinLock;

pub const CRITICAL_PAGES: usize = 8 * 1024;
/// About one second at a typical 3 GHz TSC; the policy is deliberately
/// conservative rather than trying to calibrate the TSC.
const KILL_COOLDOWN_TSC: u64 = 3_000_000_000;

static PENDING: AtomicBool = AtomicBool::new(false);
static LAST_KILL: AtomicU64 = AtomicU64::new(0);
static OOM_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

pub fn note_failure() {
    PENDING.store(true, Ordering::Release);
}

fn try_reclaim() {
    crate::slab_kernel::trim();
    crate::vmalloc::reclaim_delayed();
    crate::frames::drain_caches();
}

pub fn poll() {
    let free = crate::frames::free_frames();
    if free >= CRITICAL_PAGES {
        PENDING.store(false, Ordering::Release);
        return;
    }

    try_reclaim();
    let free = crate::frames::free_frames();
    if free >= CRITICAL_PAGES {
        PENDING.store(false, Ordering::Release);
        return;
    }

    let _guard = OOM_LOCK.lock();
    let now = crate::cpu::rdtsc();
    if now.wrapping_sub(LAST_KILL.load(Ordering::Acquire)) < KILL_COOLDOWN_TSC {
        return;
    }

    let mut candidates = [Candidate::EMPTY; crate::proc::MAX_PROCS];
    let n = crate::proc::oom_candidates(&mut candidates[..]);
    let Some(pid) = choose_victim(&candidates[..n]) else {
        return;
    };
    if crate::proc::oom_kill(pid) {
        LAST_KILL.store(now, Ordering::Release);
        PENDING.store(false, Ordering::Release);
        let rss = candidates[..n]
            .iter()
            .find(|candidate| candidate.pid == pid)
            .map_or(0, |candidate| candidate.rss_bytes / 1024);
        crate::println!("canq-x86: OOM killed pid={pid} rss={rss}kB free={free}");
    }
}
