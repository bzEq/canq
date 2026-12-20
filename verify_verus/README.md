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
| `poc/frame_alloc.rs` | `common/src/frame_alloc.rs` | 27 verified, 8 known residuals (WIP) |

`poc/` holds Phase 0 investigation artifacts from the feasibility study;
`run.sh` (and `make verus`) verifies only the top-level, fully proved
files.

### Residuals in `poc/frame_alloc.rs`

All eight residual errors are loop-body reasoning debt in the bitmap
allocator, not kernel bugs:

1. `reserve_range`/`release_range` (4 sites): the `set_bit`/`clear_bit`
   index bound `i / 64 < W` is not derivable inside the loop without an
   explicit invariant plus division-chain reasoning.
2. `alloc` (3 sites): `(hint + k) % n_frames` and `base_addr + i *
   FRAME_SIZE` need an overflow bound (generic `W` and unbounded
   `base_addr`).
3. `alloc_contiguous` (4 sites): the `run` counter needs a loop
   invariant; `i + 1 - n` and `start * FRAME_SIZE` need bounds.
4. `free_contiguous` (2 sites): `start_i + n` overflow is not linked to
   the `checked_add` guard.
5. `free_frames` (1 site): `n_frames - allocated_frames()` needs the
   bitmap accounting invariant (`allocated_frames` is currently marked
   `#[verifier::external_body]`).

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
- Some kernel idioms need a Verus-friendly rewrite in the copy (marked
  `[rewrite]`): `Option::map`/`map_or` have no specifications, and slice
  `for` iteration does not expose loop invariants.
