/-
# Model of the sorted VMA table.

Rust source: `kernel_core/src/vma.rs`.

The Rust table is a fixed-capacity array (`[Cell<R>; N]` plus a length) of
sorted, non-overlapping, non-empty half-open regions.  This model keeps the
semantic content and drops the capacity mechanics: the table is a `List`
that satisfies `Valid` (strictly increasing, non-overlapping starts, every
region non-empty), and `covers rs va` is the semantic core — the address
`va` lies inside some queued region.

Modeling decisions, stated up front:

* **Coalescing is representation-level.**  The Rust `insert` merges
  adjacent same-kind regions to save capacity.  The model splices the new
  region in without coalescing; every theorem here (`insert` rejection,
  `Valid` preservation, the `covers` spec) is coalescing-agnostic, and the
  Rust merge logic stays covered by its unit tests plus review.
* **Capacity (`NoSpace`, scratch sizing) is not modeled.**  Lists are
  unbounded; `VmaError` collapses into `Option` (`none` = `AddressInUse`).
* **`kind` is carried but unused.**  It mirrors the Rust region payload
  (`PteFlags` / `PROT_*` bits); only `same_kind`-driven coalescing uses it,
  which the model omits.
* The Rust walks use early breaks (`region.start() >= end`, `region.start()
  > va`) that are sound exactly under sortedness; the model function that
  mirrors a break (`overlapsBool`) reproduces it, and the full-scan model
  (`find`) is only ever used under `Valid`.

Proved here:

* `find_eq_some_implies` / `find_eq_some_of_mem`: under `Valid`, `find`
  returns the unique region containing `va`, exactly when one exists;
* `overlapsBool_eq`: the Rust overlap scan agrees with the semantic
  `overlapsRange` under `Valid`;
* `insert_spec`: `insert` returns `none` exactly on overlap, and on
  success the result is `Valid` with `covers out = covers rs ∪ covers r`;
* `removeRange_covers` / `removeRange_valid`: removing `[start, stop)`
  keeps disjoint regions, splits boundary regions, subtracts the range
  from `covers`, and keeps `Valid`.
-/
module

public import Init

@[expose] public section

namespace Canq

/-- One VMA entry: a non-empty half-open address range with a protection
kind.  `stop` stands for the Rust `end()`. -/
structure VmaRegion where
  start : Nat
  stop : Nat
  kind : Nat
deriving DecidableEq

namespace Vma

/-- Well-formed table: regions are strictly ordered, non-overlapping and
non-empty. -/
def Valid (rs : List VmaRegion) : Prop :=
  List.Pairwise (fun r r' => r.stop ≤ r'.start) rs ∧ ∀ r ∈ rs, r.start < r.stop

/-- Semantic core: `va` lies inside some queued region. -/
def covers (rs : List VmaRegion) (va : Nat) : Prop :=
  ∃ r ∈ rs, r.start ≤ va ∧ va < r.stop

/-- Semantic overlap of `[start, stop)` with the table. -/
def overlapsRange (rs : List VmaRegion) (start stop : Nat) : Prop :=
  ∃ r ∈ rs, r.stop > start ∧ r.start < stop

theorem valid_cons {x : VmaRegion} {xs : List VmaRegion} (hv : Valid (x :: xs)) :
    (∀ y ∈ xs, x.stop ≤ y.start) ∧ Valid xs ∧ x.start < x.stop := by
  obtain ⟨hp, hne⟩ := hv
  have hpc := List.pairwise_cons.mp hp
  exact ⟨hpc.1, ⟨hpc.2, fun y hy => hne y (List.mem_cons.mpr (Or.inr hy))⟩,
    hne x (List.mem_cons.mpr (Or.inl rfl))⟩

theorem valid_tail {x : VmaRegion} {xs : List VmaRegion} (hv : Valid (x :: xs)) :
    Valid xs := (valid_cons hv).2.1

theorem valid_tail2 {a b : VmaRegion} {rs : List VmaRegion}
    (hv : Valid (a :: b :: rs)) : Valid (a :: rs) := by
  obtain ⟨hp, hne⟩ := hv
  have hpc := List.pairwise_cons.mp hp
  have hpc2 := List.pairwise_cons.mp hpc.2
  refine ⟨List.pairwise_cons.mpr ⟨?_, hpc2.2⟩, ?_⟩
  · intro y hy
    exact hpc.1 y (List.mem_cons.mpr (Or.inr hy))
  · intro y hy
    have hys : y ∈ a :: b :: rs := by
      rcases List.mem_cons.mp hy with rfl | hy
      · exact List.mem_cons.mpr (Or.inl rfl)
      · exact List.mem_cons.mpr (Or.inr (List.mem_cons.mpr (Or.inr hy)))
    exact hne y hys

theorem valid_nil : Valid ([] : List VmaRegion) :=
  ⟨List.Pairwise.nil, fun y hy => by cases hy⟩

theorem covers_cons (r : VmaRegion) (rs : List VmaRegion) (va : Nat) :
    covers (r :: rs) va ↔ (r.start ≤ va ∧ va < r.stop) ∨ covers rs va := by
  constructor
  · rintro ⟨y, hy, hy1, hy2⟩
    rcases List.mem_cons.mp hy with rfl | hy
    · exact Or.inl ⟨hy1, hy2⟩
    · exact Or.inr ⟨y, hy, hy1, hy2⟩
  · rintro (⟨hy1, hy2⟩ | ⟨y, hy, hy1, hy2⟩)
    · exact ⟨r, List.mem_cons.mpr (Or.inl rfl), hy1, hy2⟩
    · exact ⟨y, List.mem_cons.mpr (Or.inr hy), hy1, hy2⟩

theorem covers_append (l₁ l₂ : List VmaRegion) (va : Nat) :
    covers (l₁ ++ l₂) va ↔ covers l₁ va ∨ covers l₂ va := by
  constructor
  · rintro ⟨r, hr, h1, h2⟩
    rcases List.mem_append.mp hr with hr | hr
    · exact Or.inl ⟨r, hr, h1, h2⟩
    · exact Or.inr ⟨r, hr, h1, h2⟩
  · rintro (⟨r, hr, h1, h2⟩ | ⟨r, hr, h1, h2⟩)
    · exact ⟨r, List.mem_append.mpr (Or.inl hr), h1, h2⟩
    · exact ⟨r, List.mem_append.mpr (Or.inr hr), h1, h2⟩

theorem valid_append (l₁ l₂ : List VmaRegion) (h1 : Valid l₁) (h2 : Valid l₂)
    (hbound : ∀ x ∈ l₁, ∀ y ∈ l₂, x.stop ≤ y.start) : Valid (l₁ ++ l₂) := by
  induction l₁ with
  | nil => simpa using h2
  | cons x xs ih =>
    obtain ⟨hxh, hxv, hxn⟩ := valid_cons h1
    have hb : ∀ x' ∈ xs, ∀ y ∈ l₂, x'.stop ≤ y.start :=
      fun x' hx' y hy => hbound x' (List.mem_cons.mpr (Or.inr hx')) y hy
    obtain ⟨ihp, ihn⟩ := ih hxv hb
    refine ⟨List.pairwise_cons.mpr ⟨?_, ihp⟩, ?_⟩
    · intro y hy
      rcases List.mem_append.mp hy with hy | hy
      · exact hxh y hy
      · exact hbound x (List.mem_cons.mpr (Or.inl rfl)) y hy
    · intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · exact hxn
      · exact ihn y hy

/-- In a valid table, any two members are equal or strictly ordered. -/
theorem order_cases {rs : List VmaRegion} (hv : Valid rs) {r s : VmaRegion}
    (hr : r ∈ rs) (hs : s ∈ rs) : r = s ∨ r.stop ≤ s.start ∨ s.stop ≤ r.start := by
  induction rs with
  | nil => cases hr
  | cons x xs ih =>
    obtain ⟨hhead, _, _⟩ := valid_cons hv
    simp only [List.mem_cons] at hr hs
    rcases hr with rfl | hr <;> rcases hs with rfl | hs
    · exact Or.inl rfl
    · exact Or.inr (Or.inl (hhead s hs))
    · exact Or.inr (Or.inr (hhead r hr))
    · exact ih (valid_tail hv) hr hs

/-- The Rust `overlaps_range` scan, break included. -/
def overlapsBool (rs : List VmaRegion) (start stop : Nat) : Bool :=
  match rs with
  | [] => false
  | r :: rs' =>
    if r.stop > start ∧ r.start < stop then true
    else if r.start ≥ stop then false
    else overlapsBool rs' start stop

theorem overlapsBool_eq (rs : List VmaRegion) (start stop : Nat) (hv : Valid rs) :
    (overlapsBool rs start stop = true) ↔ overlapsRange rs start stop := by
  induction rs with
  | nil => simp [overlapsBool, overlapsRange]
  | cons x xs ih =>
    have hv' : Valid xs := valid_tail hv
    obtain ⟨hxh, _, _⟩ := valid_cons hv
    constructor
    · intro h
      by_cases hox : x.stop > start ∧ x.start < stop
      · exact ⟨x, List.mem_cons.mpr (Or.inl rfl), hox.1, hox.2⟩
      · by_cases hbrk : x.start ≥ stop
        · simp [overlapsBool, hox, hbrk] at h
        · simp [overlapsBool, hox, hbrk] at h
          rcases (ih hv').mp h with ⟨y, hy, hy1, hy2⟩
          exact ⟨y, List.mem_cons.mpr (Or.inr hy), hy1, hy2⟩
    · intro h
      by_cases hox : x.stop > start ∧ x.start < stop
      · simp [overlapsBool, hox]
      · have hxs : overlapsRange xs start stop := by
          rcases h with ⟨y, hy, hy1, hy2⟩
          rcases List.mem_cons.mp hy with rfl | hy
          · exact absurd ⟨hy1, hy2⟩ hox
          · exact ⟨y, hy, hy1, hy2⟩
        have hbrk : ¬(x.start ≥ stop) := by
          intro hb
          rcases hxs with ⟨y, hy, hy1, hy2⟩
          have : x.stop ≤ y.start := hxh y hy
          omega
        simp [overlapsBool, hox, hbrk]
        exact (ih hv').mpr hxs

/-- `find`: the region containing `va`, scanned in order. -/
def find (rs : List VmaRegion) (va : Nat) : Option VmaRegion :=
  match rs with
  | [] => none
  | r :: rs' => if r.start ≤ va ∧ va < r.stop then some r else find rs' va

theorem find_eq_some_implies {rs : List VmaRegion} {va : Nat} {r : VmaRegion}
    (h : find rs va = some r) : r ∈ rs ∧ r.start ≤ va ∧ va < r.stop := by
  induction rs with
  | nil => cases h
  | cons x xs ih =>
    by_cases hx : x.start ≤ va ∧ va < x.stop
    · have h' : find (x :: xs) va = some x := by simp [find, hx]
      rw [h'] at h
      injection h with hr
      subst hr
      exact ⟨List.mem_cons.mpr (Or.inl rfl), hx.1, hx.2⟩
    · have h' : find (x :: xs) va = find xs va := by simp [find, hx]
      rw [h'] at h
      have := ih h
      exact ⟨List.mem_cons.mpr (Or.inr this.1), this.2.1, this.2.2⟩

theorem find_eq_some_of_mem {rs : List VmaRegion} (hv : Valid rs) {va : Nat} {r : VmaRegion}
    (hr : r ∈ rs) (h1 : r.start ≤ va) (h2 : va < r.stop) : find rs va = some r := by
  induction rs with
  | nil => cases hr
  | cons x xs ih =>
    by_cases hx : x.start ≤ va ∧ va < x.stop
    · -- The head qualifies; under `Valid` it is the only qualifying region.
      have hres : find (x :: xs) va = some x := by simp [find, hx]
      have hxmem : x ∈ x :: xs := List.mem_cons.mpr (Or.inl rfl)
      rcases order_cases hv hr hxmem with heq | hle | hle
      · subst heq
        exact hres
      · omega
      · omega
    · -- The head does not qualify; `r` must be in the tail.
      have hres : find (x :: xs) va = find xs va := by simp [find, hx]
      rw [hres]
      have hr' : r ∈ xs := by
        rcases List.mem_cons.mp hr with rfl | hr
        · exact absurd ⟨h1, h2⟩ hx
        · exact hr
      exact ih (valid_tail hv) hr'

/-- Sorted splice of `r` into `rs`; used by `insert` after the overlap
gate has rejected overlapping tables. -/
def spliceInsert (rs : List VmaRegion) (r : VmaRegion) : List VmaRegion :=
  match rs with
  | [] => [r]
  | x :: xs => if x.start < r.start then x :: spliceInsert xs r else r :: x :: xs

theorem spliceInsert_mem {rs : List VmaRegion} {r y : VmaRegion}
    (h : y ∈ spliceInsert rs r) : y ∈ rs ∨ y = r := by
  induction rs with
  | nil =>
    have hred : spliceInsert [] r = [r] := rfl
    rw [hred] at h
    rcases List.mem_cons.mp h with rfl | h
    · exact Or.inr rfl
    · cases h
  | cons x xs ih =>
    by_cases hxs : x.start < r.start
    · have hred : spliceInsert (x :: xs) r = x :: spliceInsert xs r := by
        simp [spliceInsert, hxs]
      rw [hred] at h
      rcases List.mem_cons.mp h with rfl | hy
      · exact Or.inl (List.mem_cons.mpr (Or.inl rfl))
      · rcases ih hy with hx | hx
        · exact Or.inl (List.mem_cons.mpr (Or.inr hx))
        · exact Or.inr hx
    · have hred : spliceInsert (x :: xs) r = r :: x :: xs := by
        simp [spliceInsert, hxs]
      rw [hred] at h
      rcases List.mem_cons.mp h with rfl | hy
      · exact Or.inr rfl
      · rcases List.mem_cons.mp hy with rfl | hy
        · exact Or.inl (List.mem_cons.mpr (Or.inl rfl))
        · exact Or.inl (List.mem_cons.mpr (Or.inr hy))

theorem spliceInsert_valid (rs : List VmaRegion) (r : VmaRegion)
    (hv : Valid rs) (hne : r.start < r.stop) (hov : ¬overlapsRange rs r.start r.stop) :
    Valid (spliceInsert rs r) := by
  induction rs with
  | nil =>
    have hred : spliceInsert [] r = [r] := rfl
    rw [hred]
    refine ⟨List.pairwise_cons.mpr ⟨?_, List.Pairwise.nil⟩, ?_⟩
    · intro y hy; cases hy
    · intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · exact hne
      · cases hy
  | cons x xs ih =>
    have ihv : Valid (spliceInsert xs r) := by
      apply ih (valid_tail hv)
      intro hor
      rcases hor with ⟨y, hy, hy1, hy2⟩
      exact hov ⟨y, List.mem_cons.mpr (Or.inr hy), hy1, hy2⟩
    obtain ⟨hvhead, hvtail, hvx⟩ := valid_cons hv
    by_cases hxs : x.start < r.start
    · -- x stays in front; the spliced tail starts at or after x.
      have hbound : ∀ y ∈ spliceInsert xs r, x.stop ≤ y.start := by
        intro y hy
        rcases spliceInsert_mem hy with hyx | hyr
        · exact hvhead y hyx
        · -- x.stop ≤ r.start: otherwise x would overlap r.
          have hno : ¬(x.stop > r.start ∧ x.start < r.stop) :=
            fun h => hov ⟨x, List.mem_cons.mpr (Or.inl rfl), h.1, h.2⟩
          rw [hyr]
          by_cases h : x.stop ≤ r.start
          · exact h
          · exfalso
            exact hno ⟨by omega, by omega⟩
      have hred : spliceInsert (x :: xs) r = x :: spliceInsert xs r := by
        simp [spliceInsert, hxs]
      rw [hred]
      refine ⟨List.pairwise_cons.mpr ⟨hbound, ihv.1⟩, ?_⟩
      intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · exact hvx
      · exact ihv.2 y hy
    · -- r goes in front of x.
      have hrx : r.stop ≤ x.start := by
        by_cases h : x.stop > r.start
        · have : ¬(x.start < r.stop) :=
            fun hh => hov ⟨x, List.mem_cons.mpr (Or.inl rfl), h, hh⟩
          omega
        · omega
      have hrest : ∀ y ∈ xs, r.stop ≤ y.start := by
        intro y hy
        have := hvhead y hy
        omega
      have hred : spliceInsert (x :: xs) r = r :: x :: xs := by
        simp [spliceInsert, hxs]
      rw [hred]
      refine ⟨List.pairwise_cons.mpr ⟨?_, hv.1⟩, ?_⟩
      · intro y hy
        rcases List.mem_cons.mp hy with rfl | hy
        · exact hrx
        · exact hrest y hy
      · intro y hy
        rcases List.mem_cons.mp hy with rfl | hy
        · exact hne
        · exact hv.2 y hy

theorem spliceInsert_covers (rs : List VmaRegion) (r : VmaRegion) (va : Nat) :
    covers (spliceInsert rs r) va ↔ covers rs va ∨ (r.start ≤ va ∧ va < r.stop) := by
  induction rs with
  | nil =>
    have hred : spliceInsert [] r = [r] := rfl
    rw [hred, covers_cons]
    constructor
    · rintro (h | hc)
      · exact Or.inr h
      · obtain ⟨y, hy, _⟩ := hc
        cases hy
    · rintro (hc | h)
      · obtain ⟨y, hy, _⟩ := hc
        cases hy
      · exact Or.inl h
  | cons x xs ih =>
    by_cases hxs : x.start < r.start
    · have hred : spliceInsert (x :: xs) r = x :: spliceInsert xs r := by
        simp [spliceInsert, hxs]
      rw [hred, covers_cons, covers_cons, ih]
      constructor
      · rintro (h | h | h)
        · exact Or.inl (Or.inl h)
        · exact Or.inl (Or.inr h)
        · exact Or.inr h
      · rintro ((h | h) | h)
        · exact Or.inl h
        · exact Or.inr (Or.inl h)
        · exact Or.inr (Or.inr h)
    · have hred : spliceInsert (x :: xs) r = r :: x :: xs := by
        simp [spliceInsert, hxs]
      rw [hred, covers_cons, covers_cons]
      constructor
      · rintro (h | h | h)
        · exact Or.inr h
        · exact Or.inl (Or.inl h)
        · exact Or.inl (Or.inr h)
      · rintro ((h | h) | h)
        · exact Or.inr (Or.inl h)
        · exact Or.inr (Or.inr h)
        · exact Or.inl h

/-- `VmaTable::insert`: `none` stands for `VmaError::AddressInUse`. -/
def insert (rs : List VmaRegion) (r : VmaRegion) : Option (List VmaRegion) :=
  if overlapsBool rs r.start r.stop then none else some (spliceInsert rs r)

theorem insert_none_iff (rs : List VmaRegion) (r : VmaRegion) :
    insert rs r = none ↔ overlapsBool rs r.start r.stop = true := by
  by_cases hh : overlapsBool rs r.start r.stop
  · simp [insert, hh]
  · simp [insert, hh]

theorem insert_none_iff_overlap (rs : List VmaRegion) (r : VmaRegion)
    (hv : Valid rs) : insert rs r = none ↔ overlapsRange rs r.start r.stop :=
  (insert_none_iff rs r).trans (overlapsBool_eq rs r.start r.stop hv)

theorem insert_spec (rs : List VmaRegion) (r : VmaRegion) (out : List VmaRegion)
    (hv : Valid rs) (hne : r.start < r.stop) (h : insert rs r = some out) :
    Valid out ∧ ∀ va, covers out va ↔ covers rs va ∨ (r.start ≤ va ∧ va < r.stop) := by
  have hnb : ¬overlapsBool rs r.start r.stop := by
    intro hb
    have hnone : insert rs r = none := by simp [insert, hb]
    rw [hnone] at h
    cases h
  have hov : ¬overlapsRange rs r.start r.stop :=
    fun hor => hnb ((overlapsBool_eq rs r.start r.stop hv).mpr hor)
  have hout : out = spliceInsert rs r := by
    have hsome : insert rs r = some (spliceInsert rs r) := by simp [insert, hnb]
    rw [hsome] at h
    injection h with heq
    subst heq
    rfl
  rw [hout]
  exact ⟨spliceInsert_valid rs r hv hne hov, fun va => spliceInsert_covers rs r va⟩

/-- `VmaTable::remove_range`: disjoint regions are kept, overlapping ones
are split around `[start, stop)`.  The two-pass Rust version (count via
`remove_len`, rebuild through `scratch`) is capacity management; the
semantic content is the single-pass split below. -/
def removeRange (rs : List VmaRegion) (start stop : Nat) : List VmaRegion :=
  match rs with
  | [] => []
  | r :: rs' =>
    (if r.stop ≤ start ∨ r.start ≥ stop then [r]
     else
       (if r.start < start then [{ r with stop := start }] else []) ++
       (if r.stop > stop then [{ r with start := stop }] else []))
    ++ removeRange rs' start stop

theorem removeRange_bound (rs : List VmaRegion) (lo : VmaRegion)
    (hv : Valid (lo :: rs)) (start stop : Nat) (h : start < stop) :
    ∀ y ∈ removeRange rs start stop, lo.stop ≤ y.start := by
  induction rs with
  | nil => intro y hy; cases hy
  | cons w ws ih =>
    intro y hy
    have hv2 : Valid (lo :: ws) := valid_tail2 hv
    by_cases hor : w.stop ≤ start ∨ w.start ≥ stop
    · -- w is disjoint: kept unchanged in front of the tail.
      have hred : removeRange (w :: ws) start stop = [w] ++ removeRange ws start stop := by
        simp [removeRange, hor]
      rw [hred] at hy
      rcases List.mem_append.mp hy with hy | hy
      · rcases List.mem_cons.mp hy with hyw | hy
        · rw [hyw]
          exact (valid_cons hv).1 w (List.mem_cons.mpr (Or.inl rfl))
        · cases hy
      · exact ih hv2 y hy
    · -- w overlaps [start, stop): split pieces plus the tail.
      have hwx : w.start < stop := by omega
      have hws : start < w.stop := by omega
      have hwl : lo.stop ≤ w.start := (valid_cons hv).1 w (List.mem_cons.mpr (Or.inl rfl))
      by_cases hl : w.start < start
      · by_cases hr : w.stop > stop
        · have hred : removeRange (w :: ws) start stop =
            [{ w with stop := start }, { w with start := stop }] ++
            removeRange ws start stop := by simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · -- y = [w.start, start): lo.stop ≤ w.start
              simpa using hwl
            · rcases List.mem_cons.mp hy with rfl | hy
              · -- y = [stop, w.stop): lo.stop ≤ w.start < start < stop
                simp
                omega
              · cases hy
          · exact ih hv2 y hy
        · have hred : removeRange (w :: ws) start stop =
            [{ w with stop := start }] ++ removeRange ws start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · simpa using hwl
            · cases hy
          · exact ih hv2 y hy
      · by_cases hr : w.stop > stop
        · have hred : removeRange (w :: ws) start stop =
            [{ w with start := stop }] ++ removeRange ws start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · -- y = [stop, w.stop): lo.stop ≤ w.start ≤ ... < stop
              simp
              omega
            · cases hy
          · exact ih hv2 y hy
        · have hred : removeRange (w :: ws) start stop = removeRange ws start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          exact ih hv2 y hy

/-- Every region the output keeps stays disjoint from `[start, stop)`. -/
theorem removeRange_disjoint (rs : List VmaRegion) (start stop : Nat) :
    ∀ y ∈ removeRange rs start stop, y.stop ≤ start ∨ y.start ≥ stop := by
  induction rs with
  | nil => intro y hy; cases hy
  | cons r rs' ih =>
    intro y hy
    by_cases hor : r.stop ≤ start ∨ r.start ≥ stop
    · have hred : removeRange (r :: rs') start stop = [r] ++ removeRange rs' start stop := by
        simp [removeRange, hor]
      rw [hred] at hy
      rcases List.mem_append.mp hy with hy | hy
      · rcases List.mem_cons.mp hy with rfl | hy
        · exact hor
        · cases hy
      · exact ih y hy
    · have hws : start < r.stop := by omega
      have hwx : r.start < stop := by omega
      by_cases hl : r.start < start
      · by_cases hr : r.stop > stop
        · have hred : removeRange (r :: rs') start stop =
            [{ r with stop := start }, { r with start := stop }] ++
            removeRange rs' start stop := by simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · simp
            · rcases List.mem_cons.mp hy with rfl | hy
              · simp
              · cases hy
          · exact ih y hy
        · have hred : removeRange (r :: rs') start stop =
            [{ r with stop := start }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · simp
            · cases hy
          · exact ih y hy
      · by_cases hr : r.stop > stop
        · have hred : removeRange (r :: rs') start stop =
            [{ r with start := stop }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · simp
            · cases hy
          · exact ih y hy
        · have hred : removeRange (r :: rs') start stop = removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          exact ih y hy

/-- Every output region is contained in some input region. -/
theorem removeRange_inside (rs : List VmaRegion) (start stop : Nat) :
    ∀ y ∈ removeRange rs start stop, ∃ r ∈ rs, r.start ≤ y.start ∧ y.stop ≤ r.stop := by
  induction rs with
  | nil => intro y hy; cases hy
  | cons r rs' ih =>
    intro y hy
    by_cases hor : r.stop ≤ start ∨ r.start ≥ stop
    · -- r is disjoint: kept unchanged.
      have hred : removeRange (r :: rs') start stop = [r] ++ removeRange rs' start stop := by
        simp [removeRange, hor]
      rw [hred] at hy
      rcases List.mem_append.mp hy with hy | hy
      · rcases List.mem_cons.mp hy with hyr | hy
        · rw [hyr]
          exact ⟨r, List.mem_cons.mpr (Or.inl rfl), Nat.le_refl _, Nat.le_refl _⟩
        · cases hy
      · rcases ih y hy with ⟨s, hs, h1, h2⟩
        exact ⟨s, List.mem_cons.mpr (Or.inr hs), h1, h2⟩
    · have hws : start < r.stop := by omega
      have hwx : r.start < stop := by omega
      by_cases hl : r.start < start
      · by_cases hr : r.stop > stop
        · -- Straddle: pieces [r.start, start) and [stop, r.stop).
          have hred : removeRange (r :: rs') start stop =
              [{ r with stop := start }, { r with start := stop }] ++
              removeRange rs' start stop := by simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · exact ⟨r, List.mem_cons.mpr (Or.inl rfl), by simp <;> omega,
                by simp <;> omega⟩
            · rcases List.mem_cons.mp hy with rfl | hy
              · exact ⟨r, List.mem_cons.mpr (Or.inl rfl), by simp <;> omega,
                  by simp <;> omega⟩
              · cases hy
          · rcases ih y hy with ⟨s, hs, h1, h2⟩
            exact ⟨s, List.mem_cons.mpr (Or.inr hs), h1, h2⟩
        · -- Left straddle only: the piece is [r.start, start).
          have hred : removeRange (r :: rs') start stop =
              [{ r with stop := start }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · exact ⟨r, List.mem_cons.mpr (Or.inl rfl), by simp <;> omega,
                by simp <;> omega⟩
            · cases hy
          · rcases ih y hy with ⟨s, hs, h1, h2⟩
            exact ⟨s, List.mem_cons.mpr (Or.inr hs), h1, h2⟩
      · by_cases hr : r.stop > stop
        · -- Right straddle only: the piece is [stop, r.stop).
          have hred : removeRange (r :: rs') start stop =
              [{ r with start := stop }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases List.mem_append.mp hy with hy | hy
          · rcases List.mem_cons.mp hy with rfl | hy
            · exact ⟨r, List.mem_cons.mpr (Or.inl rfl), by simp <;> omega,
                by simp <;> omega⟩
            · cases hy
          · rcases ih y hy with ⟨s, hs, h1, h2⟩
            exact ⟨s, List.mem_cons.mpr (Or.inr hs), h1, h2⟩
        · -- r lies inside the range: no pieces.
          have hred : removeRange (r :: rs') start stop = removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred] at hy
          rcases ih y hy with ⟨s, hs, h1, h2⟩
          exact ⟨s, List.mem_cons.mpr (Or.inr hs), h1, h2⟩

theorem removeRange_covers (rs : List VmaRegion) (hv : Valid rs) (start stop : Nat)
    (va : Nat) :
    covers (removeRange rs start stop) va ↔
      covers rs va ∧ ¬(start ≤ va ∧ va < stop) := by
  constructor
  · -- Forward: output regions stay inside the input and avoid the range.
    rintro ⟨y, hy, hy1, hy2⟩
    rcases removeRange_inside rs start stop y hy with ⟨s, hs, h1, h2⟩
    rcases removeRange_disjoint rs start stop y hy with hd | hd
    · exact ⟨⟨s, hs, by omega, by omega⟩, fun hrg => by omega⟩
    · exact ⟨⟨s, hs, by omega, by omega⟩, fun hrg => by omega⟩
  · -- Backward: induction on the table.
    induction rs with
    | nil =>
      rintro ⟨hc, _⟩
      obtain ⟨w, hw, _⟩ := hc
      cases hw
    | cons r rs' ih =>
      rintro ⟨hc, hnr⟩
      by_cases hor : r.stop ≤ start ∨ r.start ≥ stop
      · -- r is disjoint: kept unchanged.
        have hred : removeRange (r :: rs') start stop = [r] ++ removeRange rs' start stop := by
          simp [removeRange, hor]
        rw [hred, covers_append]
        rw [covers_cons] at hc
        rcases hc with hr | hcs
        · exact Or.inl ⟨r, List.mem_cons.mpr (Or.inl rfl), hr.1, hr.2⟩
        · exact Or.inr (ih (valid_tail hv) ⟨hcs, hnr⟩)
      · have hws : start < r.stop := by omega
        have hwx : r.start < stop := by omega
        by_cases hl : r.start < start
        · by_cases hr : r.stop > stop
          · -- Straddle: pieces [r.start, start) and [stop, r.stop).
            have hred : removeRange (r :: rs') start stop =
                [{ r with stop := start }, { r with start := stop }] ++
                removeRange rs' start stop := by simp [removeRange, hor, hl, hr]
            rw [hred, covers_append]
            rw [covers_cons] at hc
            rcases hc with hrr | hcs
            · have hcases : va < start ∨ stop ≤ va := by omega
              rcases hcases with hlt | hge
              · exact Or.inl ⟨{ r with stop := start },
                  List.mem_cons.mpr (Or.inl rfl), hrr.1, hlt⟩
              · exact Or.inl ⟨{ r with start := stop },
                  List.mem_cons.mpr (Or.inr (List.mem_cons.mpr (Or.inl rfl))), hge, hrr.2⟩
            · exact Or.inr (ih (valid_tail hv) ⟨hcs, hnr⟩)
          · -- Left straddle only: the piece is [r.start, start).
            have hred : removeRange (r :: rs') start stop =
                [{ r with stop := start }] ++ removeRange rs' start stop := by
              simp [removeRange, hor, hl, hr]
            rw [hred, covers_append]
            rw [covers_cons] at hc
            rcases hc with hrr | hcs
            · have hlt : va < start := by omega
              exact Or.inl ⟨{ r with stop := start },
                List.mem_cons.mpr (Or.inl rfl), hrr.1, hlt⟩
            · exact Or.inr (ih (valid_tail hv) ⟨hcs, hnr⟩)
        · by_cases hr : r.stop > stop
          · -- Right straddle only: the piece is [stop, r.stop).
            have hred : removeRange (r :: rs') start stop =
                [{ r with start := stop }] ++ removeRange rs' start stop := by
              simp [removeRange, hor, hl, hr]
            rw [hred, covers_append]
            rw [covers_cons] at hc
            rcases hc with hrr | hcs
            · have hge : stop ≤ va := by omega
              exact Or.inl ⟨{ r with start := stop },
                List.mem_cons.mpr (Or.inl rfl), hge, hrr.2⟩
            · exact Or.inr (ih (valid_tail hv) ⟨hcs, hnr⟩)
          · -- r lies inside the range: no pieces, the tail is the output.
            have hred : removeRange (r :: rs') start stop = removeRange rs' start stop := by
              simp [removeRange, hor, hl, hr]
            rw [hred]
            have hcs : covers rs' va := by
              rw [covers_cons] at hc
              rcases hc with hrr | hcs
              · exfalso
                apply hnr
                exact ⟨by omega, by omega⟩
              · exact hcs
            exact ih (valid_tail hv) ⟨hcs, hnr⟩

theorem removeRange_valid (rs : List VmaRegion) (hv : Valid rs) (start stop : Nat)
    (h : start < stop) : Valid (removeRange rs start stop) := by
  induction rs with
  | nil => exact valid_nil
  | cons r rs' ih =>
    have ihv := ih (valid_tail hv)
    obtain ⟨hrh, _, hrn⟩ := valid_cons hv
    by_cases hor : r.stop ≤ start ∨ r.start ≥ stop
    · -- r is disjoint: [r] ++ tail, bounded by the tail's lower bound.
      have hred : removeRange (r :: rs') start stop = [r] ++ removeRange rs' start stop := by
        simp [removeRange, hor]
      rw [hred]
      refine valid_append _ _ ?_ ihv ?_
      · refine ⟨List.pairwise_cons.mpr ⟨?_, List.Pairwise.nil⟩, ?_⟩
        · intro y hy; cases hy
        · intro y hy
          rcases List.mem_cons.mp hy with rfl | hy
          · exact hrn
          · cases hy
      · intro x hx y hy
        rcases List.mem_cons.mp hx with hxr | hx
        · rw [hxr]
          exact removeRange_bound rs' r hv start stop h y hy
        · cases hx
    · have hws : start < r.stop := by omega
      have hwx : r.start < stop := by omega
      by_cases hl : r.start < start
      · by_cases hr : r.stop > stop
        · -- Straddle: [left, right] ++ tail.
          have hred : removeRange (r :: rs') start stop =
              [{ r with stop := start }, { r with start := stop }] ++
              removeRange rs' start stop := by simp [removeRange, hor, hl, hr]
          rw [hred]
          refine valid_append _ _ ?_ ihv ?_
          · refine ⟨List.pairwise_cons.mpr ⟨?_, List.pairwise_cons.mpr ⟨?_, List.Pairwise.nil⟩⟩,
              ?_⟩
            · intro y hy
              rcases List.mem_cons.mp hy with rfl | hy
              · exact Nat.le_of_lt h
              · cases hy
            · intro y hy; cases hy
            · intro y hy
              rcases List.mem_cons.mp hy with rfl | hy
              · exact hl
              · rcases List.mem_cons.mp hy with rfl | hy
                · exact hr
                · cases hy
          · intro x hx y hy
            rcases List.mem_cons.mp hx with rfl | hx
            · -- x = left: start < r.stop ≤ y.start
              have hb := removeRange_bound rs' r hv start stop h y hy
              simp
              omega
            · rcases List.mem_cons.mp hx with rfl | hx
              · -- x = right: r.stop ≤ y.start
                exact removeRange_bound rs' r hv start stop h y hy
              · cases hx
        · -- Left straddle only: [left] ++ tail.
          have hred : removeRange (r :: rs') start stop =
              [{ r with stop := start }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred]
          refine valid_append _ _ ?_ ihv ?_
          · refine ⟨List.pairwise_cons.mpr ⟨?_, List.Pairwise.nil⟩, ?_⟩
            · intro y hy; cases hy
            · intro y hy
              rcases List.mem_cons.mp hy with rfl | hy
              · exact hl
              · cases hy
          · intro x hx y hy
            rcases List.mem_cons.mp hx with hxr | hx
            · rw [hxr]
              have hb := removeRange_bound rs' r hv start stop h y hy
              simp
              omega
            · cases hx
      · by_cases hr : r.stop > stop
        · -- Right straddle only: [right] ++ tail.
          have hred : removeRange (r :: rs') start stop =
              [{ r with start := stop }] ++ removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred]
          refine valid_append _ _ ?_ ihv ?_
          · refine ⟨List.pairwise_cons.mpr ⟨?_, List.Pairwise.nil⟩, ?_⟩
            · intro y hy; cases hy
            · intro y hy
              rcases List.mem_cons.mp hy with rfl | hy
              · exact hr
              · cases hy
          · intro x hx y hy
            rcases List.mem_cons.mp hx with hxr | hx
            · rw [hxr]
              exact removeRange_bound rs' r hv start stop h y hy
            · cases hx
        · -- r lies inside the range: no pieces, the tail is the output.
          have hred : removeRange (r :: rs') start stop = removeRange rs' start stop := by
            simp [removeRange, hor, hl, hr]
          rw [hred]
          simpa using ihv

end Vma

def mkReg (start stop kind : Nat) : VmaRegion := ⟨start, stop, kind⟩

-- Mirrors `find_and_contains` and `overlaps_and_index_edits`.
example : Vma.find [mkReg 0x1000 0x3000 1, mkReg 0x5000 0x6000 2] 0x1000 =
    some (mkReg 0x1000 0x3000 1) := by decide

example : Vma.find [mkReg 0x1000 0x3000 1, mkReg 0x5000 0x6000 2] 0x2fff =
    some (mkReg 0x1000 0x3000 1) := by decide

example : Vma.find [mkReg 0x1000 0x3000 1, mkReg 0x5000 0x6000 2] 0x3000 = none := by
  decide

example : Vma.overlapsBool [mkReg 0x1000 0x2000 1, mkReg 0x3000 0x4000 2] 0x1800 0x3200 =
    true := by decide

example : Vma.overlapsBool [mkReg 0x1000 0x2000 1, mkReg 0x3000 0x4000 2] 0x2000 0x3000 =
    false := by decide

-- Mirrors `overlap_rejected`.  The model does not coalesce, so the
-- accepted insert keeps the two regions separate; the semantic contract
-- (rejection on overlap, acceptance otherwise) is what is mirrored.
example : Vma.insert [mkReg 0x1000 0x3000 1] (mkReg 0x2000 0x4000 1) = none := by
  decide

example : Vma.insert [mkReg 0x1000 0x3000 1] (mkReg 0x0 0x1000 1) =
    some [mkReg 0x0 0x1000 1, mkReg 0x1000 0x3000 1] := by decide

-- Mirrors `remove_splits_boundary_regions` and
-- `remove_whole_and_partial_regions`.
example : Vma.removeRange [mkReg 0x1000 0x5000 1] 0x2000 0x4000 =
    [mkReg 0x1000 0x2000 1, mkReg 0x4000 0x5000 1] := by decide

example : Vma.removeRange [mkReg 0x1000 0x3000 1, mkReg 0x3000 0x5000 2] 0x1000 0x4000 =
    [mkReg 0x4000 0x5000 2] := by decide

-- Disjoint regions survive the removal unchanged (Rust keeps them via
-- `scratch[n].set(region)`).
example : Vma.removeRange [mkReg 0x0 0x1000 1, mkReg 0x5000 0x6000 2] 0x2000 0x4000 =
    [mkReg 0x0 0x1000 1, mkReg 0x5000 0x6000 2] := by decide

end Canq
