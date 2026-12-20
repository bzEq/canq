// verify_verus/oom.rs
//
// Annotated Verus copy of kernel_core/src/oom.rs.
// canq-source: kernel_core/src/oom.rs blob=934f8881eabb21c52af767d10794afc1b7a5bc32
// Source blob (git hash-object): 934f8881eabb21c52af767d10794afc1b7a5bc32
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/oom.rs
// Status: 12 verified, 0 errors (2026-12-20).
//
// The kernel logic is unchanged except at the two spots marked [rewrite];
// `verus!` code does not compile under plain rustc, so this file is a copy.
// check-drift.sh flags source changes; annotations must be kept in sync.

use vstd::prelude::*;

verus! {

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub pid: u32,
    pub rss_bytes: u64,
    pub protected: bool,
}

impl Candidate {
    pub const EMPTY: Self = Self {
        pid: 0,
        rss_bytes: 0,
        protected: true,
    };
}

/// The kernel's replacement rule as a spec relation: `dominates(a, b)`
/// means candidate `a` should replace `b` as the current best.  On
/// candidates with distinct pids this is a strict total order
/// (largest RSS first, ties to the higher pid).
pub open spec fn dominates(a: Candidate, b: Candidate) -> (r: bool)
{
    a.rss_bytes > b.rss_bytes
        || (a.rss_bytes == b.rss_bytes && a.pid > b.pid)
}

/// Pick the largest unprotected process.  Returns `None` when every
/// candidate is protected or the list is empty.
pub fn choose_victim(candidates: &[Candidate]) -> (res: Option<u32>)
    ensures
        // Soundness: the returned pid names an unprotected candidate that
        // no other unprotected candidate dominates.
        match res {
            Some(pid) =>
                exists|i: int|
                    0 <= i < candidates.view().len()
                    && !candidates.view()[i].protected
                    && candidates.view()[i].pid == pid
                    && forall|j: int|
                        0 <= j < candidates.view().len()
                        && !candidates.view()[j].protected
                        && j != i
                        ==> !dominates(candidates.view()[j], candidates.view()[i]),
            None =>
                forall|i: int|
                    0 <= i < candidates.view().len()
                    ==> candidates.view()[i].protected,
        },
        // Completeness: some unprotected candidate always yields a victim.
        (exists|i: int| 0 <= i < candidates.view().len() && !candidates.view()[i].protected)
            ==> res.is_some(),
{
    let mut best: Option<Candidate> = None;
    let mut i: usize = 0;
    // [rewrite] `for &candidate in candidates` becomes an indexed `while`:
    // Verus needs an explicit loop invariant, which slice `for` iteration
    // does not expose.
    //
    // The invariant states that `best` is the lexicographic maximum
    // (rss_bytes, then pid) among the unprotected candidates seen so far.
    // It is deliberately phrased on the raw fields rather than on
    // `dominates`, so preservation is linear arithmetic for the solver.
    while i < candidates.len()
        invariant
            i <= candidates.len(),
            match best {
                None =>
                    forall|j: int|
                        0 <= j < i as int
                        && !candidates.view()[j].protected
                        ==> false,
                Some(b) =>
                    exists|i0: int|
                        0 <= i0 < i as int
                        && candidates.view()[i0] == b
                        && !b.protected
                        && forall|j: int|
                            0 <= j < i as int
                            && !candidates.view()[j].protected
                            ==> b.rss_bytes > candidates.view()[j].rss_bytes
                                || (b.rss_bytes == candidates.view()[j].rss_bytes
                                    && b.pid >= candidates.view()[j].pid),
            },
        decreases candidates.len() - i
    {
        let candidate = candidates[i];
        if !candidate.protected {
            let replace = match best {
                None => true,
                Some(current) => {
                    candidate.rss_bytes > current.rss_bytes
                        || (candidate.rss_bytes == current.rss_bytes && candidate.pid > current.pid)
                }
            };
            if replace {
                best = Some(candidate);
            }
        }
        i += 1;
    }
    // [rewrite] `best.map(|candidate| candidate.pid)`: `Option::map` has no
    // Verus specification yet (same class of gap as `Option::map_or`).
    match best {
        Some(candidate) => Some(candidate.pid),
        None => None,
    }
}

} // verus!

verus! {
// ---------------------------------------------------------------------------
// Property checks mirroring the existing Kani harnesses and unit tests
// (verify/src/lib.rs `victim_is_unprotected_and_largest`, oom.rs tests).
// ---------------------------------------------------------------------------

/// Ties go to the higher pid.
fn tie_goes_to_higher_pid() {
    let a = Candidate { pid: 3, rss_bytes: 10, protected: false };
    let b = Candidate { pid: 7, rss_bytes: 10, protected: false };
    let candidates = [a, b];
    let r = choose_victim(&candidates);
    assert(r == Some(7));
}

/// A protected candidate never wins, even when it is the largest
/// (the kernel protects PID 1).
fn protected_never_wins() {
    let candidates = [
        Candidate { pid: 1, rss_bytes: 900, protected: true },
        Candidate { pid: 7, rss_bytes: 100, protected: false },
        Candidate { pid: 9, rss_bytes: 300, protected: false },
    ];
    let r = choose_victim(&candidates);
    assert(r == Some(9));
}

/// The largest unprotected candidate wins outright.
fn largest_unprotected_wins() {
    let candidates = [
        Candidate { pid: 4, rss_bytes: 100, protected: false },
        Candidate { pid: 5, rss_bytes: 400, protected: false },
        Candidate { pid: 1, rss_bytes: 999, protected: true },
    ];
    let r = choose_victim(&candidates);
    assert(r == Some(5));
}

/// All protected -> None.
fn all_protected_is_none() {
    let candidates = [
        Candidate { pid: 1, rss_bytes: 999, protected: true },
        Candidate { pid: 2, rss_bytes: 5, protected: true },
    ];
    let r = choose_victim(&candidates);
    assert(r == None);
}

/// Empty list -> None.
fn empty_is_none() {
    let candidates: [Candidate; 0] = [];
    let r = choose_victim(&candidates);
    assert(r == None);
}

} // verus! (property checks)

fn main() {}
