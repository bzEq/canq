/-
# Model of the generation-tagged task references.

Rust source: `common/src/task_ref.rs`.

The kernel packs a `(slot, generation)` pair into one atomic word so a
reference stored in an asynchronous structure (turnstile waiters, runqueue
links, futex owner handoff) can never silently alias a recycled task slot.
This file models the packing with `Nat` arithmetic and proves the laws
that make the encoding sound:

* `fromBits (toBits r) = r` for every well-formed handle;
* `toBits (fromBits bits) = bits` for every bit pattern the encoder can
  produce (`Encodable`);
* the encoding is injective on well-formed handles, and bumping a slot's
  generation changes its encoding (the stale-handle safety property).

The Rust field widths (`slot : u16`, `generation : u32`) appear as side
conditions in `WellFormed` rather than dependent types, which keeps later
modules easy to state.
-/
module

@[expose] public section

namespace Canq

/-- Model of `TaskRef { slot: u16, generation: u32 }`.  Fields are
unbounded `Nat`s; `WellFormed` below records the width constraints. -/
structure TaskRef where
  slot : Nat
  generation : Nat
deriving DecidableEq, Repr

/-- `TaskRef::NONE`, the sentinel handle with `slot == u16::MAX`. -/
def TaskRef.none : TaskRef := ⟨65535, 0⟩

/-- `TaskRef::is_none`: the slot field alone decides. -/
def TaskRef.isNone (r : TaskRef) : Prop := r.slot = 65535

instance instDecidableIsNone (r : TaskRef) : Decidable (r.isNone) := Nat.decEq r.slot 65535

/-- Well-formed handles: fields fit the Rust widths, and a sentinel-slot
handle is the canonical `NONE` (`TaskRef::NONE` has generation 0). -/
def TaskRef.WellFormed (r : TaskRef) : Prop :=
  r.slot < 65536 ∧ r.generation < 4294967296 ∧ (r.isNone → r = TaskRef.none)

/-- `TaskRef::to_bits`.  Rust ORs `generation << 32` with `slot + 1`;
since `slot + 1 < 2^32` the two fields never overlap, so `+` models the
bitwise OR exactly. -/
def TaskRef.toBits (r : TaskRef) : Nat :=
  if r.isNone then 0 else r.generation * 4294967296 + (r.slot + 1)

/-- `TaskRef::from_bits`.  Rust truncates to `u16` and subtracts one with
wrapping arithmetic; the inner `if` mirrors that wrap. -/
def TaskRef.fromBits (bits : Nat) : TaskRef :=
  if bits = 0 then
    TaskRef.none
  else
    { slot := if bits % 65536 = 0 then 65535 else bits % 65536 - 1
      generation := bits / 4294967296 }

/-- Bit patterns `toBits` can produce: zero (the `NONE` encoding), or the
encoding of a live handle. -/
def TaskRef.Encodable (bits : Nat) : Prop :=
  bits = 0 ∨ ∃ r : TaskRef, TaskRef.WellFormed r ∧ ¬ TaskRef.isNone r ∧ TaskRef.toBits r = bits

theorem TaskRef.ext {a b : TaskRef} (hslot : a.slot = b.slot)
    (hgen : a.generation = b.generation) : a = b := by
  cases a <;> cases b <;> simp_all

theorem TaskRef.fromBits_toBits (r : TaskRef) (h : r.WellFormed) :
    TaskRef.fromBits (TaskRef.toBits r) = r := by
  obtain ⟨hslot, _, hnone⟩ := h
  by_cases hn : r.isNone
  · -- The sentinel slot forces the canonical `NONE`; both sides reduce.
    have hr : r = TaskRef.none := hnone hn
    rw [hr]
    rfl
  · -- Live handle: the encoding is nonzero, the low half round-trips and
    -- the generation half is recovered by division.
    have hn' : r.slot ≠ 65535 := hn
    have hmod : (r.generation * 4294967296 + (r.slot + 1)) % 65536 = r.slot + 1 := by
      omega
    have hdiv : (r.generation * 4294967296 + (r.slot + 1)) / 4294967296 = r.generation := by
      omega
    have hto : r.toBits = r.generation * 4294967296 + (r.slot + 1) := by
      simp [TaskRef.toBits, hn]
    rw [hto]
    simp [TaskRef.fromBits, hmod, hdiv]

theorem TaskRef.toBits_fromBits {bits : Nat} (h : TaskRef.Encodable bits) :
    TaskRef.toBits (TaskRef.fromBits bits) = bits := by
  simp only [TaskRef.Encodable] at h
  rcases h with rfl | ⟨r, hr, _, hrb⟩
  · rfl
  · have h1 : TaskRef.fromBits (TaskRef.toBits r) = r := TaskRef.fromBits_toBits r hr
    rw [← hrb, h1]

/-- Two well-formed handles that encode to the same word are equal.  This
is the ABA safety property the generation tag buys: a recycled slot with a
new generation never aliases the old occupant. -/
theorem TaskRef.toBits_inj {a b : TaskRef} (ha : a.WellFormed) (hb : b.WellFormed)
    (h : a.toBits = b.toBits) : a = b := by
  obtain ⟨haslot, _, han⟩ := ha
  obtain ⟨hbslot, _, hbn⟩ := hb
  by_cases haN : a.isNone
  · by_cases hbN : b.isNone
    · -- Both are the canonical sentinel.
      have ha0 : a = TaskRef.none := han haN
      have hb0 : b = TaskRef.none := hbn hbN
      rw [ha0, hb0]
    · -- A none encodes to zero; a live handle encodes to at least one.
      have ha0 : a.toBits = 0 := by simp [TaskRef.toBits, haN]
      have hb1 : 1 ≤ b.toBits := by
        simp [TaskRef.toBits, hbN]
        omega
      rw [ha0] at h
      omega
  · by_cases hbN : b.isNone
    · -- Symmetric to the previous case.
      have hb0 : b.toBits = 0 := by simp [TaskRef.toBits, hbN]
      have ha1 : 1 ≤ a.toBits := by
        simp [TaskRef.toBits, haN]
        omega
      rw [hb0] at h
      omega
    · -- Both live: the low halves are `< 2^32`, so reducing modulo `2^32`
      -- recovers the slots, and the residual equation forces the
      -- generations to agree.
      have htoA : a.toBits = a.generation * 4294967296 + (a.slot + 1) := by
        simp [TaskRef.toBits, haN]
      have htoB : b.toBits = b.generation * 4294967296 + (b.slot + 1) := by
        simp [TaskRef.toBits, hbN]
      rw [htoA, htoB] at h
      have hslot : a.slot = b.slot := by
        have := congrArg (· % 4294967296) h
        omega
      have hgen : a.generation = b.generation := by
        rw [hslot] at h
        omega
      exact TaskRef.ext hslot hgen

/-- The safety property the generation tag buys, stated directly: a slot
reused with a bumped generation encodes to a different word, so a stale
handle stored before recycling can never alias the new occupant. -/
theorem TaskRef.toBits_ne_generation_bump (slot generation : Nat) (hslot : slot < 65535) :
    TaskRef.toBits ⟨slot, generation⟩ ≠ TaskRef.toBits ⟨slot, generation + 1⟩ := by
  intro h
  have hne : ¬(slot = 65535) := by omega
  simp [TaskRef.toBits, TaskRef.isNone, hne] at h
  omega

-- Mirrors the `common/src/task_ref.rs` unit tests.
example : TaskRef.toBits ⟨255, 9⟩ = 9 * 4294967296 + 256 := by decide
example : TaskRef.fromBits (TaskRef.toBits ⟨255, 9⟩) = ⟨255, 9⟩ := by decide
example : TaskRef.toBits TaskRef.none = 0 := by decide
example : TaskRef.fromBits 0 = TaskRef.none := by decide
example : TaskRef.toBits ⟨65534, 0⟩ ≠ TaskRef.toBits ⟨65534, 1⟩ := by decide

end Canq
