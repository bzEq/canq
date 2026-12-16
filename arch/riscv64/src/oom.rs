//! Kernel OOM policy.
//!
//! The allocator's own fallible paths report failures.  Idle/scheduler
//! context first tries the reclaim passes, then kills the largest unprotected
//! user process if free frames remain below the critical reserve.  PID 1 is
//! protected so the init/session process survives a single runaway client.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use canq_kernel_core::oom::{choose_victim, Candidate};

use crate::sync::IrqSpinLock;

/// Keep roughly 32 MiB of frames available for the kernel.
pub const CRITICAL_PAGES: usize = 8 * 1024;
/// One second at the QEMU virt 10 MHz timebase.
const KILL_COOLDOWN: u64 = 10_000_000;

static PENDING: AtomicBool = AtomicBool::new(false);
static LAST_KILL: AtomicU64 = AtomicU64::new(0);
static OOM_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// Record a failed physical allocation so idle context should re-check.
pub fn note_failure() {
    PENDING.store(true, Ordering::Release);
}

fn try_reclaim() {
    crate::slab_kernel::trim();
    crate::vmalloc::reclaim_delayed();
    crate::frames::drain_caches();
}

/// Run the OOM policy from idle context with IRQs enabled.
pub fn poll() {
    let free = crate::frames::stats().0;
    if free >= CRITICAL_PAGES {
        PENDING.store(false, Ordering::Release);
        return;
    }

    try_reclaim();
    let free = crate::frames::stats().0;
    if free >= CRITICAL_PAGES {
        PENDING.store(false, Ordering::Release);
        return;
    }

    let _guard = OOM_LOCK.lock();
    let now = crate::trap::rdtime();
    if now.wrapping_sub(LAST_KILL.load(Ordering::Acquire)) < KILL_COOLDOWN {
        return;
    }

    let mut candidates = [Candidate::EMPTY; crate::sched::MAX_TASKS];
    let n = crate::proc::oom_candidates(&mut candidates[..]);
    let Some(pid) = choose_victim(&candidates[..n]) else {
        return;
    };
    if crate::sched::oom_kill(pid) {
        LAST_KILL.store(now, Ordering::Release);
        PENDING.store(false, Ordering::Release);
        let rss = candidates[..n]
            .iter()
            .find(|candidate| candidate.pid == pid)
            .map_or(0, |candidate| candidate.rss_bytes / 1024);
        crate::println!(
            "[oom] killed pid={} rss={}kB free={} pages",
            pid,
            rss,
            free
        );
    }
}

/// Check the victim policy without perturbing live processes.
pub fn policy_self_test() -> bool {
    let candidates = [
        Candidate {
            pid: 1,
            rss_bytes: 4096,
            protected: true,
        },
        Candidate {
            pid: 7,
            rss_bytes: 1024,
            protected: false,
        },
        Candidate {
            pid: 9,
            rss_bytes: 2048,
            protected: false,
        },
    ];
    let ok = choose_victim(&candidates) == Some(9);
    crate::println!("[oom] policy self-test: {}", if ok { "ok" } else { "FAIL" });
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_prefers_largest_unprotected() {
        let candidates = [
            Candidate {
                pid: 1,
                rss_bytes: 1024,
                protected: true,
            },
            Candidate {
                pid: 2,
                rss_bytes: 64,
                protected: false,
            },
            Candidate {
                pid: 3,
                rss_bytes: 128,
                protected: false,
            },
        ];
        assert_eq!(choose_victim(&candidates), Some(3));
    }
}
