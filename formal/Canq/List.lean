/-
# List helpers for the queue models.

Small extensions of `List` shared by the turnstile and (later) runqueue
models: removal of the first occurrence of an element, with the
well-formedness (`Nodup`) side conditions the kernel's queues rely on.
-/
module

public import Init

@[expose] public section

namespace List

variable {α : Type}

/-- Remove the first occurrence of `a`, mirroring the intrusive unlink of
`Turnstile::remove`.  Later occurrences are left in place; well-formed
queues never contain them, and the `Nodup` lemmas below assume that. -/
def eraseFirst [DecidableEq α] (l : List α) (a : α) : List α :=
  match l with
  | [] => []
  | x :: xs => if x = a then xs else x :: eraseFirst xs a

theorem eraseFirst_nil [DecidableEq α] (a : α) : ([] : List α).eraseFirst a = [] := rfl

theorem eraseFirst_cons [DecidableEq α] (x : α) (xs : List α) (a : α) :
    (x :: xs).eraseFirst a = if x = a then xs else x :: xs.eraseFirst a := rfl

theorem mem_eraseFirst [DecidableEq α] {l : List α} {a x : α} (hnd : Nodup l) :
    x ∈ l.eraseFirst a ↔ x ∈ l ∧ x ≠ a := by
  induction l with
  | nil => simp [eraseFirst]
  | cons y ys ih =>
    obtain ⟨hynot, hndys⟩ := nodup_cons.mp hnd
    by_cases hya : y = a
    · subst hya
      simp [eraseFirst_cons, mem_cons]
      constructor
      · intro hx
        exact ⟨Or.inr hx, fun hxa => hynot (hxa ▸ hx)⟩
      · rintro ⟨rfl | hx, hxa⟩
        · exact absurd rfl hxa
        · exact hx
    · simp [eraseFirst_cons, hya, mem_cons]
      constructor
      · rintro (rfl | hx)
        · exact ⟨Or.inl rfl, hya⟩
        · have := (ih hndys).mp hx
          exact ⟨Or.inr this.1, this.2⟩
      · rintro ⟨rfl | hx, hxa⟩
        · exact Or.inl rfl
        · exact Or.inr ((ih hndys).mpr ⟨hx, hxa⟩)

theorem nodup_eraseFirst [DecidableEq α] {l : List α} {a : α} (hnd : Nodup l) :
    Nodup (l.eraseFirst a) := by
  induction l with
  | nil => simp [eraseFirst]
  | cons y ys ih =>
    obtain ⟨hynot, hndys⟩ := nodup_cons.mp hnd
    by_cases hya : y = a
    · subst hya
      simpa [eraseFirst_cons] using hndys
    · simp [eraseFirst_cons, hya]
      refine ⟨?_, ih hndys⟩
      intro hy
      exact hynot ((mem_eraseFirst hndys).mp hy).1

theorem length_eraseFirst [DecidableEq α] {l : List α} {a : α} (hnd : Nodup l)
    (hmem : a ∈ l) : (l.eraseFirst a).length = l.length - 1 := by
  induction l with
  | nil => cases hmem
  | cons y ys ih =>
    obtain ⟨hynot, hndys⟩ := nodup_cons.mp hnd
    by_cases hya : y = a
    · subst hya
      simp [eraseFirst_cons, length_cons]
    · simp [eraseFirst_cons, hya, length_cons]
      have ha : a ∈ ys := by
        simp only [mem_cons] at hmem
        rcases hmem with h | h
        · exact absurd h.symm hya
        · exact h
      have hpos : 0 < ys.length := by
        cases ys with
        | nil => cases ha
        | cons z zs => simp
      rw [ih hndys ha]
      omega

theorem length_eraseFirst_of_mem [DecidableEq α] {l : List α} {a : α} (hmem : a ∈ l) :
    (l.eraseFirst a).length = l.length - 1 := by
  induction l with
  | nil => cases hmem
  | cons y ys ih =>
    by_cases hya : y = a
    · subst hya
      simp [eraseFirst_cons, length_cons]
    · simp [eraseFirst_cons, hya, length_cons]
      have ha : a ∈ ys := by
        simp only [mem_cons] at hmem
        rcases hmem with h | h
        · exact absurd h.symm hya
        · exact h
      have hpos : 0 < ys.length := by
        cases ys with
        | nil => cases ha
        | cons z zs => simp
      rw [ih ha]
      omega

theorem mem_of_mem_eraseFirst [DecidableEq α] {l : List α} {a x : α}
    (h : x ∈ l.eraseFirst a) : x ∈ l := by
  induction l with
  | nil => cases h
  | cons y ys ih =>
    by_cases hya : y = a
    · subst hya
      simp [eraseFirst_cons] at h
      exact List.mem_cons.mpr (Or.inr h)
    · simp [eraseFirst_cons, hya] at h
      rcases h with hxy | h
      · rw [hxy]
        exact List.mem_cons.mpr (Or.inl rfl)
      · exact List.mem_cons.mpr (Or.inr (ih h))

end List
