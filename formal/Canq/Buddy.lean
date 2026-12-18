/-
# Model of the buddy physical frame allocator.

Rust source: `common/src/buddy.rs`.

The Rust `BuddyAllocator<W, F, O>` manages a power-of-two frame range:
per-order intrusive free lists (`heads` plus in-page `next`/`prev`
links), a flat `free_bits` bitset indexed by `(order, block)` through an
`order_offset` layout, `used`/`reserved` word bitsets, and lazy
initialization that rebuilds the free lists from the maximal
non-reserved runs.  Kani proves four bounded scenarios
(`verify/src/lib.rs`, `BuddyAllocator<1, 2, 3>` — 4 frames).  This
module is the unbounded upgrade's first stage: the model itself, with
every definition parameterized by the frame count `n` and the maximum
order `max`.  The relational specs (allocation soundness, free/alloc
round-trip, list hygiene) are the next stage; this file anchors the
model to the implementation by re-stating every Rust unit test and every
Kani scenario as a `decide` example.

Modeling decisions, stated up front:

* **Addresses become frame indices.**  `base`, `virt_base`, `FRAME_SIZE`
  and the `PhysFrame` wrapper are representation; the model allocates and
  frees start indices `i`, under the documented bijection
  `i ↔ base + i * FRAME_SIZE`.  The address-space checks (`addr < base`,
  `off % FRAME_SIZE ≠ 0`) fold into the index domain and disappear; the
  `checked_add` overflow guard also disappears (`Nat` is unbounded).
* **Word bitsets become predicates.**  `used`/`reserved` are `Nat → Bool`
  per-frame predicates; the flat `free_bits` array (with its
  `order_offset` packing) is representation-level.  The semantic free
  state is `free : Nat → List Nat`, the per-order list of free block
  indices — the intrusive `heads`/links become the list (prepend is
  `push_free`, unlink is `remove_free`, list membership is
  `free_get`).
* **Widths are side conditions.**  Rust asserts `n` is a power of two and
  derives `max = n.trailing_zeros`; the model takes `max` as a field and
  the constructors used by the tests satisfy `n = 2^max`.  `usize::ilog2`
  is modeled by a fuel-structural `ilog2` (largest `k` with `2^k ≤ p`),
  and `trailing_zeros` by a fuel-structural `tz`; both reduce cleanly
  under `decide` without well-founded recursion.
* **Lazy initialization is modeled.**  The `initialized` flag gates
  `reserveRange`/`releaseRange` (Rust asserts pre-init) and drives
  `initLists`, which rebuilds the free lists from the maximal
  non-reserved runs via the greedy aligned decomposition of `free_run`
  (`ilog2` of the room, capped by the alignment `tz` and `max`).
  Failure paths commit the initialized state, mirroring Rust's in-place
  `initialize()` before the checks.
* **The 2000-op randomized test is not re-stated**; its invariants
  (no overlapping allocation, exact accounting, drain restores stats)
  are what the per-operation specs will target for arbitrary `n`.
-/
module

public import Mathlib

@[expose] public section

namespace Canq.Buddy

open Nat

/-- `frame_alloc::FrameError`. -/
inductive FrameError where
  | invalidFrame
  | reserved
  | notAllocated
  deriving DecidableEq, Repr

/-- Model state of `BuddyAllocator<W, F, O>`. -/
structure Allocator where
  /-- Frame count `n_frames` (a power of two in every use). -/
  n : Nat
  /-- Maximum order `n_frames.trailing_zeros`, carried as a field. -/
  max : Nat
  /-- Per-frame used bit (`used` word). -/
  used : Nat → Bool
  /-- Per-frame reserved bit (`reserved` word). -/
  reserved : Nat → Bool
  /-- Per-order free block lists (`heads` + links + `free_bits`). -/
  free : Nat → List Nat
  /-- `used_count`. -/
  usedCount : Nat
  /-- `reserved_count`. -/
  reservedCount : Nat
  /-- Lazy-init flag. -/
  initialized : Bool

/-- `BuddyAllocator::new` with the address arguments dropped. -/
def empty (n max : Nat) : Allocator :=
  { n := n, max := max, used := fun _ => false, reserved := fun _ => false,
    free := fun _ => [], usedCount := 0, reservedCount := 0, initialized := false }

/-- `allocated_frames`. -/
def allocatedFrames (rq : Allocator) : Nat := rq.usedCount

/-- `reserved_frames`. -/
def reservedFrames (rq : Allocator) : Nat := rq.reservedCount

/-- `free_frames`. -/
def freeFrames (rq : Allocator) : Nat := rq.n - rq.usedCount

section TrailingZeros

/-- Number of trailing zero bits (model of `usize::trailing_zeros`).
Fuel-structural so the kernel can reduce it; the `p = 0` case is never
consumed because `alignOrder` special-cases it. -/
def tzF : Nat → Nat → Nat
  | 0, _ => 0
  | fuel + 1, p =>
    if p = 0 then 0
    else if p % 2 = 0 then tzF fuel (p / 2) + 1
    else 0

def tz (p : Nat) : Nat := tzF (p + 1) p

/-- Model of `usize::ilog2`: the largest `k` with `2^k ≤ p`
(`ilog2 0 = 0` here; `free_run` only ever calls it on `end - p ≥ 1`). -/
def ilog2F : Nat → Nat → Nat
  | 0, _ => 0
  | fuel + 1, p => if p < 2 then 0 else ilog2F fuel (p / 2) + 1

def ilog2 (p : Nat) : Nat := ilog2F (p + 1) p

/-- `free_run`'s alignment cap: a block at frame `p` may not cross the
largest power-of-two divisor of `p` (`p = 0` is unaligned-constrained). -/
def alignOrder (p max : Nat) : Nat := if p = 0 then max else tz p

end TrailingZeros

section FreeLists

/-- `insert_free`'s merge loop, fuel-structural: while the buddy
(`b ^ 1`) at level `k` is free, unlink it and move up; then prepend `b`
at the final level.  Returns the updated per-order list function. -/
def insertFreeF (fuel : Nat) (free : Nat → List Nat) (max k b : Nat) :
    Nat → List Nat :=
  match fuel with
  | 0 => Function.update free k (b :: free k)
  | fuel' + 1 =>
    if k < max then
      let buddy := if b % 2 = 0 then b + 1 else b - 1
      if buddy ∈ free k then
        insertFreeF fuel' (Function.update free k ((free k).erase buddy)) max
          (k + 1) (b >>> 1)
      else Function.update free k (b :: free k)
    else Function.update free k (b :: free k)

/-- `insert_free`: coalesce upward, then `push_free` (prepend). -/
def insertFree (free : Nat → List Nat) (max k b : Nat) : Nat → List Nat :=
  insertFreeF (max + 1) free max k b

end FreeLists

section Init

/-- `free_run`'s greedy decomposition of one run `[s, e)` into
`(order, block)` pairs: at each position take the largest order capped by
the remaining size (`ilog2`), the alignment (`tz`), and `max`. -/
def decompStepF (fuel : Nat) (max : Nat) (p e : Nat) : List (Nat × Nat) :=
  match fuel with
  | 0 => []
  | fuel' + 1 =>
    if p < e then
      let o := min (ilog2 (e - p)) (min (alignOrder p max) max)
      (o, p >>> o) :: decompStepF fuel' max (p + (1 <<< o)) e
    else []

def decompRun (max : Nat) (s e : Nat) : List (Nat × Nat) :=
  decompStepF (e - s + 1) max s e

/-- `initialize`'s inner scan: the end of the maximal non-reserved run
starting at `p`. -/
def runEndF (fuel : Nat) (reserved : Nat → Bool) (n p : Nat) : Nat :=
  match fuel with
  | 0 => p
  | fuel' + 1 =>
    if p < n ∧ reserved p = false then runEndF fuel' reserved n (p + 1)
    else p

def runEnd (reserved : Nat → Bool) (n p : Nat) : Nat :=
  runEndF (n + 1) reserved n p

/-- All `(order, block)` pairs `initialize` would insert: every maximal
non-reserved run, greedily decomposed, left to right. -/
def blocksOfF (fuel : Nat) (reserved : Nat → Bool) (n max : Nat) (p : Nat) :
    List (Nat × Nat) :=
  match fuel with
  | 0 => []
  | fuel' + 1 =>
    if p < n then
      if reserved p = true then blocksOfF fuel' reserved n max (p + 1)
      else
        let e := runEnd reserved n p
        decompRun max p e ++ blocksOfF fuel' reserved n max e
    else []

def blocksOf (reserved : Nat → Bool) (n max : Nat) : List (Nat × Nat) :=
  blocksOfF (n + 1) reserved n max 0

/-- `initialize`: fold the decomposition through `insertFree` (so blocks
coalesce exactly as Rust's incremental inserts do) and set the flag. -/
def initLists (rq : Allocator) : Allocator :=
  if rq.initialized = true then rq
  else
    let blocks := blocksOf rq.reserved rq.n rq.max
    let free := blocks.foldl
      (fun fr ob => insertFree fr rq.max ob.1 ob.2) (fun _ => [])
    { rq with free := free, initialized := true }

end Init

section Reserve

/-- `reserve_range`: set reserved+used on `[min s n, min e n)`, counting
each bit once.  Rust asserts `¬initialized`; the model states that as a
theorem precondition. -/
def reserveRangeF (fuel : Nat) (rq : Allocator) (hi i : Nat) : Allocator :=
  match fuel with
  | 0 => rq
  | fuel' + 1 =>
    if i < hi then
      let rq1 : Allocator :=
        if rq.reserved i = true then rq
        else
          { rq with reserved := Function.update rq.reserved i true,
                    reservedCount := rq.reservedCount + 1 }
      let rq2 : Allocator :=
        if rq1.used i = true then rq1
        else
          { rq1 with used := Function.update rq1.used i true,
                     usedCount := rq1.usedCount + 1 }
      reserveRangeF fuel' rq2 hi (i + 1)
    else rq

def reserveRange (rq : Allocator) (s e : Nat) : Allocator :=
  reserveRangeF (rq.n + 1) rq (min e rq.n) (min s rq.n)

/-- `release_range`: the mirror, clearing bits and counts. -/
def releaseRangeF (fuel : Nat) (rq : Allocator) (hi i : Nat) : Allocator :=
  match fuel with
  | 0 => rq
  | fuel' + 1 =>
    if i < hi then
      let rq1 : Allocator :=
        if rq.reserved i = true
        then
          { rq with reserved := Function.update rq.reserved i false,
                    reservedCount := rq.reservedCount - 1 }
        else rq
      let rq2 : Allocator :=
        if rq1.used i = true
        then
          { rq1 with used := Function.update rq1.used i false,
                     usedCount := rq1.usedCount - 1 }
        else rq1
      releaseRangeF fuel' rq2 hi (i + 1)
    else rq

def releaseRange (rq : Allocator) (s e : Nat) : Allocator :=
  releaseRangeF (rq.n + 1) rq (min e rq.n) (min s rq.n)

end Reserve

section Alloc

/-- The first frame of `[i, i + count)` that is reserved or not used —
the error `free_order`'s validation scan returns, or `none` when every
frame is used and unreserved. -/
def firstBadF (fuel : Nat) (used reserved : Nat → Bool) (i hi : Nat) :
    Option FrameError :=
  match fuel with
  | 0 => none
  | fuel' + 1 =>
    if i < hi then
      if reserved i = true then some FrameError.reserved
      else if used i = true then firstBadF fuel' used reserved (i + 1) hi
      else some FrameError.notAllocated
    else none

def firstBad (used reserved : Nat → Bool) (i count : Nat) : Option FrameError :=
  firstBadF count used reserved i (i + count)

/-- `alloc_order`'s upward scan: the first level `≥ o` with a non-empty
free list, bounded by `max`. -/
def scanUpF (fuel : Nat) (free : Nat → List Nat) (max k : Nat) : Option Nat :=
  match fuel with
  | 0 => none
  | fuel' + 1 =>
    if k ≤ max then
      if free k = [] then scanUpF fuel' free max (k + 1) else some k
    else none

def scanUp (free : Nat → List Nat) (max o : Nat) : Option Nat :=
  scanUpF (max + 1) free max o

/-- `alloc_order`'s split loop: each level above `order` pushes the right
half `(b << 1) | 1` and keeps the left. -/
def splitDownF (fuel : Nat) (order : Nat) (free : Nat → List Nat) (k b : Nat) :
    Nat → List Nat :=
  match fuel with
  | 0 => free
  | fuel' + 1 =>
    if order < k then
      splitDownF fuel' order
        (Function.update free (k - 1) (((b <<< 1) ||| 1) :: free (k - 1)))
        (k - 1) (b <<< 1)
    else free

/-- `alloc_order`: initialize, scan, unlink the head block, split down to
`order`, mark the range used.  Returns the post-attempt state (the lazy
init is committed even on failure, mirroring Rust's in-place
`initialize()`) plus the optional start index. -/
def allocStep (rq : Allocator) (o : Nat) : Allocator × Option Nat :=
  let rq0 := initLists rq
  if o > rq0.max then (rq0, none)
  else
    match scanUp rq0.free rq0.max o with
    | none => (rq0, none)
    | some k =>
      match (rq0.free k).head? with
      | none => (rq0, none)
      | some b =>
        let free1 := Function.update rq0.free k ((rq0.free k).erase b)
        let free2 := splitDownF (k + 1) o free1 k b
        let start := b <<< k
        let count := 1 <<< o
        let used' := fun j =>
          if start ≤ j ∧ j < start + count then true else rq0.used j
        ({ rq0 with free := free2, used := used', usedCount := rq0.usedCount + count },
         some start)

/-- Rust's `usize::is_power_of_two`. -/
def isPow2 (c : Nat) : Bool := (c != 0) && ((c &&& (c - 1)) == 0)

/-- `alloc_contiguous`. -/
def allocContiguous (rq : Allocator) (cnt : Nat) : Allocator × Option Nat :=
  if cnt = 0 || cnt > rq.n || isPow2 cnt = false then (rq, none)
  else allocStep rq (tz cnt)

end Alloc

section Free

/-- `free_order`: initialize, validate (order/range/alignment, then the
per-frame reserved/used scan), clear the range, and coalesce via the same
`insertFree` the initializer uses. -/
def freeStep (rq : Allocator) (i o : Nat) : Allocator × Option FrameError :=
  let rq0 := initLists rq
  let count := 1 <<< o
  if o > rq0.max then (rq0, some FrameError.invalidFrame)
  else if i + count > rq0.n then (rq0, some FrameError.invalidFrame)
  else if i % count ≠ 0 then (rq0, some FrameError.invalidFrame)
  else
    match firstBad rq0.used rq0.reserved i count with
    | some err => (rq0, some err)
    | none =>
      let used' := fun j =>
        if i ≤ j ∧ j < i + count then false else rq0.used j
      let free' := insertFree rq0.free rq0.max o (i >>> o)
      ({ rq0 with used := used', usedCount := rq0.usedCount - count, free := free' },
       none)

/-- `free_contiguous`. -/
def freeContiguous (rq : Allocator) (start cnt : Nat) : Allocator × Option FrameError :=
  if cnt = 0 || isPow2 cnt = false then (rq, some FrameError.invalidFrame)
  else freeStep rq start (tz cnt)

end Free

section Examples

-- `reserveRange b64 0 64` plus the following `initLists` nest ~60-deep
-- recursions; the default `maxRecDepth` (512) is too small for the
-- resulting `decide` evaluations.
set_option maxRecDepth 4000

/-- The Rust test arena: 64 frames, max order 6 (`BuddyAllocator<1, 2, 7>`). -/
def b64 : Allocator := empty 64 6

/-- The exhaustion test's arena: 8 frames (created without reserves). -/
def b8 : Allocator := empty 8 3

/-- The Kani arena: 4 frames, max order 2 (`BuddyAllocator<1, 2, 3>`). -/
def b4 : Allocator := empty 4 2

/-- Mirrors the test helper `buddy()`: reserve boot frames `[0, 2)`. -/
def withReserve2 : Allocator := reserveRange b64 0 2

-- Mirrors `alloc_and_free_single_frame`.
def t1st : Allocator := (allocStep withReserve2 0).1
def t1st2 : Allocator := (freeStep t1st 2 0).1

example : (allocStep withReserve2 0).2 = some 2 := by decide
example : allocatedFrames t1st = 3 := by decide
example : (freeStep t1st 2 0).2 = none := by decide
example : allocatedFrames t1st2 = 2 := by decide
example : (freeStep t1st2 2 0).2 = some FrameError.notAllocated := by decide

-- Mirrors `contiguous_power_of_two_round_trip`.
def t2st : Allocator := (allocContiguous withReserve2 8).1
def t2st2 : Allocator := (freeContiguous t2st 8 8).1

example : (allocContiguous withReserve2 8).2 = some 8 := by decide
example : allocatedFrames t2st = 10 := by decide
example : (freeContiguous t2st 8 8).2 = none := by decide
example : allocatedFrames t2st2 = 2 := by decide
example : (allocContiguous t2st2 3).2 = none := by decide

-- Mirrors `split_and_merge_restores_stats`.
def t3st : Allocator := (allocStep withReserve2 4).1
def t3st2 : Allocator := (freeStep t3st 16 4).1

example : (allocStep withReserve2 4).2 = some 16 := by decide
example : freeFrames t3st = freeFrames withReserve2 - 16 := by decide
example : (freeStep t3st 16 4).2 = none := by decide
example : freeFrames t3st2 = freeFrames withReserve2 ∧
    allocatedFrames t3st2 = allocatedFrames withReserve2 ∧
    reservedFrames t3st2 = reservedFrames withReserve2 := by decide

-- Mirrors `release_boot_range_builds_coalesced_free_run`.
def t4 : Allocator := releaseRange (reserveRange b64 0 64) 0 8
def t4st : Allocator := (allocContiguous t4 8).1

example : (allocContiguous t4 8).2 = some 0 := by decide
example : (freeContiguous t4st 0 8).2 = none := by decide

-- Mirrors `reserved_frame_rejected`.
example : (freeStep withReserve2 0 0).2 = some FrameError.reserved := by decide
example : (freeStep t1st 1 0).2 = some FrameError.reserved := by decide

-- Mirrors `exhaustion_and_reuse` (n = 8, no reserves).
def t7a : Allocator := (allocStep b8 2).1
def t7b : Allocator := (allocStep t7a 2).1
def t7c : Allocator := (freeStep t7b 0 2).1
def t7d : Allocator := (freeStep t7c 4 2).1

example : (allocStep b8 2).2 = some 0 := by decide
example : (allocStep t7a 2).2 = some 4 := by decide
example : (allocStep t7b 2).2 = none := by decide
example : (freeStep t7b 0 2).2 = none := by decide
example : (freeStep t7c 4 2).2 = none := by decide
example : (allocStep t7d 2).2 = some 0 := by decide

-- Mirrors `odd_free_count_is_rejected`.
def t8st : Allocator := (allocContiguous withReserve2 4).1
def t8st2 : Allocator := (freeContiguous t8st 4 4).1

example : (allocContiguous withReserve2 4).2 = some 4 := by decide
example : (freeContiguous t8st 4 4).2 = none := by decide
example : (freeContiguous t8st2 4 4).2 = some FrameError.notAllocated := by decide

-- Mirrors the Kani scenario `reserved_frames_are_never_allocated` (n = 4).
def k4 : Allocator := reserveRange b4 0 2
def k4a : Allocator := (allocStep k4 0).1
def k4b : Allocator := (allocStep k4a 0).1
def k4c : Allocator := (freeStep k4a 2 0).1

example : (allocStep k4 0).2 = some 2 := by decide
example : (allocStep k4a 0).2 = some 3 := by decide
example : (allocStep k4b 0).2 = none := by decide
example : freeFrames k4b = 0 ∧ reservedFrames k4b = 2 := by decide
example : (freeStep k4a 2 0).2 = none := by decide
example : (freeStep k4c 2 0).2 = some FrameError.notAllocated := by decide
example : (freeStep k4c 0 0).2 = some FrameError.reserved := by decide

-- Mirrors the Kani scenario `split_and_merge_round_trip`.
def k4d : Allocator := (allocStep k4 1).1
def k4e : Allocator := (freeStep k4d 2 1).1

example : (allocStep k4 1).2 = some 2 := by decide
example : freeFrames k4d = freeFrames k4 - 2 := by decide
example : (freeStep k4d 2 1).2 = none := by decide
example : freeFrames k4e = freeFrames k4 ∧
    allocatedFrames k4e = allocatedFrames k4 := by decide

-- Mirrors the Kani scenario `release_builds_an_aligned_run`.
def k4r : Allocator := releaseRange (reserveRange b4 0 4) 0 4
def k4rs : Allocator := (allocContiguous k4r 4).1

example : (allocContiguous k4r 4).2 = some 0 := by decide
example : (freeContiguous k4rs 0 4).2 = none := by decide

end Examples

end Canq.Buddy