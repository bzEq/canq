/-
# Model of the per-priority FIFO runqueue.

Rust source: `kernel_core/src/runqueue.rs`.

The Rust `PriorityQueue<N>` keeps, per priority level, an intrusive
doubly-linked FIFO bucket (head/tail handles plus task-table `next`/`prev`
links) and one `nonempty : u32` bitmap whose bit `p` says bucket `p` is
occupied.  `highest()` is O(1): `31 - leading_zeros(nonempty)`; `pop` takes
the head of that bucket.  This model replaces the pointer machine with the
lists it walks (the same strategy as the turnstile model): a bucket is its
FIFO `List`, and the bitmap is the *derived* function `bitmap rq` — the
value Rust's `nonempty` field equals while the kernel maintains its
invariant.

Modeling decisions, stated up front:

* **Intrusive links are omitted.**  `next`/`prev`/`set_next`/`set_prev` and
  the `heads`/`tails` arrays carry no content beyond the bucket lists;
  unlinking is `List.eraseFirst`.
* **The bitmap is derived, not state.**  `bitmap rq` ORs in `1 <<< p` for
  every occupied level `p < 32` — the accumulated effect of Rust's
  `nonempty |= 1 << p`.  The model proves what the bitmap *means*
  (`testBit_bitmap`: bit `p` ⟺ level `p` occupied) and that Rust's O(1)
  `highest()` computation equals the semantic maximum occupied level
  (`highestB_eq_highest`, via `Nat.log2`).  Incremental maintenance of the
  u32 field (the `|=` / `&= !` updates) is bounded 32-bit state arithmetic:
  that layer stays with Kani plus review, as elsewhere in the stack.
* **u32 width becomes `Nat` with side conditions.**  Priorities are `Nat`
  with `p ≤ 31` hypotheses mirroring Rust's `assert!(p < N)`
  (`QUEUE_LEVELS = 32`); `bitmap_lt` proves the bitmap stays inside the u32
  range `< 2^32`.
* **Recorded priorities are accurate.**  Rust's `remove` trusts
  `O::priority(handle)` to locate the bucket.  The model locates the bucket
  by membership instead, which is equivalent under the kernel's invariant
  that a task is queued in at most one bucket (`Uniq`, preserved by every
  operation below).  Rust's stale-claim `false` return is modeled by
  `remove_of_not_member` (a no-op).
* **Tasks are opaque handles.**  Identity is `Nat` equality; the
  generation-tagged `TaskRef` encoding is proved in `Canq/TaskRef.lean`.

Proved here:

* operation specs: `enqueue_same`/`enqueue_ne`, `remove_of_mem`/
  `remove_of_not_member`/`remove_len`, and `Uniq` preservation
  (`uniq_enqueue`, `uniq_remove`, `uniq_popState`);
* scheduling contract: `highestScan_none_iff`/`highestScan_some_spec` make
  the top-down scan the maximum occupied level; `pop_spec` says `pop`
  returns a task of that maximum priority; `pop_first_of_two_pushes` /
  `pop_second_of_two_pushes` are the within-bucket FIFO law;
* bitmap bridge: `testBit_bitmap`, `bitmap_lt`, `bitmap_zero_iff`,
  `highestB_eq_highest` (Rust's `31 - leading_zeros` = semantic maximum)
  and `bucketEmpty_iff` (Rust's `bucket_empty`);
* the three Rust unit tests re-stated as `decide` examples.
-/
module

public import Mathlib
public import Canq.List

@[expose] public section

namespace Canq.Runqueue

open Nat

/-- Task handle.  The runqueue only compares handles for identity, so the
generation-tagged `TaskRef` payload is irrelevant here. -/
abbrev Task := Nat

/-- `QUEUE_LEVELS` from the Rust source: the highest representable priority. -/
def levels : Nat := 32

/-- Model state: the FIFO list of each priority level. -/
abbrev RQ := Nat → List Task

def empty : RQ := fun _ => []

/-- `PriorityQueue::push`: append `t` to the FIFO list of level `p`.  Rust
asserts `p < N` and that the task table already records priority `p`; the
bound reappears as `p ≤ levels - 1` hypotheses at the call sites that need
it. -/
def enqueue (rq : RQ) (t : Task) (p : Nat) : RQ :=
  Function.update rq p (rq p ++ [t])

/-- `PriorityQueue::remove`: unlink `t` from the bucket it is queued in
(the unique one under `Uniq`); a no-op when `t` is queued nowhere. -/
def remove (rq : RQ) (t : Task) : RQ :=
  fun q => if t ∈ rq q then (rq q).eraseFirst t else rq q

/-- Level `p` is occupied: its bucket holds a task. -/
def occupied (rq : RQ) (p : Nat) : Prop := rq p ≠ []

/-- `PriorityQueue::highest` as a top-down scan: the largest level `≤ n`
that is occupied, or `none`. -/
def highestScan (rq : RQ) : Nat → Option Nat
  | 0 => if rq 0 = [] then none else some 0
  | n + 1 => if rq (n + 1) = [] then highestScan rq n else some (n + 1)

/-- The semantic `highest()`: scan levels `levels - 1` down to `0`. -/
def highest? (rq : RQ) : Option Nat := highestScan rq (levels - 1)

/-- `PriorityQueue::pop`: the priority and head handle of the highest
occupied bucket, or `none` on the empty queue. -/
def pop (rq : RQ) : Option (Nat × Task) :=
  match highest? rq with
  | none => none
  | some p =>
    match (rq p).head? with
    | none => none
    | some t => some (p, t)

/-- The queue state after `pop` (Rust mutates in place; no-op when empty). -/
def popState (rq : RQ) : RQ :=
  match highest? rq with
  | none => rq
  | some p => Function.update rq p (rq p).tail

variable {rq : RQ} {t : Task} {p q : Nat} {v : List Task}

section Update

variable {rq : RQ} {p q : Nat} {v : List Task}

theorem update_same : Function.update rq p v p = v := by
  simp [Function.update]

theorem update_ne (h : q ≠ p) : Function.update rq p v q = rq q := by
  simp [Function.update, h]

end Update

section Ops

theorem empty_apply (q : Nat) : empty q = [] := rfl

theorem enqueue_same : (enqueue rq t p) p = rq p ++ [t] := update_same

theorem enqueue_ne (h : q ≠ p) : (enqueue rq t p) q = rq q := update_ne h

theorem occupied_enqueue_self : occupied (enqueue rq t p) p := by
  simp only [occupied, enqueue_same]
  intro h
  have hlen := congrArg List.length h
  simp at hlen

theorem occupied_enqueue_ne (h : q ≠ p) :
    occupied (enqueue rq t p) q ↔ occupied rq q := by
  simp only [occupied, enqueue_ne h]

theorem remove_apply (q : Nat) : (remove rq t) q =
    if t ∈ rq q then (rq q).eraseFirst t else rq q := rfl

theorem remove_of_mem (h : t ∈ rq p) : (remove rq t) p = (rq p).eraseFirst t := by
  simp [remove_apply, h]

theorem remove_of_not_member (h : ∀ q, t ∉ rq q) : remove rq t = rq := by
  funext q
  simp [remove_apply, h q]

theorem remove_len (h : t ∈ rq p) :
    ((remove rq t) p).length = (rq p).length - 1 := by
  rw [remove_of_mem h]
  exact List.length_eraseFirst_of_mem h

end Ops

section Highest

/-- `highest?` unfolds to the top-down scan over levels `0 .. levels - 1`. -/
theorem highest?_eq (rq : RQ) : highest? rq = highestScan rq (levels - 1) := rfl

/-- The scan returns `none` exactly when no level `≤ n` is occupied. -/
theorem highestScan_none_iff (rq : RQ) (n : Nat) :
    highestScan rq n = none ↔ ∀ p ≤ n, rq p = [] := by
  induction n with
  | zero =>
    by_cases hc : rq 0 = []
    · have hred : highestScan rq 0 = none := by simp [highestScan, hc]
      rw [hred]
      constructor
      · intro _ p hp
        have hp0 : p = 0 := by omega
        rw [hp0]
        exact hc
      · intro _
        rfl
    · have hred : highestScan rq 0 = some 0 := by simp [highestScan, hc]
      rw [hred]
      constructor
      · intro h
        cases h
      · intro h
        exfalso
        exact hc (h 0 (by omega))
  | succ n ih =>
    by_cases hc : rq (n + 1) = []
    · have hrw : highestScan rq (n + 1) = highestScan rq n := by
        simp [highestScan, hc]
      rw [hrw, ih]
      constructor
      · intro h p hp
        by_cases hpn : p ≤ n
        · exact h p hpn
        · have hpeq : p = n + 1 := by omega
          rw [hpeq]
          exact hc
      · intro h p hp
        exact h p (Nat.le_succ_of_le hp)
    · have hrw : highestScan rq (n + 1) = some (n + 1) := by
        simp [highestScan, hc]
      rw [hrw]
      constructor
      · intro h
        cases h
      · intro h
        exfalso
        exact hc (h (n + 1) (Nat.le_refl _))

/-- When the scan finds a level, that level is `≤ n`, occupied, and maximal
among occupied levels `≤ n`. -/
theorem highestScan_some_spec (rq : RQ) (n p : Nat) (h : highestScan rq n = some p) :
    p ≤ n ∧ rq p ≠ [] ∧ ∀ q ≤ n, rq q ≠ [] → q ≤ p := by
  induction n with
  | zero =>
    by_cases hc : rq 0 = []
    · have hred : highestScan rq 0 = none := by simp [highestScan, hc]
      rw [hred] at h
      cases h
    · have hred : highestScan rq 0 = some 0 := by simp [highestScan, hc]
      rw [hred] at h
      have hp0 : 0 = p := Option.some.inj h
      subst hp0
      refine ⟨by omega, hc, ?_⟩
      intro q hq0
      exact fun _ => hq0
  | succ n ih =>
    by_cases hc : rq (n + 1) = []
    · have hrw : highestScan rq (n + 1) = highestScan rq n := by
        simp [highestScan, hc]
      rw [hrw] at h
      obtain ⟨hp, hocc, hmax⟩ := ih h
      refine ⟨Nat.le_succ_of_le hp, hocc, ?_⟩
      intro q _ hqle
      by_cases hqn : q ≤ n
      · exact hmax q hqn hqle
      · have hqn' : q = n + 1 := by omega
        subst hqn'
        exfalso
        exact hqle hc
    · have hrw : highestScan rq (n + 1) = some (n + 1) := by
        simp [highestScan, hc]
      rw [hrw] at h
      have hpe : p = n + 1 := (Option.some.inj h).symm
      subst hpe
      refine ⟨Nat.le_refl _, hc, ?_⟩
      intro q hqle
      exact fun _ => hqle

/-- Existence form: the scan finds a level exactly when one `≤ n` is
occupied. -/
theorem highestScan_some_iff (rq : RQ) (n : Nat) :
    highestScan rq n ≠ none ↔ ∃ p ≤ n, rq p ≠ [] := by
  constructor
  · intro h
    by_cases hall : ∀ p ≤ n, rq p = []
    · exfalso
      exact h ((highestScan_none_iff rq n).mpr hall)
    · push Not at hall
      exact hall
  · rintro ⟨p, hp, hq⟩ h
    exact hq ((highestScan_none_iff rq n).mp h p hp)

theorem highest_none_iff (rq : RQ) :
    highest? rq = none ↔ ∀ p ≤ levels - 1, rq p = [] :=
  highestScan_none_iff rq (levels - 1)

theorem highest_some_iff (rq : RQ) :
    highest? rq ≠ none ↔ ∃ p ≤ levels - 1, rq p ≠ [] :=
  highestScan_some_iff rq (levels - 1)

theorem highest_spec (rq : RQ) {p : Nat} (h : highest? rq = some p) :
    p ≤ levels - 1 ∧ rq p ≠ [] ∧ ∀ q ≤ levels - 1, rq q ≠ [] → q ≤ p :=
  highestScan_some_spec rq (levels - 1) p h

end Highest

section Pop

theorem head?_eq_some_implies_mem {l : List Task} {a : Task}
    (h : l.head? = some a) : a ∈ l := by
  cases l with
  | nil => cases h
  | cons b l' =>
    simp [List.head?] at h
    subst h
    exact List.mem_cons.mpr (Or.inl rfl)

theorem pop_of_none (h : highest? rq = none) : pop rq = none := by
  simp [pop, h]

theorem pop_of_some_head (h : highest? rq = some p) (hhead : (rq p).head? = some t) :
    pop rq = some (p, t) := by
  simp [pop, h, hhead]

theorem pop_ne_none_of_highest_some (h : highest? rq = some p) : pop rq ≠ none := by
  have hocc : rq p ≠ [] := (highestScan_some_spec rq (levels - 1) p h).2.1
  have hne : (rq p).head? ≠ none := by
    cases hq : rq p with
    | nil => exact absurd hq hocc
    | cons b l' => simp [List.head?]
  obtain ⟨t, ht⟩ := Option.ne_none_iff_exists.mp hne
  rw [pop_of_some_head h ht.symm]
  intro hpop
  cases hpop

theorem pop_none_iff (rq : RQ) : pop rq = none ↔ highest? rq = none := by
  constructor
  · intro h
    by_cases hh : highest? rq = none
    · exact hh
    · exfalso
      obtain ⟨p, hp⟩ := Option.ne_none_iff_exists.mp hh
      exact pop_ne_none_of_highest_some hp.symm h
  · intro h
    exact pop_of_none h

/-- The scheduling contract: `pop` returns the head task of the highest
occupied level, and that level is the maximum priority in the queue. -/
theorem pop_spec (rq : RQ) {p t : Nat} (h : pop rq = some (p, t)) :
    p ≤ levels - 1 ∧ t ∈ rq p ∧ ∀ q ≤ levels - 1, rq q ≠ [] → q ≤ p := by
  have hhigh : highest? rq ≠ none := by
    intro hn
    rw [pop_of_none hn] at h
    cases h
  obtain ⟨p', hp'⟩ := Option.ne_none_iff_exists.mp hhigh
  have hp'' : highest? rq = some p' := hp'.symm
  obtain ⟨hp'le, hocc', hmax'⟩ := highestScan_some_spec rq (levels - 1) p' hp''
  have hne : (rq p').head? ≠ none := by
    intro hn
    have : pop rq = none := by simp [pop, hp'', hn]
    rw [this] at h
    cases h
  obtain ⟨t', ht'⟩ := Option.ne_none_iff_exists.mp hne
  have hpop : pop rq = some (p', t') := pop_of_some_head hp'' ht'.symm
  rw [hpop] at h
  have hEq : (p', t') = (p, t) := Option.some.inj h
  have hpe : p' = p := congrArg Prod.fst hEq
  have hte : t' = t := congrArg Prod.snd hEq
  refine ⟨by rw [← hpe]; exact hp'le, ?_, ?_⟩
  · rw [← hpe, ← hte]
    exact head?_eq_some_implies_mem ht'.symm
  · intro q hq hqle
    rw [← hpe]
    exact hmax' q hq hqle

theorem popState_of_none (h : highest? rq = none) : popState rq = rq := by
  simp [popState, h]

theorem popState_of_some (h : highest? rq = some p) :
    popState rq = Function.update rq p (rq p).tail := by
  simp [popState, h]

theorem pop_empty : pop empty = none :=
  pop_of_none (by rw [highest_none_iff]; intro p _; rfl)

end Pop

section FIFO

/-- After pushing two tasks into one (otherwise empty) level, that level is
the highest occupied one. -/
theorem highest_of_two_pushes (t1 t2 : Task) (p : Nat) (hp : p ≤ levels - 1) :
    highest? (enqueue (enqueue empty t1 p) t2 p) = some p := by
  have hSp : (enqueue (enqueue empty t1 p) t2 p) p = [t1, t2] := by
    rw [enqueue_same, enqueue_same, empty_apply]
    simp
  have hSe : ∀ q, q ≠ p → (enqueue (enqueue empty t1 p) t2 p) q = [] := by
    intro q hqp
    rw [enqueue_ne hqp, enqueue_ne hqp, empty_apply]
  have hne : highest? (enqueue (enqueue empty t1 p) t2 p) ≠ none := by
    rw [highest_some_iff]
    refine ⟨p, hp, ?_⟩
    rw [hSp]
    intro h
    cases h
  obtain ⟨p', hp'⟩ := Option.ne_none_iff_exists.mp hne
  obtain ⟨_, hocc', _⟩ := highestScan_some_spec _ (levels - 1) p' hp'.symm
  have hpe : p' = p := by
    by_cases hpp : p' = p
    · exact hpp
    · exfalso
      exact hocc' (hSe p' hpp)
  rw [hpe] at hp'
  exact hp'.symm

/-- Within-bucket FIFO, first half: the first of two pushes pops first. -/
theorem pop_first_of_two_pushes (t1 t2 : Task) (p : Nat) (hp : p ≤ levels - 1) :
    pop (enqueue (enqueue empty t1 p) t2 p) = some (p, t1) := by
  have hhigh := highest_of_two_pushes t1 t2 p hp
  have hSp : (enqueue (enqueue empty t1 p) t2 p) p = [t1, t2] := by
    rw [enqueue_same, enqueue_same, empty_apply]
    simp
  have hhead : ((enqueue (enqueue empty t1 p) t2 p) p).head? = some t1 := by
    rw [hSp]
    simp [List.head?]
  rw [pop_of_some_head hhigh hhead]

/-- Within-bucket FIFO, second half: after the first pop, the second push
is what comes out. -/
theorem pop_second_of_two_pushes (t1 t2 : Task) (p : Nat) (hp : p ≤ levels - 1) :
    pop (popState (enqueue (enqueue empty t1 p) t2 p)) = some (p, t2) := by
  have hhigh := highest_of_two_pushes t1 t2 p hp
  have hSp : (enqueue (enqueue empty t1 p) t2 p) p = [t1, t2] := by
    rw [enqueue_same, enqueue_same, empty_apply]
    simp
  have hSe : ∀ q, q ≠ p → (enqueue (enqueue empty t1 p) t2 p) q = [] := by
    intro q hqp
    rw [enqueue_ne hqp, enqueue_ne hqp, empty_apply]
  have hps : popState (enqueue (enqueue empty t1 p) t2 p) =
      Function.update (enqueue (enqueue empty t1 p) t2 p) p [t2] := by
    rw [popState_of_some hhigh, hSp]
    simp [List.tail]
  rw [hps]
  have hne : highest? (Function.update (enqueue (enqueue empty t1 p) t2 p) p [t2])
      ≠ none := by
    rw [highest_some_iff]
    refine ⟨p, hp, ?_⟩
    rw [update_same]
    intro h
    cases h
  obtain ⟨p', hp'⟩ := Option.ne_none_iff_exists.mp hne
  obtain ⟨_, hocc', _⟩ :=
    highestScan_some_spec _ (levels - 1) p' hp'.symm
  have hpe : p' = p := by
    by_cases hpp : p' = p
    · exact hpp
    · exfalso
      have : (Function.update (enqueue (enqueue empty t1 p) t2 p) p [t2]) p' = [] := by
        rw [update_ne hpp, hSe p' hpp]
      exact hocc' this
  rw [hpe] at hp'
  have hhead : ((Function.update (enqueue (enqueue empty t1 p) t2 p) p [t2]) p).head? =
      some t2 := by
    rw [update_same]
    simp [List.head?]
  rw [pop_of_some_head hp'.symm hhead]

end FIFO

section Uniq

/-- The kernel invariant behind `remove`: a task is queued in at most one
bucket.  Rust maintains it by unlinking before re-enqueueing; the model
preserves it through every operation. -/
def Uniq (rq : RQ) : Prop := ∀ t p q, t ∈ rq p → t ∈ rq q → p = q

theorem uniq_empty : Uniq empty := fun t p q h _ => absurd h (by simp [empty])

theorem uniq_enqueue (hu : Uniq rq) {t p : Nat} (ht : ∀ q, t ∉ rq q) :
    Uniq (enqueue rq t p) := by
  intro s a b ha hb
  by_cases hab : a = b
  · exact hab
  -- where a task sits after `enqueue`: in `rq`'s bucket, or it is `t`
  have hcase (x : Nat) (hx : s ∈ enqueue rq t p x) : s ∈ rq x ∨ x = p ∧ s = t := by
    by_cases hxp : x = p
    · subst hxp
      rw [enqueue_same] at hx
      rcases List.mem_append.mp hx with h1 | h2
      · exact Or.inl h1
      · exact Or.inr ⟨rfl, List.mem_singleton.mp h2⟩
    · exact Or.inl (by rwa [enqueue_ne hxp] at hx)
  rcases hcase a ha with ha1 | ⟨hap, hat⟩
  · rcases hcase b hb with hb1 | ⟨hbp, hbt⟩
    · exact absurd (hu s a b ha1 hb1) hab
    · exact absurd ha1 (by rw [hbt]; exact ht a)
  · rcases hcase b hb with hb1 | ⟨hbp, hbt⟩
    · exact absurd hb1 (by rw [hat]; exact ht b)
    · exact hap.trans hbp.symm

theorem uniq_remove (hu : Uniq rq) (t : Task) : Uniq (remove rq t) := by
  intro s a b ha hb
  have ha' : s ∈ rq a := by
    rw [remove_apply] at ha
    by_cases h : t ∈ rq a
    · simp [h] at ha
      exact List.mem_of_mem_eraseFirst ha
    · simp [h] at ha
      exact ha
  have hb' : s ∈ rq b := by
    rw [remove_apply] at hb
    by_cases h : t ∈ rq b
    · simp [h] at hb
      exact List.mem_of_mem_eraseFirst hb
    · simp [h] at hb
      exact hb
  exact hu s a b ha' hb'

theorem uniq_popState (hu : Uniq rq) : Uniq (popState rq) := by
  intro s a b ha hb
  by_cases hnone : highest? rq = none
  · have : popState rq = rq := popState_of_none hnone
    rw [this] at ha hb
    exact hu s a b ha hb
  · obtain ⟨p, hp⟩ := Option.ne_none_iff_exists.mp hnone
    have hps : popState rq = Function.update rq p (rq p).tail :=
      popState_of_some hp.symm
    rw [hps] at ha hb
    have ha' : s ∈ rq a := by
      by_cases hap : a = p
      · subst hap
        rw [update_same] at ha
        exact List.mem_of_mem_tail ha
      · rw [update_ne hap] at ha
        exact ha
    have hb' : s ∈ rq b := by
      by_cases hbp : b = p
      · subst hbp
        rw [update_same] at hb
        exact List.mem_of_mem_tail hb
      · rw [update_ne hbp] at hb
        exact hb
    by_cases hap : a = p
    · by_cases hbp : b = p
      · exact hap.trans hbp.symm
      · exfalso
        have hsp : s ∈ rq p := by rw [← hap]; exact ha'
        exact hbp (hu s p b hsp hb').symm
    · by_cases hbp : b = p
      · exfalso
        have hsb : s ∈ rq p := by rw [← hbp]; exact hb'
        exact hap (hu s a p ha' hsb)
      · exact hu s a b ha' hb'

end Uniq

section Bitmap

/-- One accumulation step of Rust's `nonempty |= 1 << p`: set bit `p` when
level `p` is occupied. -/
def bitmapStep (b : Nat) (p : Nat) (rq : RQ) : Nat :=
  if rq p = [] then b else b ||| (1 <<< p)

/-- Accumulate the bitmap over levels `0 .. n - 1`. -/
def bitmapUpTo (rq : RQ) : Nat → Nat
  | 0 => 0
  | n + 1 => bitmapStep (bitmapUpTo rq n) n rq

/-- The bitmap: the value of Rust's `nonempty` field, accumulated over all
`levels` buckets.  OR is commutative and idempotent, so the accumulation
order does not matter. -/
def bitmap (rq : RQ) : Nat := bitmapUpTo rq levels

theorem bitmapUpTo_zero (rq : RQ) : bitmapUpTo rq 0 = 0 := rfl

theorem bitmapUpTo_succ (rq : RQ) (n : Nat) :
    bitmapUpTo rq (n + 1) = bitmapStep (bitmapUpTo rq n) n rq := rfl

theorem bool_or_eq_true (a b : Bool) : (a || b) = true ↔ a = true ∨ b = true := by
  cases a <;> cases b <;> simp

/-- Bit `q` of `2 ^ p` is set exactly at `q = p`. -/
theorem testBit_two_pow (p : Nat) : ∀ q, testBit (2 ^ p) q = true ↔ q = p := by
  induction p with
  | zero =>
    intro q
    have h1 : (2 : Nat) ^ 0 = Nat.bit true 0 := by
      rw [Nat.bit_true_apply]
      decide
    rw [h1]
    cases q with
    | zero => rw [Nat.testBit_bit_zero]; simp
    | succ j =>
      rw [Nat.testBit_bit_succ, Nat.zero_testBit]
      simp
  | succ p ih =>
    intro q
    have h2 : (2 : Nat) ^ (p + 1) = Nat.bit false (2 ^ p) := by
      rw [Nat.bit_false_apply, Nat.pow_succ]
      exact Nat.mul_comm _ _
    rw [h2]
    cases q with
    | zero => rw [Nat.testBit_bit_zero]; simp
    | succ j =>
      rw [Nat.testBit_bit_succ, ih]
      omega

/-- Bit `p` of `1 <<< q` is set exactly at `p = q`. -/
theorem testBit_one_shiftLeft (q p : Nat) : testBit (1 <<< q) p = true ↔ p = q := by
  rw [Nat.shiftLeft_eq, Nat.one_mul]
  exact testBit_two_pow q p

/-- The bitmap spec: bit `p` of `bitmapUpTo rq n` is set exactly when level
`p < n` is occupied. -/
theorem testBit_bitmapUpTo (rq : RQ) (n : Nat) :
    ∀ p, testBit (bitmapUpTo rq n) p = true ↔ p < n ∧ rq p ≠ [] := by
  induction n with
  | zero =>
    intro p
    constructor
    · intro h
      rw [bitmapUpTo_zero, Nat.zero_testBit] at h
      exact Bool.noConfusion h
    · intro h
      exfalso
      omega
  | succ n ih =>
    intro p
    rw [bitmapUpTo_succ]
    by_cases hc : rq n = []
    · have hstep : bitmapStep (bitmapUpTo rq n) n rq = bitmapUpTo rq n := by
        simp [bitmapStep, hc]
      rw [hstep, ih]
      constructor
      · rintro ⟨hpn, hocc⟩
        by_cases hpeq : p = n
        · exfalso
          rw [hpeq] at hocc
          exact hocc hc
        · exact ⟨by omega, hocc⟩
      · rintro ⟨hpn, hocc⟩
        by_cases hpeq : p = n
        · exfalso
          rw [hpeq] at hocc
          exact hocc hc
        · exact ⟨by omega, hocc⟩
    · have hstep : bitmapStep (bitmapUpTo rq n) n rq =
          bitmapUpTo rq n ||| (1 <<< n) := by
        simp [bitmapStep, hc]
      rw [hstep, Nat.testBit_lor, bool_or_eq_true, ih, testBit_one_shiftLeft]
      constructor
      · rintro (⟨hpn, hocc⟩ | hpeq)
        · exact ⟨by omega, hocc⟩
        · rw [hpeq]
          exact ⟨Nat.lt_succ_self n, hc⟩
      · rintro ⟨hpn, hocc⟩
        by_cases hpeq : p = n
        · exact Or.inr hpeq
        · exact Or.inl ⟨by omega, hocc⟩

/-- The bitmap spec for the full 32-level queue. -/
theorem testBit_bitmap (rq : RQ) (p : Nat) :
    testBit (bitmap rq) p = true ↔ p < levels ∧ rq p ≠ [] :=
  testBit_bitmapUpTo rq levels p

theorem testBit_bitmap_false (rq : RQ) (p : Nat) :
    testBit (bitmap rq) p = false ↔ ¬(p < levels ∧ rq p ≠ []) := by
  rw [Bool.eq_false_iff]
  exact (testBit_bitmap rq p).not

/-- The bitmap stays inside the u32 range, matching Rust's `nonempty : u32`. -/
theorem bitmap_lt (rq : RQ) : bitmap rq < 2 ^ levels := by
  apply Nat.lt_of_testBit (i := levels)
  · rw [testBit_bitmap_false]
    intro h
    omega
  · rw [testBit_two_pow]
  · intro j hj
    have h1 : testBit (bitmap rq) j = false := by
      rw [testBit_bitmap_false]
      intro h
      omega
    have h2 : testBit (2 ^ levels) j = false := by
      rw [Bool.eq_false_iff]
      intro h
      rw [testBit_two_pow] at h
      omega
    rw [h1, h2]

/-- The bitmap is zero exactly when no level is occupied. -/
theorem bitmap_zero_iff (rq : RQ) : bitmap rq = 0 ↔ ∀ p < levels, rq p = [] := by
  constructor
  · intro h p hp
    by_cases hocc : rq p ≠ []
    · exfalso
      have hbt : testBit (bitmap rq) p = true := (testBit_bitmap rq p).mpr ⟨hp, hocc⟩
      rw [h] at hbt
      exact Bool.noConfusion ((Nat.zero_testBit p).symm.trans hbt)
    · exact Classical.not_not.mp hocc
  · intro h
    apply Nat.zero_of_testBit_eq_false
    intro i
    rw [testBit_bitmap_false]
    intro hi
    by_cases hil : i < levels
    · exact hi.2 (h i hil)
    · exact absurd hi.1 hil

/-- Rust's `highest()`, computed from the bitmap: `none` on the empty queue,
`Nat.log2 bitmap` (= `31 - leading_zeros`) otherwise. -/
def highestB (rq : RQ) : Option Nat :=
  if bitmap rq = 0 then none else some (Nat.log2 (bitmap rq))

theorem highestB_none_iff (rq : RQ) :
    highestB rq = none ↔ ∀ p < levels, rq p = [] := by
  constructor
  · intro h
    by_cases hb : bitmap rq = 0
    · exact (bitmap_zero_iff rq).mp hb
    · exfalso
      have hred : highestB rq = some (Nat.log2 (bitmap rq)) := by
        simp [highestB, hb]
      rw [hred] at h
      cases h
  · intro h
    have hb : bitmap rq = 0 := (bitmap_zero_iff rq).mpr h
    simp [highestB, hb]

/-- **The bridge.**  Rust's O(1) `highest()` — the `31 - leading_zeros`
computation over the `nonempty` bitmap — equals the semantic maximum
occupied level computed by the top-down scan. -/
theorem highestB_eq_highest (rq : RQ) : highestB rq = highest? rq := by
  by_cases hhigh : highest? rq = none
  · have hscan : ∀ p ≤ levels - 1, rq p = [] :=
      (highestScan_none_iff rq (levels - 1)).mp hhigh
    have hb0 : bitmap rq = 0 :=
      (bitmap_zero_iff rq).mpr (fun p hp => hscan p (by
        have h32 : levels = 32 := rfl
        omega))
    simp [highestB, hb0, hhigh]
  · obtain ⟨p, hp⟩ := Option.ne_none_iff_exists.mp hhigh
    have hp' : highest? rq = some p := hp.symm
    obtain ⟨hp31, hocc, hmaxq⟩ := highestScan_some_spec rq (levels - 1) p hp'
    have h32 : levels = 32 := rfl
    have hbp : testBit (bitmap rq) p = true :=
      (testBit_bitmap rq p).mpr ⟨by omega, hocc⟩
    have hb0 : bitmap rq ≠ 0 := by
      intro h
      rw [h] at hbp
      exact Bool.noConfusion ((Nat.zero_testBit p).symm.trans hbp)
    obtain ⟨i, hbi, hbim⟩ := Nat.exists_most_significant_bit hb0
    have hispec := (testBit_bitmap rq i).mp hbi
    have hi_occ : rq i ≠ [] := hispec.2
    have hi_lt : i < levels := hispec.1
    have hip : i ≤ p := hmaxq i (by omega) hi_occ
    have hpi : p ≤ i := by
      by_cases hle : p ≤ i
      · exact hle
      · exfalso
        have hfalse := hbim p (by omega)
        rw [hfalse] at hbp
        exact Bool.noConfusion hbp
    -- the most significant bit pins `Nat.log2` between its powers
    have hlog : Nat.log2 (bitmap rq) = i := by
      rw [Nat.log2_eq_log_two]
      apply Nat.log_eq_of_pow_le_of_lt_pow
      · by_cases hlt : bitmap rq < 2 ^ i
        · exfalso
          have hfalse := Nat.testBit_eq_false_of_lt hlt
          rw [hfalse] at hbi
          exact Bool.noConfusion hbi
        · exact not_lt.mp hlt
      · apply Nat.lt_of_testBit (i + 1)
        · exact hbim (i + 1) (Nat.lt_succ_self i)
        · rw [testBit_two_pow]
        · intro j hj
          have h1 : testBit (bitmap rq) j = false := hbim j (by omega)
          have h2 : testBit (2 ^ (i + 1)) j = false := by
            rw [Bool.eq_false_iff]
            intro h
            rw [testBit_two_pow] at h
            omega
          rw [h1, h2]
    have hpeq : p = i := Nat.le_antisymm hpi hip
    simp [highestB, hb0, hlog, hpeq, hp']

/-- Rust's `bucket_empty(p)`: `nonempty & (1 << p) == 0` exactly when bucket
`p` is empty. -/
theorem bucketEmpty_iff (rq : RQ) (p : Nat) (hp : p < levels) :
    (bitmap rq &&& (1 <<< p) = 0) ↔ rq p = [] := by
  constructor
  · intro h
    by_cases hocc : rq p ≠ []
    · exfalso
      have hbt : testBit (bitmap rq &&& (1 <<< p)) p = true := by
        rw [Nat.testBit_land]
        have h1 : testBit (bitmap rq) p = true := (testBit_bitmap rq p).mpr ⟨hp, hocc⟩
        have h2 : testBit (1 <<< p) p = true := (testBit_one_shiftLeft p p).mpr rfl
        simp [h1, h2]
      rw [h] at hbt
      exact Bool.noConfusion ((Nat.zero_testBit p).symm.trans hbt)
    · exact Classical.not_not.mp hocc
  · intro h
    apply Nat.zero_of_testBit_eq_false
    intro k
    rw [Nat.testBit_land]
    by_cases hkp : k = p
    · rw [hkp]
      have h1 : testBit (bitmap rq) p = false := by
        rw [testBit_bitmap_false]
        intro hconj
        exact hconj.2 h
      simp [h1]
    · have h2 : testBit (1 <<< p) k = false := by
        rw [Bool.eq_false_iff]
        intro hk
        rw [testBit_one_shiftLeft] at hk
        exact hkp hk
      simp [h2]

end Bitmap

section Examples

-- Slot numbers double as handles, mirroring the Rust test's `task(slot, prio)`.

/-- Mirrors `fifo_within_bucket_and_highest_first`. -/
def q3 : RQ :=
  enqueue (enqueue (enqueue empty 0 1) 1 3) 2 3

example : q3 1 = [0] := by decide
example : q3 3 = [1, 2] := by decide
example : highest? q3 = some 3 := by decide
example : bitmap q3 = 0b1010 := by decide
example : Nat.log2 (bitmap q3) = 3 := by decide
example : highestB q3 = some 3 := by decide
example : pop q3 = some (3, 1) := by decide
example : pop (popState q3) = some (3, 2) := by decide
example : pop (popState (popState q3)) = some (1, 0) := by decide
example : pop (popState (popState (popState q3))) = none := by decide
example : highest? (popState (popState (popState q3))) = none := by decide

/-- Mirrors `remove_updates_links_and_bitmap`. -/
def qa : RQ := enqueue (enqueue (enqueue empty 0 3) 1 3) 2 3

example : qa 3 = [0, 1, 2] := by decide

def qb : RQ := remove qa 1

example : qb 3 = [0, 2] := by decide
example : highest? qb = some 3 := by decide
example : bitmap qb = 0b1000 := by decide

def qc : RQ := remove (remove (remove qa 0) 1) 2

example : qc 3 = [] := by decide
example : highest? qc = none := by decide
example : bitmap qc = 0 := by decide
example : highestB qc = none := by decide

/-- Mirrors `move_between_buckets`. -/
def qm : RQ := remove (enqueue empty 0 3) 0

example : qm 3 = [] := by decide
example : highest? qm = none := by decide
example : bitmap qm = 0 := by decide

def qm2 : RQ := enqueue qm 0 3

example : qm2 3 = [0] := by decide
example : highest? qm2 = some 3 := by decide
example : bitmap qm2 = 0b1000 := by decide
example : pop qm2 = some (3, 0) := by decide

end Examples

end Canq.Runqueue