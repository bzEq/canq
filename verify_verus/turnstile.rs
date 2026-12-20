// verify_verus/turnstile.rs
//
// Annotated Verus copy of kernel_core/src/turnstile.rs (the body of
// `WaiterOrder` is inlined from kernel_core/src/futex.rs).
// canq-source: kernel_core/src/turnstile.rs blob=925a189c0f414976bf9c51fb5214125dcca78104
// canq-source: kernel_core/src/futex.rs blob=d84e2ce7d9906441db6f70e5b342b25ece936e75
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/turnstile.rs
//
// Kernel logic is unchanged except at the spots marked [rewrite]; the
// `WaiterOps` trait methods are bodyless here: the implementations live in
// the arch crates (out of scope), so the trait boundary is a trusted
// assumption layer.  `Turnstile` fields are `pub` so specifications can
// reference them (Verus visibility rule).  The property section at the
// bottom adds a deterministic `MockOps` (single-element list semantics)
// and executable checks mirroring the kernel unit tests; it is not kernel
// source.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Inlined from kernel_core/src/futex.rs (WaiterOrder is turnstile's only
// external dependency).
// ---------------------------------------------------------------------------

/// Ordering key for a PI waiter: higher effective priority first, FIFO on
/// equal priority.  `ticket` is a monotonically increasing sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaiterOrder {
    pub prio: u8,
    pub ticket: u64,
}

impl WaiterOrder {
    #[inline]
    pub const fn new(prio: u8, ticket: u64) -> (r: Self)
        ensures
            r.prio == prio,
            r.ticket == ticket,
    {
        Self { prio, ticket }
    }

    /// True when `self` should be handed the futex before `other`.
    #[inline]
    pub fn before(&self, other: &Self) -> (r: bool)
        ensures
            r == (self.prio > other.prio
                || (self.prio == other.prio && self.ticket < other.ticket)),
    {
        self.prio > other.prio || (self.prio == other.prio && self.ticket < other.ticket)
    }
}

// ---------------------------------------------------------------------------
// Trusted trait boundary.  The arch implementations (riscv64 sync.rs,
// x86_64 turnstile.rs) touch the task table under the kernel's turnstile/PI
// lock; their read-after-write behaviour on the intrusive link is the
// intended contract, but modelling it needs a ghost list state (Phase 3),
// so for now the methods are uninterpreted: verified code may assume the
// declared signatures and nothing more.
// ---------------------------------------------------------------------------

/// Task-table operations needed by a turnstile.
pub trait WaiterOps {
    /// Opaque waiter handle (a task slot, generation-tagged reference, or
    /// architecture pointer).
    type Handle: Copy + Eq;

    fn next(handle: Self::Handle) -> (r: Option<Self::Handle>);
    fn set_next(handle: Self::Handle, next: Option<Self::Handle>);
    /// Record which turnstile the waiter is blocked on.  The identity is
    /// erased to a plain integer — the turnstile's address as `usize` — so
    /// the common code stays independent of the architecture's turnstile
    /// type.  `0` is the "not blocked" sentinel; no Canq turnstile is ever
    /// mapped at address 0.
    fn set_waiting(handle: Self::Handle, waiting: usize);
    fn priority(handle: Self::Handle) -> (r: u8);
    fn ticket(handle: Self::Handle) -> (r: u64);
}

/// Turnstile state.  `Orders` supplies the task-table accessors.
pub struct Turnstile<Orders: WaiterOps> {
    pub owner: Option<Orders::Handle>,
    pub head: Option<Orders::Handle>,
    pub count: usize,
}

impl<Orders: WaiterOps> Turnstile<Orders> {
    pub const fn new() -> (r: Self)
        ensures
            r.owner.is_none(),
            r.head.is_none(),
            r.count == 0,
    {
        Self {
            owner: None,
            head: None,
            count: 0,
        }
    }

    pub fn owner(&self) -> (r: Option<Orders::Handle>)
        ensures
            r == self.owner,
    {
        self.owner
    }

    pub fn set_owner(&mut self, owner: Option<Orders::Handle>)
        ensures
            final(self).owner == owner,
    {
        self.owner = owner;
    }

    pub fn count(&self) -> (r: usize)
        ensures
            r == self.count,
    {
        self.count
    }

    pub fn contains(&self, handle: Orders::Handle) -> (r: bool)
        requires
            self.count < usize::MAX,
        ensures
            self.head.is_none() ==> !r,
        // NOTE: when the walk finds `handle` at non-head positions depends
        // on the arch-side list contents (uninterpreted `next`); only the
        // empty-list outcome is characterized here (the positive case needs
        // the ghost list model, Phase 3).
    {
        let mut cursor = self.head;
        let mut steps = 0usize;
        // Verus over-approximates the loop-head state: pre-loop facts
        // (including `cursor == self.head`) are dropped unless restated as
        // invariants.  These two capture "the first iteration starts at the
        // head" and "an empty list never iterates".
        while let Some(current) = cursor
            invariant
                steps == 0 ==> cursor == self.head,
                self.head.is_none() ==> steps == 0,
            decreases self.count - steps
        {
            if current == handle {
                return true;
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        false
    }

    /// Push a waiter and record `waiting` in the task's blocked-on field.
    /// The caller assigns its FIFO ticket first.
    pub fn enqueue_at(&mut self, handle: Orders::Handle, waiting: usize)
        requires
            self.count < usize::MAX,
        ensures
            final(self).head == Some(handle),
            final(self).count == old(self).count + 1,
    {
        Orders::set_next(handle, self.head);
        Orders::set_waiting(handle, waiting);
        self.head = Some(handle);
        self.count += 1;
    }

    /// Push a waiter whose blocked-on pointer is this turnstile.
    // [trusted boundary] Verus cannot currently derive a pointer/address
    // from a reference (all forms fail: `as` cast, implicit coercion,
    // `addr_of!` — "does not support raw borrows"), so the identity
    // computation `self as *const Self as usize` is unverifiable as-is.
    // The two-line wrapper is trusted here; its bookkeeping contract is
    // still declared and used by callers.  See docs/verus-investigation.md.
    #[verifier::external_body]
    pub fn enqueue(&mut self, handle: Orders::Handle)
        requires
            self.count < usize::MAX,
        ensures
            final(self).head == Some(handle),
            final(self).count == old(self).count + 1,
    {
        let waiting = self as *const Self as usize;
        self.enqueue_at(handle, waiting);
    }

    /// Remove one waiter.  Returns true when it was queued.
    pub fn remove(&mut self, handle: Orders::Handle) -> (r: bool)
        requires
            self.count < usize::MAX,
        ensures
            old(self).head.is_none() ==> !r,
            r ==> final(self).count == old(self).count.saturating_sub(1),
            !r ==> final(self).count == old(self).count,
        // NOTE: which walk path is taken depends on the arch-side list
        // contents (uninterpreted `next`); only the empty-list outcome and
        // the count bookkeeping are characterized here.
    {
        let mut previous = None;
        let mut cursor = self.head;
        let mut steps = 0usize;
        // Loop-head invariants; see `contains`.  The last two re-pin the
        // pre-call state: `remove` takes `&mut self`, and Verus drops
        // pre-loop facts (including the `old(self)` ties) at the loop head.
        while let Some(current) = cursor
            invariant
                steps == 0 ==> cursor == self.head,
                self.head.is_none() ==> steps == 0,
                self.head == old(self).head,
                self.count == old(self).count,
            decreases self.count - steps
        {
            if current == handle {
                let next = Orders::next(current);
                if let Some(previous) = previous {
                    Orders::set_next(previous, next);
                } else {
                    self.head = next;
                }
                Orders::set_next(handle, None);
                Orders::set_waiting(handle, 0);
                self.count = self.count.saturating_sub(1);
                return true;
            }
            if steps >= self.count {
                break;
            }
            previous = cursor;
            cursor = Orders::next(current);
            steps += 1;
        }
        false
    }

    /// Drop every waiter without touching user memory.
    pub fn reset(&mut self)
        ensures
            final(self).owner.is_none(),
            final(self).head.is_none(),
            final(self).count == 0,
    {
        let mut cursor = self.head;
        let mut steps = 0usize;
        while let Some(current) = cursor
            decreases self.count - steps
        {
            let next = Orders::next(current);
            Orders::set_next(current, None);
            Orders::set_waiting(current, 0);
            if steps >= self.count {
                break;
            }
            cursor = next;
            steps += 1;
        }
        self.owner = None;
        self.head = None;
        self.count = 0;
    }

    /// Highest effective priority waiter, FIFO on equal priority.
    pub fn best(&self) -> (r: Option<Orders::Handle>)
        requires
            self.count < usize::MAX,
        ensures
            self.head.is_none() ==> r.is_none(),
        // NOTE: the winning handle depends on arch-side priorities/tickets
        // and list contents (ghost list model, Phase 3).
    {
        let mut cursor = self.head;
        let mut best: Option<(Orders::Handle, WaiterOrder)> = None;
        let mut steps = 0usize;
        // Loop-head invariants; see `contains`.  The third invariant pins
        // the accumulator: the function return reads `best`, and Verus
        // drops pre-loop bindings at the loop head.  At the natural exit
        // it pins `best` to its initial value (what the empty-list
        // postcondition needs).  At the `steps >= count` break with
        // steps == 0 the first iteration already ran, which forces head
        // to be Some, so the second disjunct covers that degenerate case.
        while let Some(current) = cursor
            invariant
                steps == 0 ==> cursor == self.head,
                self.head.is_none() ==> steps == 0,
                steps == 0 ==> best.is_none() || self.head.is_some(),
            decreases self.count - steps
        {
            let order = WaiterOrder::new(Orders::priority(current), Orders::ticket(current));
            // [rewrite] `best.as_ref().map_or(true, |(_, best_order)|
            // order.before(best_order))`: `Option::map_or` has no Verus
            // specification.
            let replace = match best {
                None => true,
                Some(entry) => order.before(&entry.1),
            };
            if replace {
                best = Some((current, order));
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        // [rewrite] `best.map(|(handle, _)| handle)`: `Option::map` has no
        // Verus specification.
        match best {
            Some((handle, _)) => Some(handle),
            None => None,
        }
    }

    /// Highest effective priority currently queued.
    pub fn max_priority(&self) -> (r: u8)
        requires
            self.count < usize::MAX,
        ensures
            self.head.is_none() ==> r == 0,
    {
        let mut cursor = self.head;
        let mut best = 0u8;
        let mut steps = 0usize;
        // Loop-head invariants; see `contains` (and `best` for the third).
        while let Some(current) = cursor
            invariant
                steps == 0 ==> cursor == self.head,
                self.head.is_none() ==> steps == 0,
                steps == 0 ==> best == 0 || self.head.is_some(),
            decreases self.count - steps
        {
            let prio = Orders::priority(current);
            if prio > best {
                best = prio;
            }
            if steps >= self.count {
                break;
            }
            cursor = Orders::next(current);
            steps += 1;
        }
        best
    }
}

impl<Orders: WaiterOps> Clone for Turnstile<Orders> {
    fn clone(&self) -> (r: Self)
        ensures
            r.owner == self.owner,
            r.head == self.head,
            r.count == self.count,
    {
        Self {
            owner: self.owner,
            head: self.head,
            count: self.count,
        }
    }
}

impl<Orders: WaiterOps> Copy for Turnstile<Orders> {}

impl<Orders: WaiterOps> Default for Turnstile<Orders> {
    fn default() -> (r: Self)
        ensures
            r.owner.is_none(),
            r.head.is_none(),
            r.count == 0,
    {
        Self::new()
    }
}

} // verus!

verus! {
// ---------------------------------------------------------------------------
// Property checks mirroring the kernel unit tests in turnstile.rs
// (orders_by_priority_then_ticket, remove_and_reset_clear_links,
// owner_round_trip).  `MockOps` gives the intrusive list deterministic
// single-element semantics (next == None), which is all these checks need.
// This mock is proof support, not kernel source.
// ---------------------------------------------------------------------------

struct MockOps;

impl WaiterOps for MockOps {
    type Handle = u8;

    fn next(_handle: u8) -> (r: Option<u8>) {
        None
    }

    fn set_next(_handle: u8, _next: Option<u8>) {}

    fn set_waiting(_handle: u8, _waiting: usize) {}

    fn priority(_handle: u8) -> (r: u8) {
        0
    }

    fn ticket(_handle: u8) -> (r: u64) {
        0
    }
}

/// Mirrors `owner_round_trip`.
fn owner_round_trip() {
    let mut t = Turnstile::<MockOps>::new();
    let o = t.owner();
    assert(o == None);
    t.set_owner(Some(3));
    let o = t.owner();
    assert(o == Some(3));
    t.set_owner(None);
    let o = t.owner();
    assert(o == None);
}

/// Mirrors the enqueue/count bookkeeping part of
/// `orders_by_priority_then_ticket`.  (`contains`' positive case needs the
/// ghost list model — Phase 3 — so only counts are checked here.)
fn enqueue_updates_bookkeeping() {
    let mut t = Turnstile::<MockOps>::new();
    let c = t.count();
    assert(c == 0);
    t.enqueue_at(1, 0x1000);
    let c = t.count();
    assert(c == 1);
    t.enqueue_at(2, 0);
    let c = t.count();
    assert(c == 2);
}

/// `enqueue` goes through the pointer-to-usize identity cast.
fn enqueue_cast_path() {
    let mut t = Turnstile::<MockOps>::new();
    t.enqueue(7);
    let c = t.count();
    assert(c == 1);
}

/// Mirrors the deterministic parts of `remove_and_reset_clear_links`:
/// removing from an empty turnstile fails, and `reset` clears all state.
/// (Removing from a non-empty list depends on the arch-side walk — ghost
/// list model, Phase 3.)
fn remove_and_reset() {
    let mut t = Turnstile::<MockOps>::new();
    let r0 = t.remove(5);
    assert(!r0);
    t.enqueue_at(1, 0);
    t.enqueue_at(3, 0);
    t.reset();
    let c = t.count();
    assert(c == 0);
    let h = t.contains(1);
    assert(!h);
}

/// Empty-list outcomes for the walk-based readers.
fn empty_walks() {
    let t = Turnstile::<MockOps>::new();
    let b = t.best();
    assert(b == None);
    let m = t.max_priority();
    assert(m == 0);
    let c = t.contains(5);
    assert(!c);
}

/// `WaiterOrder::before` ordering semantics (mirrors the futex.rs unit
/// tests' intent: higher priority first, FIFO on equal priority).
fn order_semantics() {
    let low = WaiterOrder::new(8, 1);
    let high = WaiterOrder::new(24, 9);
    let b1 = low.before(&high);
    assert(!b1);
    let b2 = high.before(&low);
    assert(b2);
    let early = WaiterOrder::new(24, 8);
    let late = WaiterOrder::new(24, 10);
    let b3 = early.before(&late);
    assert(b3);
    let b4 = late.before(&early);
    assert(!b4);
}

} // verus! (property checks)

fn main() {}
