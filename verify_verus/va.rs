// verify_verus/va.rs
//
// Annotated Verus copy of common/src/va.rs.
// canq-source: common/src/va.rs blob=04035a035264d195ff2421cc1a7944c1497c8211
// Source blob (git hash-object): 04035a035264d195ff2421cc1a7944c1497c8211
// Verified with Verus 0.2026.12.13.c2ee748 (vstd 0.0.0-2026-12-13-1030,
// Z3 4.16.0).  Run with:  verus verify_verus/va.rs
// Status: 39 verified, 0 errors (2026-12-20).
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
            self.free_len <= N,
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
            // On success with pages > 0 the *input* range passed the window
            // check.  The sum uses `wrapping_mul` because the check itself
            // wraps (see the rewrite note); for in-window `pages` the
            // wrapped product equals the mathematical one.  (That the
            // coalesced *result* is in-window needs the list model —
            // Phase 3.)
            r && pages > 0 ==>
                start >= BASE
                    && (start as int) + (pages.wrapping_mul(VA_PAGE) as int) <= END as int,
            // Capacity is preserved.
            final(self).free_len <= N,
    {
        if pages == 0 {
            return true;
        }
        // [rewrite] `start.checked_add(pages * VA_PAGE).is_none_or(|end| end
        // > END)` as a `match`: `Option::is_none_or` takes a closure and has
        // no Verus specification.
        // [rewrite] `pages * VA_PAGE` as `wrapping_mul`: exec-mode overflow
        // checks only see loop invariants, and `pages` is unbounded here;
        // the kernel's release build wraps at this point too, so the copy
        // matches release-mode semantics.  (Debug-mode kernels would panic
        // here instead — a documented divergence.)
        let bounded = match start.checked_add(pages.wrapping_mul(VA_PAGE)) {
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
                pages > 0,
                start >= BASE,
                (start as int) + (pages.wrapping_mul(VA_PAGE) as int) <= END as int,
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

        // [rewrite] `pages + ...` as `wrapping_add` and `new_start +
        // new_pages * VA_PAGE` as wrapping arithmetic: same justification
        // as above (unbounded `pages`, release-mode equivalence).
        let mut new_pages = pages.wrapping_add((start - new_start) / VA_PAGE);
        if pos < self.free_len {
            let next = self.free[pos];
            let end = new_start.wrapping_add(new_pages.wrapping_mul(VA_PAGE));
            if end > next.start {
                self.lost_pages = self.lost_pages.wrapping_add(pages);
                return false;
            }
            if end == next.start {
                new_pages = new_pages.wrapping_add(next.pages);
                self.remove_at(pos);
            }
        }

        if self.free_len == N {
            self.lost_pages = self.lost_pages.wrapping_add(pages);
            return false;
        }
        let mut i = self.free_len;
        // `free_len < N` holds here (`free_len != N` from the check above,
        // `free_len <= N` from the precondition) but is dropped at the loop
        // head, so it is restated as an invariant.
        while i > pos
            invariant
                pos <= i,
                i <= self.free_len,
                self.free_len < N,
                pages > 0,
                start >= BASE,
                (start as int) + (pages.wrapping_mul(VA_PAGE) as int) <= END as int,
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
            self.free_len <= N,
        ensures
            final(self).free_len == old(self).free_len - 1,
            final(self).free_len <= N,
            // Verus has no automatic framing for struct fields: a caller
            // that reads `lost_pages`/`next` after this call would otherwise
            // know nothing about them.  (The free-list entries themselves
            // shift; no caller depends on their values across this call.)
            final(self).lost_pages == old(self).lost_pages,
            final(self).next == old(self).next,
    {
        let mut i = index;
        // `i + 1 <= free_len` (int domain) keeps the condition's `i + 1`
        // within bounds: the exec overflow check only sees invariants.
        while i + 1 < self.free_len
            invariant
                index <= i,
                i as int + 1 <= self.free_len as int,
                self.free_len <= N,
                self.free_len == old(self).free_len,
            decreases self.free_len - i
        {
            self.free[i] = self.free[i + 1];
            i += 1;
        }
        self.free_len -= 1;
    }

    fn align_up(value: usize, align: usize) -> (r: Option<usize>)
        requires
            align >= 1,
        ensures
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
            self.free_len <= N,
            Self::in_window(self.free@[index as int]),
        ensures
            r == start,
            final(self).free_len <= N,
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
            // Soundness of whatever was returned.
            r.is_some() ==>
                r.unwrap() & ((align - 1) as usize) == 0
                    && BASE as int <= r.unwrap() as int
                    && (r.unwrap() as int) + (pages as int) * (VA_PAGE as int)
                        <= END as int,
            // A `None` return runs no mutating path, so the whole state is
            // preserved.  (Verus has no automatic framing for struct
            // fields, so the field equalities are stated explicitly; the
            // free-list entries beyond `space_ok`'s in-window property are
            // not needed by any caller.)
            r.is_none() ==> final(self).space_ok(),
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
            // See `alloc`: a `None` return preserves the whole state.
            r.is_none() ==>
                final(self).space_ok()
                    && final(self).free_len == old(self).free_len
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
            self.free_len <= N,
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
                    && (start as int) + (pages.wrapping_mul(VA_PAGE) as int) <= END as int,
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

}
fn main() {}
