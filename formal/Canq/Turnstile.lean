/-
# Model of the PI turnstile queue.

Rust source: `kernel_core/src/turnstile.rs`.

A turnstile owns the current owner plus a waiter list.  The Rust struct
keeps an intrusive head pointer and a separate `count` field, and every
walk is defensively bounded by `steps >= self.count` against malformed
(or cyclic) lists.  This model replaces the pointer machine with the list
it walks: `count` is the list length, and the well-formedness the step
bounds assume (distinct handles, no cycles) is the `Nodup` side condition
below.  The task-table side effects (`set_next`, `set_waiting`) are
bookkeeping the model omits.

Proved here:

* `enqueue` / `eraseWaiter` / `reset` preserve distinctness and the count
  relationship (`enqueue_nodup`, `enqueue_count`, `eraseWaiter_count`);
* `eraseWaiter` returns true exactly when the waiter was queued
  (`eraseWaiter_true_iff`) with the membership spec `eraseWaiter_mem`;
* `best?` returns a queued waiter whose `WaiterOrder` key no other queued
  waiter precedes (`best?_spec`), the minimum contract of the Rust
  `best()`; it is `none` exactly on empty queues (`best?_none`,
  `best?_some`);
* `maxPriority` is the maximum queued priority (`maxPriority_ge`,
  `maxPriority_attains`).
-/
module

public import Canq.List
public import Canq.WaiterOrder

@[expose] public section

namespace Canq

/-- Model of `Turnstile<Orders>`: the owner slot plus the waiter list in
queue order (head of the list = most recently enqueued, matching the Rust
push-to-front). -/
structure Turnstile (Handle : Type) where
  owner : Option Handle
  waiters : List Handle
  deriving DecidableEq

/-- `Turnstile::enqueue` / `enqueue_at`: push onto the front of the waiter
list. -/
def Turnstile.enqueue (ts : Turnstile Handle) (h : Handle) : Turnstile Handle :=
  { ts with waiters := h :: ts.waiters }

/-- `Turnstile::remove`: unlink `h` when it is queued, mirroring the Rust
`bool` result.  The Rust version also clears the removed node's links; the
model only needs the queue content. -/
def Turnstile.eraseWaiter [DecidableEq Handle] (ts : Turnstile Handle) (h : Handle) :
    Bool × Turnstile Handle :=
  if h ∈ ts.waiters then
    (true, { ts with waiters := List.eraseFirst ts.waiters h })
  else
    (false, ts)

/-- `Turnstile::reset`: drop every waiter and release the owner. -/
def Turnstile.reset (ts : Turnstile Handle) : Turnstile Handle :=
  { ts with owner := none, waiters := [] }

section Best

variable {Handle : Type}

/-- One step of the Rust `best()` walk: keep the earlier of the two keys.
`before` is strict, so the first-queued waiter wins equal keys, exactly
like the Rust `map_or(true, ...)` comparison. -/
def Turnstile.bestStep (key : Handle → WaiterOrder) (best : Option Handle) (w : Handle) :
    Option Handle :=
  match best with
  | none => some w
  | some b => some (if WaiterOrder.before (key w) (key b) then w else b)

/-- `acc` is the strict minimum of `processed` under `key`, or `none`
exactly when `processed` is empty. -/
def Turnstile.bestInv (key : Handle → WaiterOrder) (processed : List Handle)
    (acc : Option Handle) : Prop :=
  (acc = none ∧ processed = []) ∨
    ∃ b, acc = some b ∧ b ∈ processed ∧ ∀ w ∈ processed, ¬ WaiterOrder.before (key w) (key b)

/-- `Turnstile::best`: the waiter with the highest effective priority,
FIFO on equal priority.  `key` models the task-table reads
`Orders::priority` / `Orders::ticket`. -/
def Turnstile.best? (ts : Turnstile Handle) (key : Handle → WaiterOrder) : Option Handle :=
  List.foldl (Turnstile.bestStep key) none ts.waiters

theorem Turnstile.bestStep_inv (key : Handle → WaiterOrder) (x : Handle)
    (processed : List Handle) (acc : Option Handle)
    (h : Turnstile.bestInv key processed acc) :
    Turnstile.bestInv key (processed ++ [x]) (Turnstile.bestStep key acc x) := by
  rcases h with ⟨rfl, hrfl⟩ | ⟨b, hb, hbin, hmin⟩
  · -- Empty prefix: the step starts a new minimum.
    have hstep : Turnstile.bestStep key none x = some x := rfl
    rw [hstep]
    refine Or.inr ⟨x, rfl, by simp, ?_⟩
    intro w hw hwx
    rcases List.mem_append.mp hw with hw | hw
    · rw [hrfl] at hw
      cases hw
    · simp at hw
      subst hw
      exact WaiterOrder.before_irrefl _ hwx
  · subst hb
    by_cases hbx : WaiterOrder.before (key x) (key b)
    · -- x precedes the old minimum: x becomes the new minimum.
      have hstep : Turnstile.bestStep key (some b) x = some x := by
        simp [Turnstile.bestStep, hbx]
      rw [hstep]
      refine Or.inr ⟨x, rfl, by simp, ?_⟩
      intro w hw hwx
      rcases List.mem_append.mp hw with hw | hw
      · exact hmin w hw (WaiterOrder.before_trans hwx hbx)
      · simp at hw
        subst hw
        exact WaiterOrder.before_irrefl _ hwx
    · -- x does not precede: keep the old minimum.
      have hstep : Turnstile.bestStep key (some b) x = some b := by
        simp [Turnstile.bestStep, hbx]
      rw [hstep]
      refine Or.inr ⟨b, rfl, List.mem_append.mpr (Or.inl hbin), ?_⟩
      intro w hw hwb
      rcases List.mem_append.mp hw with hw | hw
      · exact hmin w hw hwb
      · simp at hw
        subst hw
        exact hbx hwb

theorem Turnstile.bestInv_foldl (key : Handle → WaiterOrder) :
    ∀ (rest processed : List Handle) (acc : Option Handle),
      Turnstile.bestInv key processed acc →
      Turnstile.bestInv key (processed ++ rest)
        (List.foldl (Turnstile.bestStep key) acc rest) := by
  intro rest
  induction rest with
  | nil =>
    intro processed acc h
    simpa using h
  | cons r rs ih =>
    intro processed acc h
    have h1 : Turnstile.bestInv key (processed ++ [r]) (Turnstile.bestStep key acc r) :=
      Turnstile.bestStep_inv key r processed acc h
    have h2 := ih (processed ++ [r]) (Turnstile.bestStep key acc r) h1
    have happ : processed ++ [r] ++ rs = processed ++ (r :: rs) := List.append_assoc _ _ _
    have hfold : List.foldl (Turnstile.bestStep key) acc (r :: rs) =
        List.foldl (Turnstile.bestStep key) (Turnstile.bestStep key acc r) rs :=
      List.foldl_cons
    rw [← happ, hfold]
    exact h2

theorem Turnstile.bestInv_get {key : Handle → WaiterOrder} {processed : List Handle}
    {acc : Option Handle} {b : Handle} (h : Turnstile.bestInv key processed acc)
    (hacc : acc = some b) :
    b ∈ processed ∧ ∀ w ∈ processed, ¬ WaiterOrder.before (key w) (key b) := by
  rcases h with ⟨rfl, _⟩ | ⟨b', hb', hbin, hmin⟩
  · cases hacc
  · subst hb'
    have hbb : b' = b := Option.some.inj hacc
    subst hbb
    exact ⟨hbin, hmin⟩

theorem Turnstile.bestInv_waiters (ts : Turnstile Handle) (key : Handle → WaiterOrder) :
    Turnstile.bestInv key ts.waiters (ts.best? key) :=
  Turnstile.bestInv_foldl key ts.waiters [] none (Or.inl ⟨rfl, rfl⟩)

theorem Turnstile.best?_spec (ts : Turnstile Handle) (key : Handle → WaiterOrder) :
    ∀ b, ts.best? key = some b →
      b ∈ ts.waiters ∧ ∀ w ∈ ts.waiters, ¬ WaiterOrder.before (key w) (key b) :=
  fun _b hb => Turnstile.bestInv_get (Turnstile.bestInv_waiters ts key) hb

theorem Turnstile.best?_none (ts : Turnstile Handle) (key : Handle → WaiterOrder)
    (h : ts.waiters = []) : ts.best? key = none := by
  simp [Turnstile.best?, h]

theorem Turnstile.best?_some (ts : Turnstile Handle) (key : Handle → WaiterOrder)
    (h : ts.waiters ≠ []) : ∃ b, ts.best? key = some b := by
  rcases Turnstile.bestInv_waiters ts key with
    ⟨_, hnil⟩ | ⟨b, hbacc, _, _⟩
  · exact absurd hnil h
  · exact ⟨b, hbacc⟩

end Best

section MaxPriority

variable {Handle : Type}

def Turnstile.prioStep (key : Handle → WaiterOrder) (m : Nat) (w : Handle) : Nat :=
  max m (key w).prio

/-- `Turnstile::max_priority`: the highest effective priority currently
queued (0 when empty, matching the Rust `best = 0u8` seed). -/
def Turnstile.maxPriority (ts : Turnstile Handle) (key : Handle → WaiterOrder) : Nat :=
  List.foldl (Turnstile.prioStep key) 0 ts.waiters

theorem Turnstile.foldl_prioStep_bounds (key : Handle → WaiterOrder) :
    ∀ (l : List Handle) (acc : Nat),
      acc ≤ List.foldl (Turnstile.prioStep key) acc l ∧
      ∀ w ∈ l, (key w).prio ≤ List.foldl (Turnstile.prioStep key) acc l := by
  intro l
  induction l with
  | nil =>
    intro acc
    exact ⟨Nat.le_refl acc, fun w hw => by cases hw⟩
  | cons y ys ih =>
    intro acc
    have hfold : List.foldl (Turnstile.prioStep key) acc (y :: ys) =
        List.foldl (Turnstile.prioStep key) (max acc (key y).prio) ys := by
      simp [List.foldl_cons, Turnstile.prioStep]
    obtain ⟨ih1, ih2⟩ := ih (max acc (key y).prio)
    constructor
    · rw [hfold]
      omega
    · intro w hw
      rcases List.mem_cons.mp hw with rfl | hw
      · rw [hfold]
        omega
      · exact ih2 w hw

theorem Turnstile.foldl_prioStep_spec (key : Handle → WaiterOrder) :
    ∀ (l : List Handle) (acc : Nat),
      (∃ w ∈ l, (key w).prio = List.foldl (Turnstile.prioStep key) acc l) ∨
      (List.foldl (Turnstile.prioStep key) acc l = acc ∧ ∀ w ∈ l, (key w).prio ≤ acc) := by
  intro l
  induction l with
  | nil =>
    intro acc
    exact Or.inr ⟨rfl, fun w hw => by cases hw⟩
  | cons y ys ih =>
    intro acc
    have hfold : List.foldl (Turnstile.prioStep key) acc (y :: ys) =
        List.foldl (Turnstile.prioStep key) (max acc (key y).prio) ys := by
      simp [List.foldl_cons, Turnstile.prioStep]
    rw [hfold]
    rcases ih (max acc (key y).prio) with ⟨w, hw, heq⟩ | ⟨hfold', hle⟩
    · exact Or.inl ⟨w, List.mem_cons.mpr (Or.inr hw), heq⟩
    · by_cases hle' : acc ≤ (key y).prio
      · -- The new element dominates: its priority is attained.
        have hmax : max acc (key y).prio = (key y).prio := Nat.max_eq_right hle'
        rw [hmax] at hfold'
        rw [hmax]
        exact Or.inl ⟨y, List.mem_cons.mpr (Or.inl rfl), hfold'.symm⟩
      · -- The accumulator dominates: the fold stays `acc` and bounds
        -- every queued priority.
        have hmax : max acc (key y).prio = acc := Nat.max_eq_left (Nat.le_of_not_le hle')
        rw [hmax] at hfold' hle ⊢
        refine Or.inr ⟨hfold', ?_⟩
        intro w hw
        rcases List.mem_cons.mp hw with rfl | hw
        · exact Nat.le_of_not_le hle'
        · exact hle w hw

theorem Turnstile.maxPriority_ge (ts : Turnstile Handle) (key : Handle → WaiterOrder)
    (w : Handle) (hw : w ∈ ts.waiters) : (key w).prio ≤ ts.maxPriority key :=
  (Turnstile.foldl_prioStep_bounds key ts.waiters 0).2 w hw

theorem Turnstile.maxPriority_empty (ts : Turnstile Handle) (key : Handle → WaiterOrder)
    (h : ts.waiters = []) : ts.maxPriority key = 0 := by
  rw [Turnstile.maxPriority, h]
  rfl

theorem Turnstile.maxPriority_attains (ts : Turnstile Handle) (key : Handle → WaiterOrder)
    (h : ts.waiters ≠ []) : ∃ w ∈ ts.waiters, (key w).prio = ts.maxPriority key := by
  rcases Turnstile.foldl_prioStep_spec key ts.waiters 0 with
    ⟨w, hw, heq⟩ | ⟨hfold, hle⟩
  · exact ⟨w, hw, heq⟩
  · -- The fold stayed at its 0 seed, so every queued priority is 0.
    obtain ⟨w, hw⟩ := List.exists_mem_of_ne_nil ts.waiters h
    refine ⟨w, hw, ?_⟩
    have h0 : (key w).prio ≤ 0 := hle w hw
    have hgoal : ts.maxPriority key = 0 := by
      show List.foldl (Turnstile.prioStep key) 0 ts.waiters = 0
      exact hfold
    omega

end MaxPriority

section QueueOps

variable {Handle : Type}

theorem Turnstile.enqueue_mem (ts : Turnstile Handle) (h x : Handle) :
    x ∈ (ts.enqueue h).waiters ↔ x = h ∨ x ∈ ts.waiters := by
  simp [Turnstile.enqueue]

theorem Turnstile.enqueue_count (ts : Turnstile Handle) (h : Handle) :
    (ts.enqueue h).waiters.length = ts.waiters.length + 1 := by
  simp [Turnstile.enqueue]

theorem Turnstile.enqueue_nodup (ts : Turnstile Handle) (h : Handle)
    (hnd : List.Nodup ts.waiters) (hn : h ∉ ts.waiters) :
    List.Nodup ((ts.enqueue h).waiters) :=
  List.nodup_cons.mpr ⟨hn, hnd⟩

theorem Turnstile.enqueue_owner (ts : Turnstile Handle) (h : Handle) :
    (ts.enqueue h).owner = ts.owner := rfl

theorem Turnstile.eraseWaiter_true_iff [DecidableEq Handle] (ts : Turnstile Handle)
    (h : Handle) : (ts.eraseWaiter h).1 = true ↔ h ∈ ts.waiters := by
  by_cases hh : h ∈ ts.waiters <;> simp [Turnstile.eraseWaiter, hh]

theorem Turnstile.eraseWaiter_false [DecidableEq Handle] (ts : Turnstile Handle) {h : Handle}
    (hn : h ∉ ts.waiters) : ts.eraseWaiter h = (false, ts) := by
  simp [Turnstile.eraseWaiter, hn]

theorem Turnstile.eraseWaiter_mem [DecidableEq Handle] (ts : Turnstile Handle) (h x : Handle)
    (hnd : List.Nodup ts.waiters) :
    x ∈ (ts.eraseWaiter h).2.waiters ↔ x ∈ ts.waiters ∧ x ≠ h := by
  by_cases hh : h ∈ ts.waiters
  · simp [Turnstile.eraseWaiter, hh, List.mem_eraseFirst hnd]
  · have hred : (ts.eraseWaiter h).2.waiters = ts.waiters := by
      simp [Turnstile.eraseWaiter, hh]
    rw [hred]
    constructor
    · intro hx
      exact ⟨hx, fun hxe => hh (by rw [← hxe]; exact hx)⟩
    · rintro ⟨hx, _⟩
      exact hx

theorem Turnstile.eraseWaiter_count [DecidableEq Handle] (ts : Turnstile Handle) (h : Handle)
    (hnd : List.Nodup ts.waiters) (hmem : h ∈ ts.waiters) :
    (ts.eraseWaiter h).2.waiters.length = ts.waiters.length - 1 := by
  simp [Turnstile.eraseWaiter, hmem, List.length_eraseFirst hnd hmem]

theorem Turnstile.eraseWaiter_nodup [DecidableEq Handle] (ts : Turnstile Handle) (h : Handle)
    (hnd : List.Nodup ts.waiters) : List.Nodup ((ts.eraseWaiter h).2.waiters) := by
  by_cases hh : h ∈ ts.waiters
  · simp [Turnstile.eraseWaiter, hh]
    exact List.nodup_eraseFirst hnd
  · simp [Turnstile.eraseWaiter, hh]
    exact hnd

theorem Turnstile.eraseWaiter_owner [DecidableEq Handle] (ts : Turnstile Handle)
    (h : Handle) : ((ts.eraseWaiter h).2).owner = ts.owner := by
  by_cases hh : h ∈ ts.waiters <;> simp [Turnstile.eraseWaiter, hh]

theorem Turnstile.reset_spec (ts : Turnstile Handle) :
    ts.reset = { owner := none, waiters := [] } := rfl

end QueueOps

-- Mirrors `orders_by_priority_then_ticket`: enqueue handles 1, 2, 3, 4 in
-- that order (the list head is the most recent push) with the test's
-- priority/ticket table; `best` is handle 3 and `max_priority` is 24.
def demoKey : Nat → WaiterOrder
  | 1 => ⟨8, 1⟩
  | 2 => ⟨24, 9⟩
  | 3 => ⟨24, 8⟩
  | 4 => ⟨16, 2⟩
  | _ => ⟨0, 0⟩

example : Turnstile.best? (⟨none, [4, 3, 2, 1]⟩ : Turnstile Nat) demoKey = some 3 := by
  decide

example : (⟨none, [4, 3, 2, 1]⟩ : Turnstile Nat).maxPriority demoKey = 24 := by
  decide

-- Mirrors `remove_and_reset_clear_links`: enqueued 1, 2, 3 (head 3);
-- removing 2 succeeds once, then fails; reset empties the queue.
example : (⟨none, [3, 2, 1]⟩ : Turnstile Nat).eraseWaiter 2 = (true, ⟨none, [3, 1]⟩) := by
  decide

example : (⟨none, [3, 1]⟩ : Turnstile Nat).eraseWaiter 2 = (false, ⟨none, [3, 1]⟩) := by
  decide

example : (⟨none, [3, 1]⟩ : Turnstile Nat).reset = ⟨none, []⟩ := by
  decide

end Canq
