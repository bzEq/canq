// verify_verus/reap.rs
//
// Annotated Verus copy of kernel_core/src/reap.rs.
// canq-source: kernel_core/src/reap.rs blob=cc72be4233af19cfa2b4441ec1b5c470d78e7547
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/reap.rs
//
// The kernel logic is byte-for-byte unchanged (tests stripped); the
// specifications below are the verification additions.
// Status: 10 verified, 0 errors (2026-12-20).

use vstd::prelude::*;

verus! {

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

/// Spec mirror of `may_reap`, usable in `requires`/`ensures` clauses
/// (exec functions cannot be called from spec context).
pub open spec fn may_reap_spec(facts: ReapFacts) -> (r: bool)
{
    facts.exited
        && !facts.on_cpu
        && facts.last_cpu == facts.this_cpu
        && facts.generation_valid
}

/// A task is reapable once it has exited, is no longer current on any CPU, and
/// the reaping CPU owns the final switch-out.
#[verifier::when_used_as_spec(may_reap_spec)]
pub const fn may_reap(facts: ReapFacts) -> (r: bool)
    ensures
        r == may_reap_spec(facts),
{
    facts.exited && !facts.on_cpu && facts.last_cpu == facts.this_cpu && facts.generation_valid
}

/// Spec mirror of `deferred_free_ready`.
pub open spec fn deferred_free_ready_spec(
    references: u32,
    free_epoch: u64,
    min_epoch: u64,
) -> (r: bool)
{
    references == 0 && free_epoch != 0 && free_epoch <= min_epoch
}

/// A zero-reference task can be returned to the allocator after its free
/// epoch has been observed by every online CPU.
#[verifier::when_used_as_spec(deferred_free_ready_spec)]
pub const fn deferred_free_ready(
    references: u32,
    free_epoch: u64,
    min_epoch: u64,
) -> (r: bool)
    ensures
        r == deferred_free_ready_spec(references, free_epoch, min_epoch),
{
    references == 0 && free_epoch != 0 && free_epoch <= min_epoch
}

} // verus!

verus! {
// ---------------------------------------------------------------------------
// Property checks mirroring the Kani harnesses (verify/src/lib.rs
// `reap_requires_exit_and_local_switch`, `deferred_free_needs_zero_refs_and_
// elapsed_epoch`) and the kernel unit tests in reap.rs.
// ---------------------------------------------------------------------------

/// Mirrors the unit test `reap_needs_exit_and_local_off_cpu`.
fn reap_needs_exit_and_local_off_cpu() {
    let ok = ReapFacts {
        exited: true,
        on_cpu: false,
        last_cpu: 2,
        this_cpu: 2,
        generation_valid: true,
    };
    let r = may_reap(ok);
    assert(r);

    let not_exited = ReapFacts {
        exited: false,
        on_cpu: ok.on_cpu,
        last_cpu: ok.last_cpu,
        this_cpu: ok.this_cpu,
        generation_valid: ok.generation_valid,
    };
    let r = may_reap(not_exited);
    assert(!r);

    let on_cpu = ReapFacts {
        exited: ok.exited,
        on_cpu: true,
        last_cpu: ok.last_cpu,
        this_cpu: ok.this_cpu,
        generation_valid: ok.generation_valid,
    };
    let r = may_reap(on_cpu);
    assert(!r);

    let remote = ReapFacts {
        exited: ok.exited,
        on_cpu: ok.on_cpu,
        last_cpu: 1,
        this_cpu: 2,
        generation_valid: ok.generation_valid,
    };
    let r = may_reap(remote);
    assert(!r);

    let stale = ReapFacts {
        exited: ok.exited,
        on_cpu: ok.on_cpu,
        last_cpu: ok.last_cpu,
        this_cpu: ok.this_cpu,
        generation_valid: false,
    };
    let r = may_reap(stale);
    assert(!r);
}

/// Mirrors the unit test `deferred_free_follows_epochs`.
fn deferred_free_follows_epochs() {
    let r = deferred_free_ready(1, 5, 9);
    assert(!r);
    let r = deferred_free_ready(0, 0, 9);
    assert(!r);
    let r = deferred_free_ready(0, 10, 9);
    assert(!r);
    let r = deferred_free_ready(0, 9, 9);
    assert(r);
}

/// Symbolic form of the Kani harness `reap_requires_exit_and_local_switch`:
/// the exact specification above already implies the harness for every
/// caller; this spells the implication out.
proof fn reap_implies_conjuncts(
    exited: bool,
    on_cpu: bool,
    last_cpu: u32,
    this_cpu: u32,
    generation_valid: bool,
)
    requires
        may_reap_spec(ReapFacts {
            exited,
            on_cpu,
            last_cpu,
            this_cpu,
            generation_valid,
        }),
    ensures
        exited && !on_cpu && last_cpu == this_cpu && generation_valid,
{
}

/// Symbolic form of `deferred_free_needs_zero_refs_and_elapsed_epoch`.
proof fn deferred_free_implies_zero_refs_and_epoch(
    references: u32,
    free_epoch: u64,
    min_epoch: u64,
)
    requires
        deferred_free_ready_spec(references, free_epoch, min_epoch),
    ensures
        references == 0 && free_epoch != 0 && free_epoch <= min_epoch,
{
}

} // verus! (property checks)

fn main() {}
