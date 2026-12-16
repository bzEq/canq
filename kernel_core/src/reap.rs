//! Shared task-reaping predicates.
//!
//! The two schedulers store tasks differently, but the safety rules for
//! returning a kernel stack and task record are the same: a task may be reaped
//! only after its final switch-out and only by the CPU that performed that
//! switch.  Deferred references are freed after every online CPU has passed a
//! scheduling point.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReapFacts {
    pub exited: bool,
    pub on_cpu: bool,
    /// CPU that performed the final switch-out.
    pub last_cpu: u32,
    /// CPU considering the reap.
    pub this_cpu: u32,
    /// The slot still names the same generation that was switched out.
    pub generation_valid: bool,
}

/// A task is reapable once it has exited, is no longer current on any CPU, and
/// the reaping CPU owns the final switch-out.
pub const fn may_reap(facts: ReapFacts) -> bool {
    facts.exited && !facts.on_cpu && facts.last_cpu == facts.this_cpu && facts.generation_valid
}

/// A zero-reference task can be returned to the allocator after its free
/// epoch has been observed by every online CPU.
pub const fn deferred_free_ready(references: u32, free_epoch: u64, min_epoch: u64) -> bool {
    references == 0 && free_epoch != 0 && free_epoch <= min_epoch
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(exited: bool, on_cpu: bool, last_cpu: u32, this_cpu: u32) -> ReapFacts {
        ReapFacts {
            exited,
            on_cpu,
            last_cpu,
            this_cpu,
            generation_valid: true,
        }
    }

    #[test]
    fn reap_needs_exit_and_local_off_cpu() {
        assert!(may_reap(facts(true, false, 2, 2)));
        assert!(!may_reap(facts(false, false, 2, 2)));
        assert!(!may_reap(facts(true, true, 2, 2)));
        assert!(!may_reap(facts(true, false, 1, 2)));
        let mut stale = facts(true, false, 2, 2);
        stale.generation_valid = false;
        assert!(!may_reap(stale));
    }

    #[test]
    fn deferred_free_follows_epochs() {
        assert!(!deferred_free_ready(1, 5, 9));
        assert!(!deferred_free_ready(0, 0, 9));
        assert!(!deferred_free_ready(0, 10, 9));
        assert!(deferred_free_ready(0, 9, 9));
    }
}
