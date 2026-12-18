# Canq formal models (Lean 4)

Machine-checked models of the architecture-independent algorithm cores in
`common/` and `kernel_core/`.  This is the fourth verification layer; each
tool covers the blind spot of the others:

| Layer | Tool | Covers | Bound |
| --- | --- | --- | --- |
| Concurrent protocols | TLA+ (`specs/`) | Scheduler handoff, turnstile, PI, fork/wait, shootdown, futex PI | Model checking (TLC) |
| Lock-free interleavings | Loom (`loom_models/`) | Refcount, shootdown slot, timer, turnstile handshakes | Exhaustive permutations |
| Proofs of shipped code | Kani (`verify/`) | Frame/buddy allocators, ASIDs, paging core, copy-leaf, slab | Bounded (unwind + small sizes) |
| Unbounded proofs of models | Lean (this directory) | Ordering, encoding and list invariants | Unbounded (inductive) |

Lean proves properties of *models*, not of the shipped Rust.  Each Lean
module mirrors one Rust module and states the mirrored path in its header
comment; fidelity is maintained by review plus (planned) differential
testing over shared random operation sequences.

## Layout

| Lean module | Rust source | Status |
| --- | --- | --- |
| `Canq/TaskRef.lean` | `common/src/task_ref.rs` | Encoding round-trips, injectivity, generation-bump safety |
| `Canq/WaiterOrder.lean` | `kernel_core/src/futex.rs` | Strict total order laws |
| `Canq/List.lean` | (model helpers) | `eraseFirst` with `Nodup`/membership/length lemmas |
| `Canq/Turnstile.lean` | `kernel_core/src/turnstile.rs` | Queue-op invariants, `best?` minimality, `maxPriority` |
| `Canq/Vma.lean` | `kernel_core/src/vma.rs` | `find` uniqueness, overlap gate, `insert`/`removeRange` specs |
| `Canq/Runqueue.lean` | `kernel_core/src/runqueue.rs` | Bucket FIFO specs, `pop` highest-priority contract, bitmap bridge (`highest()` = `log2` of `nonempty`) |
| `Canq/Buddy.lean` | `common/src/buddy.rs` | Model + Rust/Kani test mirroring (`decide`); relational specs next |

## Building

Requires `elan` with the toolchain pinned in `lean-toolchain`
(`elan toolchain install` if missing).  `Canq.Runqueue` depends on
mathlib, pinned to the release matching the toolchain (`v4.36.0` ↔
`leanprover/lean4:v4.36.0`); bump the two together.  One-time setup:

```sh
cd formal
lake update          # materialize mathlib and its dependencies
lake exe cache get   # download precompiled mathlib olean (GB-scale)
```

Then:

```sh
make lean                      # from the repository root
cd formal && lake build        # equivalently
```

The build is the test: every theorem must compile with zero `sorry`.
`make gate` (via `scripts/gate.sh`) runs `make lean` alongside the other
layers.

## Conventions

* Models use `Nat` with explicit side conditions (for example
  `TaskRef.WellFormed`) instead of dependent types or `UInt` emulation;
  order and list laws are width independent, and field widths reappear as
  arithmetic side conditions where the encoding needs them.
* Each module header names the Rust source file it mirrors.
* Unit-test vectors from the mirrored Rust module are re-stated as
  `example ... := by decide` blocks, anchoring the model to the
  implementation's own tests.
* Concrete arithmetic is discharged with `omega`; no `native_decide`, no
  `sorry`, no `axiom`.
* Files follow Lean's module system: a `module` header, `public import`s,
  and an `@[expose] public section` around the body (module-file
  declarations are private by default, and their defining constants must
  be exposed for `rfl`-style proofs to cross the module boundary).

## Roadmap

1. **Tier 0 (done)**: `TaskRef` bit encoding round-trips and injectivity;
   `WaiterOrder` strict total order.
2. **Tier 1 (done)**: turnstile list invariants (distinctness,
   `best?` minimality, `maxPriority` maximum), the VMA table's `find`
   uniqueness, overlap gate, and `insert`/`removeRange` specs against the
   `covers` semantics, and the runqueue's bucket FIFO law, `pop`
   highest-priority contract, and bitmap bridge (`highest()`'s
   `31 - leading_zeros` computation = the semantic maximum occupied
   level, via `Nat.log2`).
3. **Tier 2 (model done, specs next)**: buddy allocator — the unbounded
   model of `common/src/buddy.rs` (per-order free lists, `used`/`reserved`
   predicates, lazy init), parameterized by frame count, with every Rust
   unit test and all four Kani scenarios re-stated as `decide` examples;
   the relational specs (allocation soundness, free/alloc round-trip,
   free-list hygiene) are the next step.
4. **Later**: a differential-testing harness replaying shared random
   operation sequences against the Rust crates and the Lean models.
