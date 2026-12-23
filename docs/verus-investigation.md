# Verus integration investigation

Date: 2026-12-20.  Status: feasibility confirmed; Phase 0–2 complete —
five modules fully verified in `verify_verus/` (oom 12/0, reap 10/0,
frame_alloc 35/0, turnstile 34/0, va 39/0).  This document records the
investigation, the measured friction, and the proposed rollout.  It is a
study artifact: no kernel behavior changes with it (the Option B
signature change alters types only, not behavior).

## 1. Summary

Introducing [Verus](https://github.com/verus-lang/verus) (deductive
verification for Rust, Viper/Z3-based) into Canq is **feasible and a good
architectural fit**, but it is a new tier of investment — full
functional-correctness specifications — not a drop-in replacement for the
existing bounded stack (Kani/TLA+/Loom/fuzz).

Measured evidence (2026-12-20, Verus `0.2026.12.13.c2ee748`):

- **Phase 0 PoC → Phase 2** (`verify_verus/frame_alloc.rs`): the real
  kernel source `common/src/frame_alloc.rs` parses and type-checks under
  Verus essentially as-is; after systematic annotation (loop invariants,
  explicit overflow bounds, two marked `[rewrite]` sites), the whole
  bitmap allocator verifies: `35 verified, 0 errors`, ~1.5 s.  The
  Phase 0 intermediate state had 8 residual errors, all loop-body
  reasoning debt, since cleared.
- **Phase 1 pilot** (`verify_verus/oom.rs`): `kernel_core/src/oom.rs`
  (the OOM victim policy) verified **completely** — full functional
  specification (soundness + completeness) plus five property checks
  mirroring the Kani harness and unit tests: `12 verified, 0 errors`,
  ~0.8 s.
- **Phase 2** (`verify_verus/reap.rs`): `kernel_core/src/reap.rs`
  (reaping predicates) verified with exact specifications plus the
  `when_used_as_spec` pattern for using exec predicates inside
  `requires` clauses: `10 verified, 0 errors`.
- **Turnstile** (`verify_verus/turnstile.rs`): `kernel_core/src/
  turnstile.rs` verified `34 verified, 0 errors` after the "Option B"
  kernel API change (§5.12): `WaiterOps::set_waiting`/`enqueue_at` now
  pass waiter identity as `usize` instead of raw pointers, moving every
  pointer cast to the (out-of-scope) `arch/` layer.  `enqueue`'s
  identity computation stays a two-line trusted boundary because Verus
  cannot derive an address from a reference at all.
- **VA range allocator** (`verify_verus/va.rs`): `common/src/va.rs`
  (sorted free list + bump cursor) verified `39 verified, 0 errors`,
  closing Phase 2.  The work surfaced three more measured frictions:
  Verus has **no automatic framing** for struct fields (§5.14),
  **bitwise operators are uninterpreted** without `by(bit_vector)`
  (§5.15), and `usize::is_power_of_two` has **no specification**
  (§5.16).  Free-list *contents* (coalescing outcomes, alloc-free-alloc
  chains) stay with the Phase 3 ghost list model; the specs pin the
  window/alignment soundness, `lost_pages` deltas, and capacity.
- **Integration constraint**: `verus!`-macro code does not compile under
  plain rustc (`error: cannot find macro 'verus' in this scope`), so
  kernel sources cannot be annotated in place without breaking the kernel
  build.  The workable pattern is *annotated copies* with a drift guard,
  which is what `verify_verus/` implements (`check-drift.sh`).

Recommendation: adopt Verus incrementally for the safe policy layer
(`kernel_core`, safe parts of `common`), keep Kani as the bounded safety
net and Loom/TLA+ for concurrency, and gate `make verus` on the
fully-proved files only.

## 2. Verus status (December 2026)

| Aspect | State |
| --- | --- |
| Releases | Weekly point releases plus daily rolling; latest at investigation time `0.2026.12.13.c2ee748` |
| Method | Rust subset + `requires`/`ensures`/`proof` annotations → Viper → Z3 (4.16, bundled); linear ghost types for permission/aliasing (OOPSLA'23 paper) |
| Semantic foundation | VerusBelt (PLDI 2026): Iris/Coq-based semantics for Verus's proof-oriented extensions |
| License | MIT (compatible with Canq's GPL-2.0-only; verification runs out-of-tree) |
| Distribution | Prebuilt x86/arm Linux, macOS, Windows; pins one rustup toolchain (currently `1.100.1`); bundles `cargo-verus` (workspace/focus/toolchain subcommands) and `verus-analyzer` (IDE) |
| `no_std` | Supported: vstd builds with `no-default-features` (confirmed by maintainers, issue #1924); `raw_ptr::allocate` no_std-ization still in review (PR #2786) |
| Concurrency | `core::sync::atomic`, `std::sync::Mutex/RwLock` unsupported; vstd offers `atomic_ghost`, `thread` (spawn/join) and verified lock implementations |
| Key gaps | `asm!`/hardware intrinsics unsupported; function-pointer types unsupported; user-defined `Drop` unsupported; `Pin` unsupported; async unsupported; raw pointers partially supported via `vstd::raw_ptr` (provenance + `PointsTo` permission model) |

Precedent: [open-iov-rs](https://github.com/luke/open-iov-rs) verifies a
14.5k-LoC `#![no_std]` core with **Verus + Kani** — the same combination
proposed here.  The Atmosphere project (KISV'23) and the Rex paper
(USENIX ATC'25) discuss Verus-style verification for kernel-adjacent
systems code.

## 3. Why Canq fits

- `kernel_core` (7,099 LoC) production code is **zero-unsafe, zero
  atomics** (the `AtomicU*` uses in `turnstile.rs`/`runqueue.rs` are all
  inside `#[cfg(test)]`), has no `alloc` dependency, no async, and exactly
  one `Drop` impl in the whole shared layer (`IrqGuard`, in `common`).
  This is precisely the "safe Rust state machine behind trait abstractions"
  shape Verus verifies best.
- `common` (5,564 LoC) is mostly safe data structures; its unsafe mass is
  concentrated in `slab.rs` (50 sites), `segment.rs` (33), `virtio.rs`
  (10), `buddy.rs` (5), `irq.rs` (9) — addressable later via
  `vstd::raw_ptr`.
- The `arch/` crates (51,690 LoC combined) are heavy on `asm!`, MMIO and
  function pointers (`Handler = fn(usize)` in `common/src/irq.rs:15`) —
  out of scope for Verus today.
- Canq is already `no_std` (`#![cfg_attr(not(test), no_std)]`), matching
  vstd's no_std mode.

## 4. Evaluation method

Everything below was measured on this workspace (Debian 13, x86_64) with
Verus `0.2026.12.13.c2ee748` + rustup `1.100.1` + bundled Z3 `4.16.0`.
GitHub and rust-lang.org were slow from this network; the ~40 MB release
zip and the toolchain install went through a local HTTP proxy.

Phase 0 annotated a verbatim copy of `common/src/frame_alloc.rs`
(const-generic bitmap frame allocator, ~245 LoC) and proved two
properties corresponding to the existing Kani harnesses
`invalid_alignment_rejected` and the empty-allocator case.  Phase 1
fully specified and verified `kernel_core/src/oom.rs` (99 LoC).

## 5. What Verus demands from kernel code (measured friction)

Ordered roughly by impact:

1. **No in-place annotation.** `verus!` does not compile under rustc;
   `#[path]`-included unannotated modules are treated as *external*
   (calling them requires `assume_specification`, i.e. axioms — unsound
   for real proofs).  Hence annotated copies + drift guard.
2. **Specifications cascade.** A function without `ensures` is opaque to
   callers (its result and field effects are unknown).  Proving anything
   about `free` required specifying the private helper `index_of` first.
   Full functional correctness means specifying *every* function,
   including helpers.
3. **Mode discipline.** Expressions inside `assert(...)` are ghost-mode:
   they cannot call exec functions (bind results to variables first).
   `proof fn` bodies cannot call exec functions at all.  The error message
   names the callee's mode, which is misleading; the blocker is the call
   site's mode (`vir/src/modes.rs`).  To use an exec predicate inside
   `requires`/`ensures` clauses, pair it with an `open spec fn` mirror
   and `#[verifier::when_used_as_spec]` (the `reap.rs` pattern; works
   for `const fn` too).
4. **Termination and invariants for every loop — and `requires` facts
   do not enter loop bodies.**  `while` loops need a `decreases` clause
   (or `#[verifier::exec_allows_no_decreases_clause]`).  More seriously,
   function `requires` facts are *invisible* inside loop bodies — not
   even to a plain `assert` restating them (minimal repro: `requires n
   <= 100` plus `assert(n <= 100)` inside the loop fails; adding
   `invariant n <= 100` fixes it).  Everything a loop body needs must be
   restated as loop invariants (comma-separated under a single
   `invariant` keyword, which precedes `decreases`).  Slice `for` loops
   expose no invariants — rewrite to indexed `while` (marked `[rewrite]`
   in the copies).
5. **Mandatory overflow checks in exec mode, and they only see
   invariants.**  Ghost-mode arithmetic truncates; exec-mode `+ - *` are
   checked (`fn_call_to_vir.rs`).  Inside loops, the overflow/division
   obligations are discharged from loop invariants and the loop condition
   only — body-local values (a scan index computed with `%`, a computed
   `start`) cannot be bounded that way without restructuring the loop.
   Generic const-`W` arithmetic and physical-address sums need explicit
   bounds (`requires W <= 1024`, `requires base_addr + W * 64 *
   FRAME_SIZE <= usize_max`).  The escape hatch used in
   `frame_alloc.rs` is `wrapping_add`/`wrapping_mul` (Truncate semantics
   generate no obligation), justified because a span invariant proves
   wrapping never fires; the alternative is carrying the index as a loop
   variable.  This is stricter than Kani's bounded models and than
   release-mode Rust.
6. **Nested loops lose outer facts.**  The outer loop condition and
   invariants do not flow into an inner loop body (minimal repro:
   `assert(i < n)` inside a nested loop fails).  Restate the needed
   outer facts as inner invariants; an invariant about a variable the
   inner loop never modifies (e.g. `i < n_frames` inside a `j` loop)
   stays valid even though it would break the outer back-edge.
7. **Visibility rules.** `pub fn` specifications may not touch private
   fields of a `pub` struct ("field expression for an opaque datatype");
   fields referenced in specs must be `pub`, or the verified API must be
   crate-private.  `open spec fn` must be `pub`.
8. **Spec syntax quirks.** One `requires`/`ensures`/`invariant` keyword
   per clause list (repeating `requires` yields a confusing "expected
   curly braces" error); `invariant` clauses come before `decreases`;
   comments interleaved inside a clause list break the parser the same
   way; `const fn` may carry `requires`/`ensures`; pre-/post-state of
   `&mut self` fields is `old(self).field`/`final(self).field` (`old()`
   on `&self` errors with "types differ in mutability"); spec-mode `%`
   and `/` need `int` operands; integer literals infer differently than
   rustc (`usize` suffixes needed).
9. **Limited std coverage.** `Option::map`/`map_or` have no
   specification (hard error when closures are involved); rewrite to
   `match` (marked `[rewrite]`).  `checked_add`, `count_ones`,
   `is_some`/`is_none`, `Ord::min`, `%` and slice indexing do have
   specs (macro-generated in `vstd/std_specs/`).
10. **Invariant design matters.** Stating the loop invariant through a
   custom relation (`dominates`) required a transitivity lemma that Z3
   would not instantiate automatically; restating the same invariant on
   raw fields (lexicographic max as linear arithmetic) verified
   immediately.  Prefer solver-friendly, field-level invariants.
11. **Slice bridging works.** `x.len() == x@.len()` and
    `x[i] == x@[i]` (index postcondition) are axiomatized in vstd, so
    exec slice access and spec `Seq` models connect cleanly — but the
    slice `view` itself is `uninterp`; reason through `@`/`view()` and
    the index specs rather than expecting content axioms.
12. **References cannot become raw pointers or addresses — in any
    form.** `self as *const Self`, the implicit coercion
    `let p: *const Self = self;`, and `core::ptr::addr_of!(self)` all
    fail ("does not support raw borrows" / "dereferencing a pointer
    (implicit)").  Anything that needs a *memory identity* (turnstile
    handles, intrusive-list links) is unverifiable while it lives in
    the verified layer.  The pragmatic fix ("Option B") is to change
    the trait signature so the verified layer carries `usize` identity
    and the `arch/` layer (out of scope for Verus anyway) does the
    casts — see §8.  `vstd::raw_ptr` with its provenance/`PointsTo`
    model is the principled alternative (Phase 3+).
13. **The loop head is over-approximated: pre-loop bindings are
    dropped.**  Everything established before the loop — including
    `cursor == self.head` after `let mut cursor = self.head;`, the
    `old(self)` field ties for `&mut self`, and accumulator initial
    values — is invisible inside the loop body *and* at the natural
    exit, unless restated as loop invariants.  (This, not `while let`
    itself, is why walk-function postconditions initially failed:
    `while let` + correct invariants verifies the kernel's original
    form as-is.)  Verus's own hint for exit-dependent facts is
    `invariant_except_break`, but it is not accepted with `while let`
    heads in this release; a disjunctive invariant covering the
    degenerate break case works instead (see
    `verify_verus/turnstile.rs`).  `va.rs` hit the same friction three
    more times: a pre-loop local's equation with a parameter (`size`),
    the `next`-field tie, and the "field never written ⇒ unchanged
    since entry" tie (`lost_pages`) all had to be re-pinned as
    invariants before postconditions could use them.
14. **No automatic framing for struct fields.**  Verus does not assume
    that fields a callee's spec does not mention are preserved: after
    `self.helper()`, an unmentioned field is unknown to the caller
    (minimal repro: a `&mut self` function whose ensures reads a field
    after calling a spec that only mentions another field — fails).
    Every spec that reads a field across a call boundary must state its
    preservation explicitly; `va.rs`'s `remove_at` frames
    `lost_pages`/`next`, and `alloc`'s `None`-path frames the whole
    state.  This is stricter than most separation-logic-flavored
    tools and is the single largest spec-volume cost in `va.rs`.
15. **Bitwise operators are uninterpreted in the default solver mode.**
    Even `(v & !m) & m == 0` fails; facts need `by(bit_vector)` on an
    `assert` or a `proof fn`.  The bit-vector encoding re-encodes
    arithmetic modularly and "cannot reason over symbolic integer
    values", so an int-domain equation (e.g. `v as int == value as int
    + m` from `checked_add`'s returns-spec) loses its no-overflow
    content inside a `by(bit_vector)` step.  `va.rs`'s `align_up`
    therefore proves its lower bound in two stages (pure-BV identities
    `x & ~m == x - (x & m)` and `x & m <= m` as context-free
    `by(bit_vector)` asserts, then default-mode linear chaining with
    the int equation) and its upper bound in one bit-vector step
    (masking only clears bits, so no overflow content is needed).
    `usize::MAX` cannot appear in a `by(bit_vector)` expression at all.
16. **`assume_specification` for primitive inherent methods is
    half-supported.**  `usize::is_power_of_two` has no vstd spec; a
    local `assume_specification[usize::is_power_of_two]` with the exact
    core definition makes *exec-mode* calls transparent (the allocation
    guards verify), but the item the call sites resolve to
    (`core::num::<impl usize>::is_power_of_two`) is not writable in
    source, and *method-syntax* calls in spec clauses (`align
    .is_power_of_two()` inside `ensures`) still fail with "cannot call
    ... with mode exec".  Workaround: state the unfolded predicate
    (`is_pow2`) as an `open spec fn` in specifications.  The
    `core::num::<impl usize>::...` display path from the error message
    does not parse.
17. **Spec-mode arithmetic promotes and `let` is unavailable in
    clauses.**  In `requires`/`ensures`/invariants, `usize + usize`
    and `usize - usize` produce `int` (so `x & (y - 1)` is a type
    error — cast with `as usize`, or use `wrapping_add`, which stays
    in the usize/bit-vector domain); `let` bindings inside an
    `ensures` are a parse error (repeat the expression instead);
    `usize::MAX` and friends work in default-mode clauses but not in
    `by(bit_vector)` expressions (see §5.15).

18. **Keep spec-critical arithmetic plain; bridge wrapping only when
     forced.**  The `wrapping_mul`/`wrapping_add` specs unfold to a
     `nat`/`%`/cast chain (`((x as nat * y as nat) % range) as $uN`)
     that the default solver cannot cross: proving `x.wrapping_mul(y)
     == x * y` under a no-overflow bound needs `lemma_small_mod`-style
     bridges and explicit `nat` steps, and even the pure-int identity
     `x < d ==> x % d == x` is not default-provable.  The clean escape
     (used in `va.rs` increment 1a) is to add a *bound* precondition
     (`pages <= window`) under which the kernel's wrapping arithmetic
     cannot overflow, then use plain `*`/`+` at those sites (marked
     `[rewrite]`; equal to the release-mode wrapping result under the
     bound).  The proofs then stay in the int domain, where the default
     solver reasons freely.  Reach for wrapping + bridges only when a
     bound is unavailable (e.g. `lost_pages`, an unbounded accumulator).
19. **Two loop/array shapes the list-model work forced.**  (a) *Unroll
     the first iteration* when a post-loop proof must tie a position to
     the value written in iteration 1: loop invariants are checked at
     the loop head, before any iteration, so "written in iteration 1"
     is not expressible as an invariant; hoisting the first copy out
     makes the equation a straight-line fact.  (b) *Guard `forall`
     array reads with `0 <= k`*: `forall|k: int| k < n ==> P(arr@[k])`
     is false for negative `k` (out-of-bounds index), so every
     array-reading quantifier needs the `0 <=` guard that `space_ok`
     already carries.
20. **Nested-quantifier trigger wall, and the antecedent-position
    workaround.**  A postcondition of the form `exists i, s. P(i) &&
    (forall j. Q(j) ==> i <= j) && ...` — an `exists` whose body
    contains a `forall` — defeats Verus's automatic trigger inference
    ("could not automatically infer triggers"), even with an explicit
    `#[trigger]` annotation.  The workaround is to move the nested
    quantifier into an *antecedent*: `forall i, s. (P(i) && (forall j.
    Q(j) ==> i <= j) && ...) ==> r == Some(s)`.  Same quantifiers, but
    in an implication's hypothesis position, where inference succeeds.
    This turned va's weakened reuse clause (existential witness) into an
    exact first-fit determinism clause.  Relatedly, a large quantified
    biconditional postcondition (va's `free_succeeds` under
    `list_wellformed`) can exceed the default SMT resource limit;
    `--rlimit 60` discharges it while the proof still converges in ~3s
    (the limit bounds the search, it does not slow a converging one).

## 6. Layer fit

| Layer | LoC | Fit | Notes |
| --- | --- | --- | --- |
| `kernel_core/` | 7,099 | ★★★★★ | Safe policy state machines; trait abstractions supported; `WaiterOps` identity now `usize` (Option B landed — see §8), removing the last raw-pointer friction from the verified layer |
| `common/` safe modules | ~4k | ★★★★ | ring/path/priority/signal/task_ref etc.; atomic-using modules (`generation`, `frame_refs`, `child_table`, `shootdown`) stay with Loom/TLA+ |
| `common/` unsafe modules | ~1.5k | ★★☆ | slab/segment/buddy via `vstd::raw_ptr` (provenance + `PointsTo`); Phase 2+ |
| `arch/*` | 51,690 | ★ | `asm!`/intrinsics/function pointers unsupported; at most pure-logic islands (e.g. `paging_core.rs`) |

## 7. Relationship to the existing stack

| | Kani (`verify/`) | Verus (`verify_verus/`) |
| --- | --- | --- |
| Guarantee | Bounded (explicit unwind/size caps) | Unbounded, all legal inputs |
| Annotation cost | Low (harnesses only) | High (per-function requires/ensures, loop invariants) |
| Overflow/panic | Per build config | Mandatory checks in exec mode |
| Maintenance | Harnesses may still pass after code changes | Specs must be updated with code (fail-loud; specs double as living documentation) |
| Speed (measured) | minutes-scale unrolling | ~1 s per small file |

Division of labour: Verus for unbounded functional correctness of the
safe policy layer; Kani retained as bounded safety net and for unsafe
boundaries; Loom/TLA+ unchanged for concurrency protocols; fuzzing and
QEMU traces unchanged.  `make verus` is deliberately **not** part of
`make gate` yet (external tool, not installed everywhere); revisit once
coverage grows.

## 8. Roadmap

- **Phase 0 (done)**: feasibility PoC on `common/src/frame_alloc.rs`,
  friction catalog above.
- **Phase 1 (done)**: `kernel_core/src/oom.rs` fully verified with a
  complete functional spec — `verify_verus/oom.rs`, `make verus`,
  `check-drift.sh`.
- **Phase 2 (done, 2026-12-20)**: `frame_alloc.rs` residuals cleared
  (`verify_verus/frame_alloc.rs`, 35 verified / 0 errors) via loop
  invariants, explicit const-`W`/address-span bounds and two
  `[rewrite]` sites (wrapping address arithmetic); `reap.rs` fully
  verified (`verify_verus/reap.rs`, 10/0) including the
  `when_used_as_spec` pattern.
- **Turnstile (done, 2026-12-20)**: `kernel_core/src/turnstile.rs`
  verified (`verify_verus/turnstile.rs`, 34/0) via "Option B" — a
  kernel API change, adopted over the `vstd::raw_ptr` route:
  - `WaiterOps::set_waiting(handle, waiting: usize)` (`0` = not
    blocked; safe sentinel — no Canq turnstile lives at address 0) and
    `enqueue_at(..., waiting: usize)`; the pointer↔usize casts moved to
    `arch/riscv64/src/{sync,sem}.rs` and `arch/x86_64/src/turnstile.rs`.
    Behavior-preserving; `make kernel_core-test`, `make common-test`,
    both arch `cargo check`s and the QEMU smoke (`check.sh`) pass.
  - `enqueue`'s `self as *const Self as usize` identity computation is
    a two-line trusted boundary (`external_body`) with its
    bookkeeping contract declared (§5.12); walk functions keep the
    kernel's original `while let` form with loop-head invariants
    (§5.13).  Walk *results* on non-empty lists stay opaque without a
    ghost list model (Phase 3), so specs characterize the empty-list
    outcomes and the count bookkeeping exactly.
- **VA allocator (done, 2026-12-20)**: `common/src/va.rs` verified
  (`verify_verus/va.rs`, 41/0), closing Phase 2.  (An earlier revision
  of this roadmap described the remaining item as "PTE bit-level
  specs"; that was a mix-up — the PTE code lives in `arch/` (out of
  scope), and `va.rs` is the VMALLOC-window range allocator.)  The
  proof established the framing (§5.14) and bit-vector (§5.15)
  findings above.  Phase 3 increment 1a then landed: `space_ok` is now
  preserved through every mutator (`add_free_pages`, `remove_at`,
  `take_range`, `alloc`, `alloc_prefix`, `free`), so alloc-free-alloc
  chains verify end to end (§5.18–5.19).  The first-fit success lemma,
  exact reuse transparency, and the boolean free-outcome
  characterization have since landed (Phase 3 below); still open: the
  list-*content* face of the mirror (the coalesced entry itself, e.g.
  `free_ranges() == 1` after coalescing) and proving `list_wellformed`
  is preserved through the shift loops.
- **Phase 3 (in progress)**:
  - **va first-fit + exact reuse transparency — done (2026-12-21)**:
    `alloc`'s first-fit success lemma and exact reuse transparency are
    proved **without** a ghost list, via a pure-spec mirror of the scan
    loop's fit check.  `alloc_fits` mirrors the body's computation
    (`align_up` via `when_used_as_spec(align_up_spec)`, tied by the
    ensures `r == align_up_spec(...)`); the scan loop carries
    `forall j < i. !alloc_fits(free@[j])` plus array equality as
    invariants.  Two ensures follow: first-fit success (`exists fits
    ==> r.is_some()`, under a comfortable-bounds hypothesis
    `align + 2*END <= MAX` that excludes every `?` exit) and exact
    reuse — the returned `Some` is pinned to the aligned start of the
    *first* fitting entry.  Pinning "first" needs a nested quantifier
    (`forall j. fits(j) ==> i <= j`); the workaround is to state it in
    an *antecedent* position (`forall i, s. first-fit(i) &&
    align_up_spec(...) == Some(s) ==> r == Some(s)`) instead of inside
    an `exists` body, where trigger inference fails.  `first_fit_success`
    shows `free(TBASE, 4)` then `alloc(2)` → `Some(TBASE)`.  This
    overturns the earlier prediction that first-fit needed the ghost
    list — it needed only a mirror of the scan computation.
  - **va ghost list model — boolean face done, content face open
    (2026-12-23)**: increment 1a (`space_ok` preservation, §5.18–5.19)
    and 1b's empty-list characterization are done.  The **boolean**
    free-outcome is now characterized: `add_free_pages`/`free` carry a
    biconditional `r <==> free_succeeds` under a `list_wellformed`
    hypothesis (entries sorted, pairwise disjoint, non-zero pages).
    `free_succeeds` negates the four `false` exits (window, prev /
    next-overlap, capacity) existentially over the list, so the
    postcondition avoids the scan's exec locals; under `list_wellformed`
    they match the positional checks (the scan pins `pos` to the first
    entry with `free@[pos].start >= start`, and sorted + disjoint make
    the straddling / inside entries unique and positional).  This is the
    ghost mirror in lighter form — a hypothesis bundle over the concrete
    array, not a ghost `Seq` field, so the struct layout is untouched.
    `free_coalesces_success` / `free_overlap_fails` exercise both faces.
    The proof needs a raised SMT resource limit (`--rlimit 60` in
    `run.sh`; it still converges in ~3s).  **Open:** the list-*content*
    face (the coalesced entry itself, e.g. `free_ranges() == 1` after
    coalescing, and the full `alloc_and_free_coalesce` chain) and
    proving `list_wellformed` preservation through the shift loops —
    blocked upstream as route A found (the pre-shift list is "old minus
    coalesced", not `old(self)`; the mid-shift array is transiently
    unordered).  A ghost `Seq<VaRange>` model, or a per-position
    relation invariant carried across the shift, is the route.
  - **va route A (tried, reverted, 2026-12-21)**: a relation-invariant
    route — keep the list as an uninterpreted `Seq` and prove final-state
    orderedness/merge properties instead of a full mirror.  Result:
    `remove_at` orderedness preservation verifies cleanly (split +
    shift with per-element invariants), but `add_free_pages` is
    structurally blocked: after coalescing, the pre-shift list state
    exists only mid-loop and is not referenceable by the shift loop's
    invariants, and orderedness is not preserved inductively by the
    shifting loop itself.  Conclusive: without a ghost that *names* the
    intermediate states, the coalescing merge cannot be reasoned about.
    Reverted to the committed 42/0 state; the `Seq` mirror (ghost list
    model) remains the only viable path.
  - **frame_alloc bitmap model (blocked, 2026-12-21)**: a word-level
    bitmap model to replace the `allocated_frames` trusted ensures was
    probed four ways.  Two hard walls:
    1. **Variable-shift bit extraction**: `bit_vector` discharges
       constant shifts but *not* `((1 << b) >> b) & 1 == 1` for
       variable `b` — even after case-splitting on `b`.  vstd's
       `lemma_shr_is_div` only handles variable shifts through
       recursive reduction when the shift is a division, not bit
       extraction.  Any bitmap model must therefore avoid
       `(addr % 64)`-style extraction or carry hand-proved lemmas.
    2. **Wrapping bridge**: `alloc`'s `addr_valid` ensures cannot cross
       the `wrapping_add`/`%`/cast chain that `wrapping_*` specs unfold
       to (same wall as va item 18); only a bound precondition +
       plain-arithmetic rewrite discharges it.
    Additionally vstd has **no `[T; N] → Seq<T>` bridge**, so a
    word-array bitmap cannot be related to sequence-level specs.
    Pivot adopted instead (this batch): **observable-behavior ensures** —
    degenerate-request guarantees without a bitmap model, e.g.
    `n == 0 || n > old(self).n_frames ==> res == None` for
    `alloc_contiguous` (verified, frame_alloc stays 35/0).  The
    word-level model stays a known gap.
  - turnstile ghost list model (would make walk results transparent).
  - unsafe `common` allocators (slab/segment) via `vstd::raw_ptr`.
  - consider `cargo-verus` on a dedicated verified crate once
    multi-crate workflows stabilize.
- Engineering: pin the weekly Verus release in CI (like the TLA+ tools),
  budget CI time, and wire `check-drift.sh` into the review checklist.

## 9. Risks

1. **Spec maintenance tax**: every kernel change to a verified module
   requires spec updates; drift is caught by `check-drift.sh` + failing
   verification (fail-loud by design).
2. **Version churn**: Verus pins one rustc toolchain and releases
   weekly; upgrades need periodic re-baselining (the copies record the
   verified-against version).
3. **Idiom rewrites**: some kernel code needs Verus-friendly forms in the
   copies (`map`/`map_or`, `for`→`while`); if a rewrite ever reveals a
   real bug, fix the kernel and re-baseline.
4. **Proof complexity for generic/unsafe code**: overflow bounding and
   raw-pointer permissions are the expensive parts; Phase 2/3 estimates
   should assume solver-engineering effort, not just annotation.
5. **Bus factor**: Verus proof work is a specialist skill; keep the
   verified surface small and high-value (policy decisions like OOM
   victim choice, scheduler ordering, VM layout arithmetic).

## 10. References

- Verus guide & feature matrix: <https://verus-lang.github.io/verus/guide/features.html>
- VerusBelt (Iris semantics, PLDI 2026): <https://iris-project.org/pdfs/2026-pldi-verusbelt.pdf>
- "Verus: Verifying Rust Programs using Linear Ghost Types" (OOPSLA 2023)
- no_std confirmation: verus issue #1924; `raw_ptr` no_std PR #2786
- open-iov-rs (Verus+Kani no_std precedent): <https://github.com/luke/open-iov-rs>
- Atmosphere: Towards Practical Verified Kernels in Rust (KISV 2023)
- Local artifacts: `verify_verus/` (proofs), PoC scratch under
  `/build/non-tmp/opencode/verus-poc/` (ephemeral; the durable artifacts
  are the files in `verify_verus/`).
