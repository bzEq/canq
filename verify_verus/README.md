# verify_verus — Verus proofs for kernel policy

Deductive verification (`requires`/`ensures` plus machine-checked proofs)
of annotated copies of kernel sources, using
[Verus](https://github.com/verus-lang/verus).  This complements the
bounded Kani models in `verify/`: Verus proves functional correctness for
*all* inputs, while Kani stays the cheap bounded safety net.  See
`docs/verus-investigation.md` for the feasibility study behind this
directory.

## Why annotated copies?

`verus!`-macro code does not compile under plain rustc (confirmed
2026-12-20: `error: cannot find macro 'verus' in this scope`), so kernel
sources cannot carry Verus annotations in place without breaking the
kernel build.  Each proof file here is a copy of one kernel source file
plus specifications and proofs.  Every copy records its source blob:

```text
// canq-source: <path> blob=<git hash-object>
```

`./check-drift.sh` re-hashes the live sources and fails when a copy has
drifted.  When the kernel source changes, update the annotations and the
recorded blob in the same change.

## Status

| File | Kernel source | Result (Verus 0.2026.12.13) |
| --- | --- | --- |
| `oom.rs` | `kernel_core/src/oom.rs` | 12 verified, 0 errors |
| `reap.rs` | `kernel_core/src/reap.rs` | 10 verified, 0 errors |
| `frame_alloc.rs` | `common/src/frame_alloc.rs` | 35 verified, 0 errors |
| `turnstile.rs` | `kernel_core/src/turnstile.rs` | 34 verified, 0 errors |
| `va.rs` | `common/src/va.rs` | 42 verified, 0 errors |

All five files are part of the `make verus` gate (`run.sh`).

## Rewrites and trusted boundaries in the copies

The kernel logic is otherwise byte-for-byte identical; the following
deviations are marked `[rewrite]` in the files and each exists because
of a Verus limitation:

1. `Option::map`/`map_or` have no Verus specification; the copies use
   `match` instead (`frame_alloc.rs` free_contiguous, `oom.rs`
   choose_victim).
2. Slice `for` loops expose no loop invariants; `oom.rs` rewrites the
   iteration as an indexed `while`.
3. Exec-mode overflow checks only see loop invariants, and body-local
   values (the scan index `i` in `alloc`, the computed `start` in
   `alloc_contiguous`) cannot be bounded by invariants without
   restructuring the loops.  Those two address computations use
   `wrapping_add`/`wrapping_mul` (Truncate semantics, no obligation);
   the span invariant `base_addr + W * 64 * FRAME_SIZE <= usize::MAX`
   proves wrapping never fires, so the result matches release-mode
   kernel semantics.  The alternative — carrying the index as a loop
   variable so plain arithmetic is invariant-bounded — was not needed.
4. `allocated_frames` keeps `#[verifier::external_body]` plus a trusted
   `ensures r <= self.n_frames`: the kernel guarantees no bit is set at
   an index `>= n_frames` (every mutator clamps to the managed range),
   but deriving that from the word bitmaps needs a full per-index model
   (Phase 3).  Until then the bound is an explicit trusted assumption
   that `free_frames` needs for its subtraction.
5. `turnstile.rs::enqueue` keeps `#[verifier::external_body]`: Verus
   cannot form a raw pointer/address from a reference in any form tested
   (`as` casts, implicit coercion, `core::ptr::addr_of!` all rejected),
   and the kernel needs the waiter's address as its list handle.  The
   kernel-side change that makes this tractable ("Option B", see
   `docs/verus-investigation.md`) moved the pointer casts out of
   `kernel_core`: `WaiterOps::set_waiting` now takes `usize` identity
   (`0` = not blocked) and `enqueue_at` takes the handle as `usize`, so
   the verified copy only carries the bookkeeping.  `enqueue` itself
   keeps `external_body` (the two-line identity-cast wrapper is trusted)
   but its bookkeeping contract is declared, so callers still get
   head/count guarantees.
6. Turnstile walk loops need explicit loop-head invariants.  Verus
   over-approximates the loop head: pre-loop bindings (e.g.
   `cursor == self.head`, the `&mut self` `old(self)` ties, accumulator
   initial values) are dropped unless restated as `invariant`s.  The
   copies add, per walk:
   `steps == 0 ==> cursor == self.head`,
   `self.head.is_none() ==> steps == 0`, and (where the return value
   reads a loop-mutable accumulator)
   `steps == 0 ==> <accumulator at initial value> || self.head.is_some()`
   — the disjunct covers the degenerate `count == 0` break.  With these,
   the kernel's original `while let` form verifies as-is; an earlier
   `loop`+`match` desugaring turned out to be unnecessary.  Note
   `invariant_except_break` exists (Verus's hint for exit-dependent
   facts) but is not accepted with `while let` heads in this release;
   the disjunct formulation is the workaround.
7. `va.rs` adds three more Verus-mandated shapes (all marked in the
   file):
   - **No automatic framing.**  Verus does not assume that fields a
     function's spec does not mention are preserved: after any call, an
     unmentioned field is unknown to the caller.  Every spec that reads
     a field across a call boundary therefore states its preservation
     explicitly (`remove_at` frames `lost_pages`/`next`; `alloc`'s
     `None` path frames the whole state).  The same applies at loop
     heads: a field that is merely *not written* still loses its
     "unchanged since entry" tie unless pinned by an invariant
     (`self.lost_pages == old(self).lost_pages` and friends).
   - **Bitwise operators are uninterpreted** in the default solver
     mode; even `(v & !m) & m == 0` needs `by(bit_vector)`.  The
     bit-vector encoding drops the no-overflow content of int-domain
     equations, so `align_up`'s lower bound is proved in two stages
     (pure-BV identities as `by(bit_vector)` asserts, then default-mode
     chaining); the upper bound goes through in one bit-vector step.
   - **`usize::is_power_of_two` has no vstd specification** and the
     path the call sites resolve to (`core::num::<impl usize>::...`)
     is not writable in source.  A local `assume_specification` with
     the exact core definition makes the allocation guards
     transparent; because method-syntax calls do not resolve to an
     `assume_specification` in spec clauses, specifications use the
     unfolded `is_pow2` spec predicate instead.
8. `va.rs` keeps the list-structure arithmetic in the plain int domain.
   `add_free_pages`/`free` take a `pages <= window` precondition (every
   legitimate caller satisfies it — a freed range lies inside the
   window), and under it the kernel's wrapping `*`/`+` cannot overflow,
   so the copy uses plain arithmetic at those sites (marked
   `[rewrite]`; under the bound it equals the kernel's release-mode
   wrapping one).  This keeps the coalescing proofs in the int domain,
   where the default solver can reason about them: the
   `wrapping_mul`/`wrapping_add` specs unfold to a `nat`/`%`/cast chain
   the default solver cannot cross, so staying plain avoids the bridge
   entirely.  (`lost_pages`, an unbounded accumulator, still uses
   `wrapping_add`.)  Two more shapes this work forced:
   - **Unroll the first loop iteration** when a post-loop proof must tie
     a position to the value written in iteration 1: loop invariants are
     checked at the loop head (before any iteration), so "written in
     iteration 1" is not expressible as an invariant.
   - **Guard `forall` array reads with `0 <= k`.**  `forall|k: int|
     k < n ==> P(arr@[k])` is false for negative `k` (an out-of-bounds
     index); the guard matches `space_ok`'s own quantifier.

## Known spec-coverage gaps

- `free`'s specification covers the `InvalidFrame` outcome in both
  directions; the `Reserved`/`NotAllocated`/`Ok` outcomes are not yet
  characterized (they need the bitmap accounting model).  `alloc` has
  the `n_frames == 0 ==> None` guard and `alloc_contiguous` the
  degenerate-request guard `n == 0 || n > n_frames ==> None` (a plain
  early return, no bit reasoning).  The deeper transparency is blocked
  by two Verus walls, both hit while probing Phase 3 (see
  `docs/verus-investigation.md` §5):
  - **Bitmap model — variable-shift bit extraction.**  A per-index
    model of `allocated`/`reserved` needs `get_bit(bits, i) =
    (bits[i/64] >> (i%64)) & 1`, i.e. a *variable* shift.  `bit_vector`
    discharges constant shifts but not variable ones — even
    `((1<<b) >> b) & 1 == 1` fails for a variable `b`, and case-splitting
    on `b` does not help.  vstd handles variable shifts only via
    recursive reduction lemmas (`lemma_shr_is_div`: `x>>s ==
    (x>>(s-4))/16`) aimed at shift-equals-division, which do not extend
    to bit extraction `(x>>b)&1`.  So the `allocated_frames` bound and
    the `Reserved`/`NotAllocated` outcomes stay as they are.
  - **`alloc`'s returned address — wrapping bridge.**  Proving the
    returned frame `addr_valid` requires bridging
    `base.wrapping_add(i.wrapping_mul(FRAME_SIZE))` back to the plain
    value; that is the `nat`/`%`/cast chain the default solver cannot
    cross (same wall as `va.rs` rewrite item 8), so `alloc` keeps no
    result-address claim.
- `Option::map_or` (closure-taking) is a hard error, not merely
  unspecced; `checked_add`, `count_ones`, `is_some`/`is_none`,
  `Ord::min`, `%` and slicing all have specifications.
- `usize::is_power_of_two` has no specification (va.rs works around it
  with a local `assume_specification`; see above).  Method-syntax
  calls to an `assume_specification`'d function do not resolve in spec
  clauses — state unfolded spec predicates instead.
- `Option::expect`/`unwrap` generate panic obligations on `None`
  (they are checked, not silently trusted).
- Bitwise `&`/`|`/`^`/`!`/`<<`/`>>` are uninterpreted in the default
  solver mode; facts about them need `by(bit_vector)` (see above).
- `va.rs` now preserves `space_ok` through every mutator
  (`add_free_pages`, `remove_at`, `take_range`, `alloc`, `alloc_prefix`,
  `free`), so alloc-free-alloc chains verify end to end (see
  `alloc_free_alloc_chain`).  The current specs characterize the
  empty-list outcomes, the window/alignment soundness of every returned
  range, the `lost_pages` deltas (including "success never loses
  pages"), capacity, and `space_ok` preservation.
  **First-fit + exact reuse transparency (Phase 3, done):** `alloc`'s
  scan loop carries an `alloc_fits` predicate — a pure-spec mirror of
  the body's fit check, with `align_up` mirrored via `when_used_as_spec`
  and tied by the ensures `r == align_up_spec(...)` — as the loop
  invariant `forall j < i. !alloc_fits(free@[j])`.  This yields
  first-fit success (`exists fits ==> r.is_some()`, under a
  comfortable-bounds hypothesis `align + 2*END <= MAX` that excludes
  every `?` exit) and **exact** reuse transparency: the returned `Some`
  is pinned to the aligned start of the *first* fitting entry.  Pinning
  "first" needs a nested quantifier (`forall j. fits(j) ==> i <= j`);
  the trick is to state it in an *antecedent* position
  (`forall i, s. first-fit(i) && align_up_spec(...) == Some(s) ==>
  r == Some(s)`) rather than inside an `exists` body, where Verus's
  trigger inference fails.  `first_fit_success` shows the concrete
  reuse: `free(TBASE, 4)` then `alloc(2, VA_PAGE)` returns `Some(TBASE)`
  — the freed range's start, not merely "some address in the window".
  This needed *no* ghost list, only a mirror of the scan computation;
  the call-site `align_up_spec` reduction needs the alignment mask as a
  concrete `by(bit_vector)` fact in the exact cast structure the mirror
  uses.
  **Free-outcome characterization (Phase 3, done — boolean face):**
  `add_free_pages` and `free` carry a biconditional
  `r <==> free_succeeds` under a `list_wellformed` hypothesis (entries
  sorted, pairwise disjoint, non-zero pages).  `free_succeeds` negates
  the four `false` exits (window, prev-overlap, next-overlap, capacity)
  existentially over the list, so the postcondition needs no exec
  locals; under `list_wellformed` they are equivalent to the positional
  checks the body runs (the scan pins `pos` to the first entry with
  `free@[pos].start >= start`, and sorted + disjoint make the
  straddling / inside entries unique and positional).  The two faces
  are exercised by `free_coalesces_success` (free-true on a coalescing
  non-empty list — the kernel's `alloc_and_free_coalesce` free shape)
  and `free_overlap_fails` (free-false on overlap).  This is the "ghost
  mirror" in a lighter form: the list structure is a hypothesis bundle
  over the concrete array, not a ghost `Seq` field, so the kernel's
  struct layout is untouched.  The proof needs a raised SMT resource
  limit (`--rlimit 60` in `run.sh`; it still converges in ~3s).
  **Still open (Phase 3):** the list-*content* face of the mirror — the
  coalesced entry itself (e.g. one `{TBASE, 6}` after the two coalescing
  frees, giving `free_ranges() == 1`), and hence the full
  `alloc_and_free_coalesce` chain — plus *proving* `list_wellformed` is
  preserved through the coalescing/shift loops (it is a hypothesis here;
  the kernel maintains it by construction).  The order-sensitive content
  claims are blocked upstream: `add_free_pages`'s coalescing runs
  `remove_at` calls *before* the insert's right-shift, so the pre-shift
  list is "old list minus the coalesced entries", not `old(self)`, and
  the mid-shift array is transiently unordered (e.g. `[B, B, C]`).  A
  ghost `Seq<VaRange>` model, or a per-position relation invariant
  carried across the shift, is the route for these.

## Running

Verus is an external tool (like Kani); it is not vendored here.

1. Install a pinned release (weekly cadence; this tree is verified
   against `0.2026.12.13.c2ee748`):
   <https://github.com/verus-lang/verus/releases>
2. Install the toolchain the release pins.  Run `./verus` and follow the
   hint; `0.2026.12.13` requires
   `rustup install 1.100.1-x86_64-unknown-linux-gnu`.
3. From the repository root: `make verus` (or `VERUS=/path/to/verus
   ./run.sh` here).  Single file: `verus verify_verus/oom.rs`.

## Scope notes

- Verified targets are the safe policy layer (`kernel_core` and the safe
  parts of `common`).  The `arch/` crates are out of scope for now:
  Verus does not support `asm!`/hardware intrinsics or function-pointer
  types.
- `core::sync::atomic` is not supported by Verus; concurrent protocols
  stay with the Loom models in `loom_models/` and the TLA+ models in
  `specs/`.
