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

All three files are part of the `make verus` gate (`run.sh`).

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

## Known spec-coverage gaps

- `free`'s specification covers the `InvalidFrame` outcome in both
  directions; the `Reserved`/`NotAllocated`/`Ok` outcomes are not yet
  characterized (they need the bitmap accounting model).
- `Option::map_or` (closure-taking) is a hard error, not merely
  unspecced; `checked_add`, `count_ones`, `is_some`/`is_none`,
  `Ord::min`, `%` and slicing all have specifications.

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
