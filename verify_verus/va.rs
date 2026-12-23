// verify_verus/va.rs
//
// Annotated Verus copy of common/src/va.rs.
// canq-source: common/src/va.rs blob=04035a035264d195ff2421cc1a7944c1497c8211
// Source blob (git hash-object): 04035a035264d195ff2421cc1a7944c1497c8211
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/va.rs
// Status: 46 verified, 0 errors (2026-12-21).
//
// Kernel logic is unchanged except at the spots marked [rewrite];
// annotations are what a real integration would have to add.
use vstd::prelude::*;

verus! {

// vstd has no specification for `usize::is_power_of_two` (and the plain
// `usize::is_power_of_two` path does not resolve to the item the call sites
// use).  Assume its exact core definition — `x != 0 && x & (x - 1) == 0` —
// so the allocation guards are transparent to the prover.  This is the
// documented workaround for the gap; see docs/verus-investigation.md §5.
pub assume_specification[usize::is_power_of_two](_0: usize) -> (r: bool)
    ensures r == (_0 != 0 && (_0 & ((_0 - 1) as usize)) == 0);

pub const VA_PAGE: usize = 4096;

/// Power-of-two predicate in the spec domain — the unfolded body of the
/// `is_power_of_two` axiom above.  Method-syntax calls do not resolve to
/// the axiom in spec clauses ("cannot call ... with mode exec"), so
/// specifications state this predicate directly.
pub open spec fn is_pow2(v: usize) -> bool {
    v != 0 && (v & ((v - 1) as usize)) == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaRange {
    pub start: usize,
    pub pages: usize,
}

impl VaRange {
    pub const EMPTY: Self = Self { start: 0, pages: 0 };

    pub fn end(self) -> (r: Option<usize>)
        ensures
            // Full characterization: `end` is `Some` exactly when neither
            // checked operation overflows.  vstd specs `checked_mul` and
            // `checked_add` with complete `returns` clauses, so both
            // directions are provable from the body.
            r.is_some() <==>
                (self.pages as int) * (VA_PAGE as int) <= usize::MAX as int
                    && (self.start as int) + (self.pages as int) * (VA_PAGE as int)
                        <= usize::MAX as int,
            r.is_some() ==>
                r.unwrap() as int == (self.start as int) + (self.pages as int) * (VA_PAGE as int),
    {
        self.start.checked_add(self.pages.checked_mul(VA_PAGE)?)
    }
}

pub struct VaSpace<const BASE: usize, const END: usize, const N: usize> {
    // [rewrite] fields are `pub` in the copy so the specifications below can
    // mention them (Verus: a `pub fn` spec may not touch private fields).
    pub free: [VaRange; N],
    pub free_len: usize,
    pub next: usize,
    pub lost_pages: usize,
}

impl<const BASE: usize, const END: usize, const N: usize> VaSpace<BASE, END, N> {
    /// One free-list entry lies inside the window.
    pub open spec fn in_window(r: VaRange) -> bool {
        BASE as int <= r.start as int
            && (r.start as int) + (r.pages as int) * (VA_PAGE as int) <= END as int
    }

    /// The structural invariant of the allocator, stated explicitly because
    /// Verus has no ambient struct invariants.  The kernel maintains it by
    /// construction (the list starts empty, `add_free_pages` only inserts
    /// in-window ranges, splits re-insert sub-ranges of in-window ranges);
    /// proving preservation through the coalescing paths needs the ghost
    /// list model (Phase 3), so the predicate is a precondition here.
    pub open spec fn space_ok(&self) -> bool {
        self.free_len <= N
            && BASE as int <= self.next as int
            && self.next as int <= END as int
            && forall|k: int| 0 <= k < self.free_len as int ==> Self::in_window(self.free@[k])
    }

    // ------------------------------------------------------------------
    // Free-list structure predicates (Phase 3, ghost-mirror increment).
    //
    // The order-sensitive claims about `add_free_pages` (the exact
    // true/false outcome of a free, and the coalescing it performs) need
    // the list's *order* structure, which `space_ok` does not capture.
    // Rather than a ghost `Seq` field, the structure is stated as
    // predicates over the concrete array and carried as hypotheses on the
    // mutators (and re-established by their preservation clauses), so the
    // kernel's struct layout is untouched.  The kernel maintains all
    // three by construction (empty start, sorted insertion, coalescing on
    // every free, zero-page frees rejected); they are hypotheses here
    // because proving their preservation through the coalescing/shift
    // loops needs the same order structure.
    // ------------------------------------------------------------------

    /// The exact end of a range as an integer.  For an in-window range
    /// this equals `VaRange::end`'s `Some` value (its spec); stated in the
    /// int domain so specifications can compare ends without `Option`
    /// plumbing.
    pub open spec fn end_int(r: VaRange) -> int {
        (r.start as int) + (r.pages as int) * (VA_PAGE as int)
    }

    /// The listed entries `free@[0..free_len]` are sorted by start
    /// (non-decreasing).
    pub open spec fn list_sorted(&self) -> bool {
        forall|i: int, j: int|
            0 <= i < j < self.free_len as int ==> self.free@[i].start <= self.free@[j].start
    }

    /// Pairwise non-overlapping: no earlier entry's end passes a later
    /// entry's start.  Adjacent entries (`end == start`) are allowed — the
    /// kernel coalesces them on every free, but the hypothesis need not
    /// assume that.
    pub open spec fn list_disjoint(&self) -> bool {
        forall|i: int, j: int|
            0 <= i < j < self.free_len as int
                ==> Self::end_int(self.free@[i]) <= (self.free@[j].start as int)
    }

    /// Every listed entry has a non-zero page count.  The kernel maintains
    /// this (a zero-page free is a no-op; `take_range`'s zero-page
    /// remainders are dropped); the merge equivalences below use it to
    /// rule out degenerate zero-length entries.
    pub open spec fn list_nonempty(&self) -> bool {
        forall|k: int| 0 <= k < self.free_len as int ==> self.free@[k].pages != 0
    }

    /// The three structure predicates at once — the hypothesis bundle the
    /// order-sensitive claims below are stated under.
    pub open spec fn list_wellformed(&self) -> bool {
        self.list_sorted() && self.list_disjoint() && self.list_nonempty()
    }

    // ------------------------------------------------------------------
    // Outcome predicates for `add_free_pages`'s true/false result (Phase
    // 3, ghost-mirror increment).  Each negates one of the four `false`
    // exits, stated existentially over the list so the postcondition can
    // be written without the scan's exec locals (`pos`, `prev`, `next`).
    // Under `list_wellformed` these are equivalent to the positional
    // checks the body actually runs (the equivalences are the proof's
    // content).
    // ------------------------------------------------------------------

    /// No listed entry straddles `start` — the prev-overlap exit
    /// (`free[pos-1].end > start`) cannot fire.  An entry straddles `start`
    /// iff `entry.start < start < entry.end`.
    pub open spec fn no_entry_straddles(&self, start: usize) -> bool {
        forall|k: int|
            0 <= k < self.free_len as int
                ==> !((self.free@[k].start as int) < (start as int)
                    && Self::end_int(self.free@[k]) > (start as int))
    }

    /// No listed entry starts strictly inside `[start, start + pages*V)` —
    /// the next-overlap exit (`end > next.start`) cannot fire.  (The merged
    /// end is always `start + pages*V`, coalesced or not.)
    pub open spec fn no_entry_inside(&self, start: usize, pages: usize) -> bool {
        forall|k: int|
            0 <= k < self.free_len as int
                ==> !((start as int) <= (self.free@[k].start as int)
                    && (self.free@[k].start as int)
                        < (start as int) + (pages as int) * (VA_PAGE as int))
    }

    /// The capacity exit can pass: the list is not full, or a coalescing
    /// neighbour exists (some entry ends exactly at `start` — left
    /// coalesce — or starts exactly at `start + pages*V` — right coalesce),
    /// which frees a slot before the `free_len == N` check.
    pub open spec fn coalesce_or_room(&self, start: usize, pages: usize) -> bool {
        self.free_len < N
            || (exists|k: int|
                0 <= k < self.free_len as int
                    && Self::end_int(self.free@[k]) == (start as int))
            || (exists|k: int|
                0 <= k < self.free_len as int
                    && (self.free@[k].start as int)
                        == (start as int) + (pages as int) * (VA_PAGE as int))
    }

    /// The full success condition of `add_free_pages` for `pages > 0`:
    /// in-window, no prev-overlap, no next-overlap, capacity reachable.
    /// `r` is equivalent to this disjoined with the zero-page no-op.
    pub open spec fn free_succeeds(&self, start: usize, pages: usize) -> bool {
        (start as int) >= (BASE as int)
            && (start as int) + (pages as int) * (VA_PAGE as int) <= (END as int)
            && self.no_entry_straddles(start)
            && self.no_entry_inside(start, pages)
            && self.coalesce_or_room(start, pages)
    }



    pub const fn new() -> (r: Self)
        requires
            BASE <= END,
        ensures
            r.free_len == 0,
            r.next == BASE,
            r.lost_pages == 0,
            r.space_ok(),
    {
        Self::new_at(BASE)
    }

    pub const fn new_at(next: usize) -> (r: Self)
        requires
            BASE <= next,
            next <= END,
        ensures
            r.free_len == 0,
            r.next == next,
            r.lost_pages == 0,
            r.space_ok(),
    {
        Self {
            free: [VaRange::EMPTY; N],
            free_len: 0,
            next,
            lost_pages: 0,
        }
    }

    /// [trusted boundary] The accounting identity (bumped + listed + lost vs
    /// window) needs the full list model *and* the disjointness of the bumped
    /// region from the free list, which `space_ok` does not capture; the
    /// metric is also a heuristic (double frees double-count `lost_pages`).
    /// Kept opaque; callers that need a number use the kernel's unit tests.
    #[verifier::external_body]
    pub fn free_pages(&self) -> (r: usize) {
        let mut pages = self.next.saturating_sub(BASE) / VA_PAGE;
        pages = (END - BASE) / VA_PAGE - pages;
        let mut i = 0;
        while i < self.free_len {
            pages += self.free[i].pages;
            i += 1;
        }
        pages.saturating_sub(self.lost_pages)
    }

    pub fn lost_pages(&self) -> (r: usize)
        ensures
            r == self.lost_pages,
    {
        self.lost_pages
    }

    pub fn free_ranges(&self) -> (r: usize)
        ensures
            r == self.free_len,
    {
        self.free_len
    }

    fn add_free_pages(&mut self, start: usize, pages: usize) -> (r: bool)
        requires
            self.space_ok(),
            // The request fits the window mathematically.  Legitimate
            // callers always satisfy this (a freed range lies inside the
            // window).  Under it every wrapping arithmetic below is
            // non-overflowing, so the copy uses plain arithmetic (see the
            // [rewrite] notes) and the list-structure preservation is
            // unconditional.
            pages <= (END as int - BASE as int) / (VA_PAGE as int),
        ensures
            pages == 0 ==> r,
            // A zero-page free is a no-op (early return).
            pages == 0 ==>
                final(self).lost_pages == old(self).lost_pages
                    && final(self).free_len == old(self).free_len
                    && final(self).next == old(self).next,
            // Every `false` return is preceded by `lost_pages += pages`
            // (written `wrapping_add` below; see the rewrite note).
            !r ==> final(self).lost_pages
                == old(self).lost_pages.wrapping_add(pages),
            // Sufficient condition for failure (the first window check):
            // used by the property checks; the full characterization of
            // `false` needs the list contents (Phase 3).
            pages > 0 && start < BASE ==> !r,
            // On success with pages > 0 the *input* range passed the
            // window check (plain arithmetic under the pages bound).
            r && pages > 0 ==>
                start >= BASE
                    && (start as int) + (pages as int) * (VA_PAGE as int) <= END as int,
            // A successful free never loses pages: `lost_pages` is only
            // incremented on the failure paths.
            r ==> final(self).lost_pages == old(self).lost_pages,
            // Empty-list success (the first step of list-content
            // transparency): an in-window request on an empty list is
            // inserted at position 0 and reported successful.  The general
            // coalescing case needs the ghost list model (Phase 3).
            old(self).free_len == 0
                && 0 < N
                && pages > 0
                && start >= BASE
                && (start as int) + (pages as int) * (VA_PAGE as int) <= END as int
                ==> r
                    && final(self).free_len == 1
                    && final(self).free@[0]
                        == (VaRange {
                            start: start,
                            pages: pages,
                        }),
            // Free-outcome characterization (Phase 3, ghost-mirror
            // increment): under the list-structure hypotheses, `r` is
            // equivalent to the success condition `free_succeeds` — the
            // exact true/false outcome of the free.  This is the boolean
            // face of the ghost mirror: the four `false` exits (window,
            // prev-overlap, next-overlap, capacity) are negated
            // existentially in `free_succeeds`, and under `list_wellformed`
            // they are equivalent to the positional checks the body runs
            // (the scan pins `pos` to the first entry with
            // `free@[pos].start >= start`, and sorted + disjoint make the
            // straddling / inside entries unique and positional).
            old(self).list_wellformed()
                && pages > 0
                ==> (r <==> old(self).free_succeeds(start, pages)),
            // List-structure preservation, unconditional under the pages
            // bound above.  This is what unlocks alloc-free-alloc chains:
            // `free` and `alloc` preserve `space_ok`, so consecutive calls
            // discharge each other's preconditions.
            final(self).space_ok(),
            // Capacity is preserved.
            final(self).free_len <= N,
    {
        if pages == 0 {
            return true;
        }
        // [rewrite] `start.checked_add(pages * VA_PAGE).is_none_or(|end| end
        // > END)` as a `match`: `Option::is_none_or` takes a closure and has
        // no Verus specification.
        // [rewrite] the product stays plain (not `wrapping_mul`): under the
        // `pages <= window` bound it cannot overflow — the obligation is
        // discharged from the bound below — and there plain multiplication
        // equals the kernel's release-mode wrapping one.  Keeping it plain
        // keeps the spec in the int domain, where the list-structure proofs
        // live.
        assert((pages as int) * (VA_PAGE as int) <= (END as int) - (BASE as int));
        let bounded = match start.checked_add(pages * VA_PAGE) {
            Some(end) => end <= END,
            None => false,
        };
        if start < BASE || !bounded {
            self.lost_pages = self.lost_pages.wrapping_add(pages);
            return false;
        }
        let mut pos = 0;
        // Loop-head invariants restate the pre-loop facts (`free_len <= N`
        // from the precondition; Verus drops pre-loop facts at the loop
        // head) and pin `start`/`pages` for the success-side postcondition.
        while pos < self.free_len && self.free[pos].start < start
            invariant
                pos <= self.free_len,
                self.free_len <= N,
                self.free_len == old(self).free_len,
                BASE as int <= self.next as int,
                self.next as int <= END as int,
                // The list's in-window property, restated: the loop head
                // drops the precondition, and the merge section after the
                // loop (and `remove_at`'s precondition) need it.
                forall|k: int|
                    0 <= k < self.free_len as int ==> Self::in_window(self.free@[k]),
                // Scan-position facts (Phase 3, ghost-mirror increment):
                // every entry strictly below the cursor starts below
                // `start`, and the list is still the entry-state list (the
                // scan only reads).  Together these pin `pos` to the first
                // index with `free@[pos].start >= start` (or `free_len`),
                // which is what turns the body's positional prev/next checks
                // into the existential outcome predicates.
                forall|k: int| 0 <= k < pos ==> self.free@[k].start < start,
                forall|k: int|
                    0 <= k < self.free_len as int ==> self.free@[k] == old(self).free@[k],
                pages > 0,
                start >= BASE,
                (start as int) + (pages as int) * (VA_PAGE as int) <= END as int,
            decreases self.free_len - pos
        {
            pos += 1;
        }

        if pos > 0 {
            let prev = self.free[pos - 1];
            if let Some(end) = prev.end() {
                if end > start {
                    self.lost_pages = self.lost_pages.wrapping_add(pages);
                    return false;
                }
            }
        }

        let mut new_start = start;
        if pos > 0 {
            if let Some(end) = self.free[pos - 1].end() {
                if end == start {
                    pos -= 1;
                    new_start = self.free[pos].start;
                    self.remove_at(pos);
                }
            }
        }

        // [rewrite] the slack sum and the merged-end product stay plain:
        // under the pages bound, `pages` and the slack are each at most the
        // window and `new_start + new_pages * VA_PAGE <= END`, so none of
        // these overflows (obligations discharged below) and plain
        // arithmetic equals the kernel's release-mode wrapping one.
        assert(((start as int) - (new_start as int)) / (VA_PAGE as int)
            <= (END as int - BASE as int) / (VA_PAGE as int));
        assert((pages as int) + ((start as int - new_start as int) / (VA_PAGE as int))
            <= usize::MAX as int);
        let mut new_pages = pages + (start - new_start) / VA_PAGE;
        if pos < self.free_len {
            let next = self.free[pos];
            assert(new_pages * VA_PAGE <= (END as int) - (new_start as int));
            assert(new_start + new_pages * VA_PAGE <= usize::MAX as int);
            let end = new_start + new_pages * VA_PAGE;
            if end > next.start {
                self.lost_pages = self.lost_pages.wrapping_add(pages);
                return false;
            }
            if end == next.start {
                assert(new_pages + next.pages <= usize::MAX as int);
                new_pages = new_pages + next.pages;
                self.remove_at(pos);
            }
        }

        if self.free_len == N {
            self.lost_pages = self.lost_pages.wrapping_add(pages);
            return false;
        }
        // The whole current list is in-window (from the scan invariant or
        // the last `remove_at`'s preservation, depending on the merge
        // path taken).  The `0 <= k` guard matters: `free@[k]` is only
        // meaningful for in-bounds indices.
        assert(forall|k: int| 0 <= k < self.free_len as int ==> Self::in_window(self.free@[k]));
        let mut i = self.free_len;
        // [rewrite] the loop's first copy is unrolled: loop invariants are
        // checked at the loop head (before any iteration) and cannot
        // express "written in iteration 1", which the post-loop proof needs
        // to tie position `free_len` to its source.  The unrolled copy is
        // exactly the kernel loop's first iteration; semantics unchanged.
        if i > pos {
            self.free[i] = self.free[i - 1];
            i -= 1;
        }
        // `free_len < N` holds here (`free_len != N` from the check above,
        // `free_len <= N` from the precondition) but is dropped at the loop
        // head, so it is restated as an invariant.  The per-position
        // in-window invariants (prefix / region / top) carry the list
        // structure across the right-shift: the mid-shift array is not
        // itself ordered, and position `free_len` only receives its final
        // value through the unrolled copy above.
        while i > pos
            invariant
                pos <= i,
                i <= self.free_len,
                self.free_len < N,
                BASE as int <= self.next as int,
                self.next as int <= END as int,
                pages > 0,
                start >= BASE,
                (start as int) + (pages as int) * (VA_PAGE as int) <= END as int,
                forall|k: int| 0 <= k < pos ==> Self::in_window(self.free@[k]),
                forall|k: int| pos <= k < self.free_len ==> Self::in_window(self.free@[k]),
                pos < self.free_len ==> Self::in_window(self.free@[self.free_len as int]),
                Self::in_window(VaRange {
                    start: new_start,
                    pages: new_pages,
                }),
            decreases i - pos
        {
            self.free[i] = self.free[i - 1];
            i -= 1;
        }
        self.free[pos] = VaRange {
            start: new_start,
            pages: new_pages,
        };
        self.free_len += 1;
        true
    }

    fn remove_at(&mut self, index: usize)
        requires
            index < self.free_len,
            self.space_ok(),
        ensures
            final(self).free_len == old(self).free_len - 1,
            // The remaining entries are the old entries shifted left by
            // one; this relation is what lets callers (`add_free_pages`,
            // `take_range`) compose their own preservation proofs across
            // the call.
            forall|k: int| 0 <= k < index ==> final(self).free@[k] == old(self).free@[k],
            forall|k: int|
                index <= k < final(self).free_len ==>
                    final(self).free@[k] == old(self).free@[k + 1],
            // The list stays structurally sound: the shift only moves old,
            // in-window entries.
            final(self).space_ok(),
            // Verus has no automatic framing for struct fields: a caller
            // that reads `lost_pages`/`next` after this call would
            // otherwise know nothing about them.
            final(self).lost_pages == old(self).lost_pages,
            final(self).next == old(self).next,
    {
        let mut i = index;
        // `i + 1 <= free_len` (int domain) keeps the condition's `i + 1`
        // within bounds: the exec overflow check only sees invariants.
        // The relation invariants describe the array against the entry
        // state: the mid-shift array is not itself ordered (e.g. `[B, B,
        // C]` after a copy), so only these per-position relations plus the
        // old list's in-window property are inductive.
        while i + 1 < self.free_len
            invariant
                index <= i,
                i as int + 1 <= self.free_len as int,
                self.free_len <= N,
                self.free_len == old(self).free_len,
                self.lost_pages == old(self).lost_pages,
                self.next == old(self).next,
                BASE as int <= self.next as int,
                self.next as int <= END as int,
                forall|k: int|
                    0 <= k < old(self).free_len ==>
                        Self::in_window(old(self).free@[k]),
                forall|k: int| 0 <= k < index ==> self.free@[k] == old(self).free@[k],
                forall|k: int| index <= k < i ==> self.free@[k] == old(self).free@[k + 1],
                forall|k: int| i < k < self.free_len ==> self.free@[k] == old(self).free@[k],
            decreases self.free_len - i
        {
            self.free[i] = self.free[i + 1];
            i += 1;
        }
        self.free_len -= 1;
    }

    /// Spec mirror of [`Self::align_up`]'s body (Phase 3, first-fit
    /// transparency).  `align - 1` promotes to `int` in spec mode, so the
    /// mirror routes through `checked_sub`; callers have `align >= 1`,
    /// which is exactly where the two forms coincide (the exec body's
    /// `align - 1` is provably the same value).  The exec function carries
    /// `when_used_as_spec`, and its `ensures` ties the result to this
    /// mirror, so spec clauses can refer to the scan loop's alignment
    /// computation syntactically.
    pub open spec fn align_up_spec(value: usize, align: usize) -> Option<usize> {
        match align.checked_sub(1) {
            Some(m1) =>
                match value.checked_add(m1) {
                    Some(v) => Some(v & !m1),
                    None => None,
                },
            None => None,
        }
    }

    #[verifier::when_used_as_spec(align_up_spec)]
    fn align_up(value: usize, align: usize) -> (r: Option<usize>)
        requires
            align >= 1,
        ensures
            // The result is exactly the spec mirror's (Phase 3): spec
            // clauses (the first-fit predicate below) can then refer to
            // this computation syntactically, and the exec body's `?`
            // exits line up with the mirror's `None` cases.
            r == Self::align_up_spec(value, align),
            // Mask alignment holds for any `align`; combined with the
            // guard's power-of-two check (and concrete aligns in the
            // property checks) this gives full `% align == 0` alignment.
            // The lower bound is stated in the usize domain, the upper
            // bound in the int domain (spec mode promotes `usize + usize`
            // to `int`).
            r.is_some() ==>
                r.unwrap() & ((align - 1) as usize) == 0
                    && value <= r.unwrap()
                    && r.unwrap() as int <= value as int + (align as int) - 1,
            // `None` exactly on overflow of `value + align - 1` (the
            // `checked_add` returns-specification); callers relying on the
            // bump path's success need this to rule out the `?` exit.
            r.is_none() ==> value as int + (align as int) - 1 > usize::MAX as int,
    {
        // [rewrite] `.map(|v| v & !(align - 1))` as a `match`: `Option::map`
        // has no Verus specification.
        //
        // Verus treats bitwise operators as uninterpreted in its default
        // solver mode, so the mask facts below are discharged with
        // `by(bit_vector)` asserts.  The lower bound needs the pure-BV
        // identities plus the checked_add equation chained by the default
        // solver (the bit-vector encoding drops the no-overflow content of
        // an int-domain equation); the upper bound goes through in one
        // bit-vector step because masking only clears bits.
        match value.checked_add(align - 1) {
            Some(v) => {
                assert((v & !((align - 1) as usize)) & ((align - 1) as usize) == 0)
                    by(bit_vector);
                assert((v & !((align - 1) as usize)) == v - (v & ((align - 1) as usize)))
                    by(bit_vector);
                assert((v & ((align - 1) as usize)) <= ((align - 1) as usize))
                    by(bit_vector);
                assert((v & !((align - 1) as usize)) as int
                    <= value as int + (align as int) - 1)
                    by(bit_vector)
                    requires v as int == value as int + (align as int) - 1;
                Some(v & !(align - 1))
            }
            None => None,
        }
    }

    fn take_range(&mut self, index: usize, start: usize, end: usize) -> (r: usize)
        requires
            index < self.free_len,
            self.space_ok(),
            // The caller carves `[start, end)` out of the entry at `index`
            // (alloc's fit check); the remainders re-inserted below must
            // fit the window bound `add_free_pages` needs.
            Self::in_window(self.free@[index as int]),
            self.free@[index as int].start <= start,
            start <= end,
            end as int
                <= (self.free@[index as int].start as int)
                    + (self.free@[index as int].pages as int) * (VA_PAGE as int),
        ensures
            r == start,
            final(self).free_len <= N,
            // The removal and the two re-insertions preserve the list
            // structure: the remainders are sub-ranges of the in-window
            // entry at `index`, so they fit the window bound.
            final(self).space_ok(),
    {
        let range = self.free[index];
        let range_end = range.end().expect("VA range overflow");
        self.remove_at(index);
        if start > range.start {
            self.add_free_pages(range.start, (start - range.start) / VA_PAGE);
        }
        if end < range_end {
            self.add_free_pages(end, (range_end - end) / VA_PAGE);
        }
        start
    }

    /// `alloc`'s scan-loop fit check, mirrored as a pure spec (Phase 3,
    /// first-fit transparency).  It reproduces the loop body's computation
    /// exactly — `size = pages * VA_PAGE`, the aligned start via
    /// [`align_up_spec`], `end = start + size`, fit iff `end <=
    /// range_end` — with every `checked` operation's `Some`-ness part of
    /// the predicate, so "fits" is precisely "the loop body would return
    /// `Some` here".  The `range_end` comparison is stated in the int
    /// domain via the entry's own start/pages (for an in-window entry,
    /// `range.end()` is `Some` and equals that sum, by its spec).
    pub open spec fn alloc_fits(range: VaRange, pages: usize, align: usize) -> bool {
        let size = pages.checked_mul(VA_PAGE);
        let start = Self::align_up_spec(range.start, align);
        size.is_some()
            && start.is_some()
            && start.unwrap().checked_add(size.unwrap()).is_some()
            && (start.unwrap().checked_add(size.unwrap()).unwrap() as int)
                <= (range.start as int) + (range.pages as int) * (VA_PAGE as int)
    }

    /// Allocate `pages` pages at `align` bytes and return the page-aligned
    /// start.
    pub fn alloc(&mut self, pages: usize, align: usize) -> (r: Option<usize>)
        requires
            self.space_ok(),
        ensures
            // No claim on `None` beyond the sufficient conditions below:
            // which request fails and why depends on the list contents
            // (Phase 3).
            pages == 0 ==> r.is_none(),
            align < VA_PAGE ==> r.is_none(),
            (pages as int) * (VA_PAGE as int) > (END as int) - (BASE as int) ==> r.is_none(),
            // Sufficient condition for success on a list-less space: the
            // bump path always fits when the whole request plus the
            // alignment slack stays inside the window.  The guard
            // hypotheses (non-zero pages, power-of-two align at least a
            // page) keep the early-`None` exit from counterexambling it.
            old(self).free_len == 0
                && pages != 0
                && is_pow2(align)
                && align >= VA_PAGE
                && (old(self).next as int) + (align as int) - 1
                    + (pages as int) * (VA_PAGE as int)
                    <= END as int
                ==> r.is_some(),
            // First-fit transparency (Phase 3): when the guard
            // hypotheses hold and some listed entry fits the request —
            // under a comfortable-bounds hypothesis (`align + 2*END <=
            // MAX`) that rules out every `?` exit — the scan returns
            // `Some`: a fitting entry is always reached before the scan
            // can exhaust (the loop invariant refutes the fit of every
            // earlier position) or fall through to the bump path.
            pages != 0
                && is_pow2(align)
                && align >= VA_PAGE
                && align as int + 2 * (END as int) <= usize::MAX as int
                && (exists|i: int|
                    0 <= i < old(self).free_len as int
                        && Self::alloc_fits(old(self).free@[i as int], pages, align))
                ==> r.is_some(),
            // First-fit determinism / exact reuse transparency (Phase 3):
            // under the same hypotheses, the `Some` the scan path returns
            // is pinned — for any index `i` that is the *first* fitting
            // entry (no earlier entry fits), `r == Some(align_up(free@[i]
            // .start))`.  Stated as a `forall` over the (i, s) pair rather
            // than an `exists`: a nested quantifier inside an `exists`
            // body defeats Verus's trigger inference, but the same
            // quantifier in an antecedent position is fine.  Callers
            // supply the first-fit facts (trivial for a single-entry
            // list) to pin the result.  The scan's own invariant
            // (`!alloc_fits` below the cursor) makes the scan's return
            // index the first fitting one, so the body satisfies this.
            pages != 0
                && is_pow2(align)
                && align >= VA_PAGE
                && align as int + 2 * (END as int) <= usize::MAX as int
                && (exists|i: int|
                    0 <= i < old(self).free_len as int
                        && Self::alloc_fits(old(self).free@[i as int], pages, align))
                ==> forall|i: int, s: usize|
                    0 <= i < old(self).free_len as int
                        && Self::alloc_fits(old(self).free@[i as int], pages, align)
                        && (forall|j: int|
                            0 <= j < old(self).free_len as int
                                && Self::alloc_fits(
                                    old(self).free@[j as int], pages, align)
                                ==> i <= j)
                        && Self::align_up_spec(old(self).free@[i as int].start, align)
                            == Some(s)
                    ==> r == Some(s),
            // Soundness of whatever was returned.
            r.is_some() ==>
                r.unwrap() & ((align - 1) as usize) == 0
                    && BASE as int <= r.unwrap() as int
                    && (r.unwrap() as int) + (pages as int) * (VA_PAGE as int)
                        <= END as int,
            // Every path preserves the list structure: the `None` paths
            // run no mutating code, and the mutating paths go through
            // `take_range`/`add_free_pages`, which preserve `space_ok` (the
            // bump remainder fits the window bound).  This is what unlocks
            // alloc-free-alloc chains.
            final(self).space_ok(),
            // A `None` return runs no mutating path, so the whole state is
            // preserved.  (Verus has no automatic framing for struct
            // fields, so the field equalities are stated explicitly.)
            r.is_none() ==> final(self).free_len == old(self).free_len,
            r.is_none() ==> final(self).next == old(self).next,
            r.is_none() ==> final(self).lost_pages == old(self).lost_pages,
            final(self).free_len <= N,
    {
        if pages == 0 || !align.is_power_of_two() || align < VA_PAGE {
            return None;
        }
        let size = pages.checked_mul(VA_PAGE)?;
        let mut i = 0;
        // Loop-head invariants restate `space_ok`'s list facts (Verus drops
        // pre-loop facts at the loop head) and pin the unchanged fields.
        while i < self.free_len
            invariant
                i <= self.free_len,
                self.free_len <= N,
                self.free_len == old(self).free_len,
                forall|k: int| 0 <= k < self.free_len as int ==> Self::in_window(self.free@[k]),
                // `space_ok`'s bump-cursor bounds and the pin on `next`,
                // restated: the loop head drops the precondition, and the
                // `?` exits inside the loop (and the bump path after it)
                // need them — the bump-path postconditions refer to
                // `old(self).next`, which is otherwise disconnected from
                // the live `self.next`.
                BASE as int <= self.next as int,
                self.next as int <= END as int,
                self.next == old(self).next,
                // `lost_pages` is never written by the loop, but the loop
                // head drops the "unwritten since entry" tie, which the
                // `None`-preserves-state postcondition needs.
                self.lost_pages == old(self).lost_pages,
                // `size` is a pre-loop local: its equation with `pages` is
                // dropped at the loop head and must be restated.
                size as int == pages as int * VA_PAGE as int,
                // First-fit transparency: no entry before the cursor fits
                // the request — the loop only advances when its fit check
                // fails, and the check is exactly `alloc_fits` (the body's
                // computation is tied to the mirror by `align_up`'s
                // `r == align_up_spec(...)` ensures).  At loop exhaustion
                // this refutes every entry's fit, contradicting the
                // first-fit postcondition's hypothesis; the `?` exits are
                // excluded by the comfortable-bounds hypothesis.
                forall|j: int|
                    0 <= j < i ==> !Self::alloc_fits(self.free@[j as int], pages, align),
                // The scan reads but never writes the list (the fit path
                // returns through `take_range`), so the array stays the
                // entry-state array: the first-fit hypothesis quantifies
                // over `old(self).free`, the invariant above over
                // `self.free`, and this tie is what connects them at the
                // `?` exits and at loop exhaustion.
                forall|k: int| 0 <= k < N ==> self.free@[k] == old(self).free@[k],
                pages != 0,
                align >= VA_PAGE,
            decreases self.free_len - i
        {
            let range = self.free[i];
            let range_end = range.end()?;
            let start = Self::align_up(range.start, align)?;
            let end = start.checked_add(size)?;
            if end <= range_end {
                // A split needs at most two replacement ranges and we just
                // freed one slot, so this always fits.
                return Some(self.take_range(i, start, end));
            }
            i += 1;
        }

        let old_next = self.next;
        let start = Self::align_up(self.next, align)?;
        let end = start.checked_add(size)?;
        if end > END {
            return None;
        }
        self.next = end;
        if start > old_next {
            self.add_free_pages(old_next, (start - old_next) / VA_PAGE);
        }
        Some(start)
    }

    /// Allocate `data_pages` pages plus one header page directly below an
    /// aligned data pointer.  Returns the header page start.
    pub fn alloc_prefix(&mut self, data_pages: usize, align: usize) -> (r: Option<usize>)
        requires
            self.space_ok(),
        ensures
            data_pages == 0 ==> r.is_none(),
            align < VA_PAGE ==> r.is_none(),
            ((data_pages as int) + 1) * (VA_PAGE as int) > (END as int) - (BASE as int)
                ==> r.is_none(),
            old(self).free_len == 0
                && data_pages != 0
                && is_pow2(align)
                && align >= VA_PAGE
                && (old(self).next as int) + (align as int) - 1
                    + ((data_pages as int) + 1) * (VA_PAGE as int)
                    <= END as int
                ==> r.is_some(),
            // The data page sits `VA_PAGE` above the header and is
            // `align`-aligned; the header itself is only page-aligned.
            // (`wrapping_add` keeps the sum in the usize/bit-vector domain;
            // spec-mode `+` would promote to `int`, which has no `&`.)
            r.is_some() ==>
                r.unwrap().wrapping_add(VA_PAGE) & ((align - 1) as usize) == 0
                    && BASE as int <= r.unwrap() as int
                    && (r.unwrap() as int) + ((data_pages as int) + 1) * (VA_PAGE as int)
                        <= END as int,
            // See `alloc`: every path preserves the list structure, and a
            // `None` return preserves the whole state.
            final(self).space_ok(),
            r.is_none() ==>
                final(self).free_len == old(self).free_len
                    && final(self).next == old(self).next
                    && final(self).lost_pages == old(self).lost_pages,
            final(self).free_len <= N,
    {
        if data_pages == 0 || !align.is_power_of_two() || align < VA_PAGE {
            return None;
        }
        let pages = data_pages.checked_add(1)?;
        let size = pages.checked_mul(VA_PAGE)?;
        let mut i = 0;
        while i < self.free_len
            invariant
                i <= self.free_len,
                self.free_len <= N,
                self.free_len == old(self).free_len,
                forall|k: int| 0 <= k < self.free_len as int ==> Self::in_window(self.free@[k]),
                // See `alloc`: restated `space_ok` bump-cursor bounds, the
                // pin on `next`, and the pre-loop `pages`/`size` equations.
                BASE as int <= self.next as int,
                self.next as int <= END as int,
                self.next == old(self).next,
                self.lost_pages == old(self).lost_pages,
                pages as int == data_pages as int + 1,
                size as int == pages as int * VA_PAGE as int,
                data_pages != 0,
                align >= VA_PAGE,
            decreases self.free_len - i
        {
            let range = self.free[i];
            let range_end = range.end()?;
            let data = Self::align_up(range.start.checked_add(VA_PAGE)?, align)?;
            let header = data.checked_sub(VA_PAGE)?;
            let end = header.checked_add(size)?;
            if header >= range.start && end <= range_end {
                return Some(self.take_range(i, header, end));
            }
            i += 1;
        }

        let old_next = self.next;
        let data = Self::align_up(self.next.checked_add(VA_PAGE)?, align)?;
        let header = data.checked_sub(VA_PAGE)?;
        let end = header.checked_add(size)?;
        if end > END {
            return None;
        }
        self.next = end;
        if header > old_next {
            self.add_free_pages(old_next, (header - old_next) / VA_PAGE);
        }
        Some(header)
    }

    /// Return a range to the free list, coalescing with neighbours.
    pub fn free(&mut self, start: usize, pages: usize) -> (r: bool)
        requires
            self.space_ok(),
            // See `add_free_pages`: the request fits the window.
            pages <= (END as int - BASE as int) / (VA_PAGE as int),
        ensures
            pages == 0 ==> r,
            pages == 0 ==>
                final(self).lost_pages == old(self).lost_pages
                    && final(self).free_len == old(self).free_len
                    && final(self).next == old(self).next,
            pages > 0 && start < BASE ==> !r,
            !r ==> final(self).lost_pages
                == old(self).lost_pages.wrapping_add(pages),
            r && pages > 0 ==>
                start >= BASE
                    && (start as int) + (pages as int) * (VA_PAGE as int) <= END as int,
            // See `add_free_pages`: a successful free never loses pages.
            r ==> final(self).lost_pages == old(self).lost_pages,
            // See `add_free_pages`: empty-list success.
            old(self).free_len == 0
                && 0 < N
                && pages > 0
                && start >= BASE
                && (start as int) + (pages as int) * (VA_PAGE as int) <= END as int
                ==> r
                    && final(self).free_len == 1
                    && final(self).free@[0]
                        == (VaRange {
                            start: start,
                            pages: pages,
                        }),
            // See `add_free_pages`: free-outcome characterization.  `free`
            // is a tail call, so the clause propagates unchanged.
            old(self).list_wellformed()
                && pages > 0
                ==> (r <==> old(self).free_succeeds(start, pages)),
            // See `add_free_pages`: list-structure preservation.
            final(self).space_ok(),
            final(self).free_len <= N,
    {
        self.add_free_pages(start, pages)
    }
}

// ---------------------------------------------------------------------------
// Property checks
//
// Concrete mirrors of the Kani harnesses in verify/src/lib.rs (`va_proofs`)
// and of the kernel unit tests.  Only spec-supported claims are asserted:
// the free-true outcome of `free` on a coalescing list, and the exact
// alloc-then-free-then-alloc chains, need the ghost list model (Phase 3).
// ---------------------------------------------------------------------------

const TBASE: usize = 0x1000_0000;
const TEND: usize = TBASE + 64 * VA_PAGE;
type TestSpace = VaSpace<TBASE, TEND, 8>;

/// Mirrors the Kani harness `allocation_stays_in_window`.
fn alloc_stays_in_window() {
    let mut s = TestSpace::new();
    assert(is_pow2(VA_PAGE)) by(bit_vector);
    let a = s.alloc(4, VA_PAGE);
    assert(a.is_some());
    let start = a.unwrap();
    assert(start & ((VA_PAGE - 1) as usize) == 0);
    assert(start >= TBASE);
    assert(start + 4 * VA_PAGE <= TEND);
}

/// Mirrors the Kani harness `prefix_keeps_data_aligned`.
fn prefix_keeps_data_aligned() {
    let mut s = TestSpace::new();
    assert(is_pow2(65536)) by(bit_vector);
    let header = s.alloc_prefix(2, 65536);
    assert(header.is_some());
    let h = header.unwrap();
    let data = h + VA_PAGE;
    assert(data & ((65536 - 1) as usize) == 0);
    assert(h >= TBASE);
    assert(h + 3 * VA_PAGE <= TEND);
}

/// Mirrors the unit test `rejects_out_of_range_and_zero`.
fn rejects_out_of_range_and_zero() {
    let mut s = TestSpace::new();
    let z = s.alloc(0, VA_PAGE);
    assert(z.is_none());
    let big = s.alloc(257, VA_PAGE);
    assert(big.is_none());
    let bad = s.free(TBASE - VA_PAGE, 1);
    assert(!bad);
    let lp = s.lost_pages();
    assert(lp == 1);
}

/// A zero-page free succeeds and loses nothing.
fn zero_page_free_succeeds() {
    let mut s = TestSpace::new();
    let ok = s.free(TBASE, 0);
    assert(ok);
    let lp = s.lost_pages();
    assert(lp == 0);
}

/// Exercises the alloc-free-alloc chain that `alloc`/`free` preserving
/// `space_ok` unlocks: each call's precondition is discharged by the
/// previous call's preservation, so the whole sequence verifies.  (Proving
/// *what* the second allocation returns — that it reuses the freed range —
/// needs the first-fit / list-contents lemma, Phase 3; here the chain is
/// demonstrated and the second result's soundness asserted conditionally.)
fn alloc_free_alloc_chain() {
    let mut s = TestSpace::new();
    assert(is_pow2(VA_PAGE)) by(bit_vector);
    let a = s.alloc(1, VA_PAGE);
    assert(a.is_some());
    let a_start = a.unwrap();
    assert(a_start >= TBASE);
    assert(a_start + VA_PAGE <= TEND);
    // `free`'s `space_ok` precondition comes from the alloc's preservation;
    // `free`'s own preservation discharges the next alloc's.
    let _freed = s.free(a_start, 1);
    let b = s.alloc(1, VA_PAGE);
    if b.is_some() {
        let b_start = b.unwrap();
        assert(b_start >= TBASE);
        assert(b_start + VA_PAGE <= TEND);
        assert(b_start & ((VA_PAGE - 1) as usize) == 0);
    }
}

/// Freeing into an empty list succeeds, lands the range at position 0
/// (the empty-list content claim) and loses nothing.
fn free_on_empty_list_lands_at_zero() {
    let mut s = TestSpace::new();
    let ok = s.free(TBASE, 1);
    assert(ok);
    let fr = s.free_ranges();
    assert(fr == 1);
    let lp = s.lost_pages();
    assert(lp == 0);
}

/// First-fit + reuse transparency (Phase 3): with the list contents
/// characterized by the empty-free lemma (exactly one entry `{TBASE, 4}`),
/// a 2-page request fits it, so `alloc` returns `Some` — and the content
/// ensures pin the returned address to the listed entry, demonstrating
/// free-then-alloc reuse (the allocation returns the freed range's start,
/// not merely "some address in the window").
fn first_fit_success() {
    let mut s = TestSpace::new();
    assert(is_pow2(VA_PAGE)) by(bit_vector);
    let ok = s.free(TBASE, 4);
    assert(ok);
    // First-fit hypothesis at the call site: the single listed entry
    // `{TBASE, 4}` (empty-free characterization) fits a 2-page request.
    // The alignment mask on the page-aligned `TBASE` is itself — a
    // concrete bit-vector fact in the exact cast structure
    // `align_up_spec` uses.  The checked operations' `Some`-ness and the
    // rest of the fit are int-domain; with the mask known, the default
    // solver reduces the whole predicate.
    assert(((((TBASE + (VA_PAGE - 1)) as usize) & !((VA_PAGE - 1) as usize)) == TBASE))
        by(bit_vector);
    // The aligned start of the page-aligned `TBASE` is `TBASE` itself.
    assert(TestSpace::align_up_spec(TBASE, VA_PAGE) == Some(TBASE));
    assert(TestSpace::alloc_fits(s.free@[0 as int], 2, VA_PAGE));
    let c = s.alloc(2, VA_PAGE);
    // Exact reuse transparency (Phase 3): the first-fit determinism clause
    // pins the returned address to the *first* fitting entry.  Here the
    // list has the single `{TBASE, 4}` entry, so index 0 is trivially the
    // first fitting one and the clause yields `r == Some(align_up(TBASE))
    // == Some(TBASE)` — the allocation reuses the freed range's start, not
    // merely "some address in the window".
    assert(c == Some(TBASE));
    let cs = c.unwrap();
    assert(cs >= TBASE);
    assert(cs + 2 * VA_PAGE <= TEND);
    assert(cs & ((VA_PAGE - 1) as usize) == 0);
}

/// Free-true on a non-empty (coalescing) list (Phase 3, ghost-mirror
/// increment): the kernel's `alloc_and_free_coalesce` free shape — free a
/// range, then free the range directly above it.  The second free's start
/// is exactly the first entry's end, so the free coalesces with that entry
/// and succeeds.  This is the boolean face of the free-outcome
/// characterization: under `list_wellformed` (trivial for the single entry
/// the first free leaves), `free`'s result is equivalent to
/// `free_succeeds`, which holds here — the request is in-window, no entry
/// straddles the second free's start (the first entry ends exactly at it,
/// so `end > start` is false), no entry starts inside it, and the list is
/// not full.  (The coalesced *content* — one `{TBASE, 6}` entry — needs
/// the list-content face of the mirror, future work; here the outcome is
/// what is proved.)
fn free_coalesces_success() {
    let mut s = TestSpace::new();
    let ok1 = s.free(TBASE, 4);
    assert(ok1);
    // After the first free the list is the single entry `{TBASE, 4}`
    // (empty-free characterization), hence well-formed: sorted and
    // disjoint vacuously (no two distinct indices below `free_len`), and
    // non-empty because the entry has 4 pages.
    assert(s.free_len == 1);
    assert(s.free@[0 as int] == VaRange { start: TBASE, pages: 4 });
    assert(s.list_wellformed());
    // The second free coalesces with the entry above and succeeds.
    let ok2 = s.free(TBASE + 4 * VA_PAGE, 2);
    assert(ok2);
}

/// Free-false on overlap (Phase 3, ghost-mirror increment): the
/// biconditional's other face.  Freeing a range that lies *inside* an
/// existing entry — that entry straddles the freed range's start — fails
/// the prev-overlap check, so `free_succeeds` is false and the free
/// returns false, losing the pages.  (The prev-overlap exit is the first
/// `false` return; the scan lands at `free_len` because the single entry
/// starts below the freed range, and `prev.end > start` fires.)
fn free_overlap_fails() {
    let mut s = TestSpace::new();
    let ok1 = s.free(TBASE, 4);
    assert(ok1);
    assert(s.list_wellformed());
    // `[TBASE + 2V, TBASE + 4V)` lies inside the listed `{TBASE, 4}`:
    // that entry straddles the freed start, so the free fails.
    let bad = s.free(TBASE + 2 * VA_PAGE, 2);
    assert(!bad);
    let lp = s.lost_pages();
    assert(lp == 2);
}

}
fn main() {}
